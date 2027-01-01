mod local_pair;
mod process;

pub use local_pair::{LocalPair, PairState};
pub use process::{Cancellation, Outcome, RunResult};

use anyhow::{Context, Result, bail};
use std::{
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub const PINNED_VERSION: &str = "rclone v1.76.0";

/// Aggregate counters only. The estimated total can change as bisync finds work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferProgress {
    pub bytes: u64,
    pub total_bytes: Option<u64>,
}

pub(crate) struct DrivePairPaths<'a> {
    pub config: &'a Path,
    pub folder_id: &'a str,
    pub local: &'a Path,
    pub work: &'a Path,
}

pub(crate) enum DriveSyncMode {
    Initialize,
    Normal,
}

// Avoid fork/exec inheriting another test's briefly open script writer (ETXTBSY).
#[cfg(test)]
pub(super) static TEST_EXEC_LOCK: Mutex<()> = Mutex::new(());

/// Clones share a gate so one engine cannot launch overlapping operations.
#[derive(Clone)]
pub struct Engine {
    executable: PathBuf,
    gate: Arc<Mutex<()>>,
}

impl Engine {
    /// Verify the exact supported version before accepting an executable.
    pub fn open(executable: &Path) -> Result<Self> {
        let executable = executable
            .canonicalize()
            .context("The bundled sync engine is missing. Reinstall this build to restore it.")?;
        let engine = Self {
            executable,
            gate: Arc::new(Mutex::new(())),
        };
        let result = engine.execute(
            &["version".into(), "--config".into(), "/dev/null".into()],
            Duration::from_secs(5),
            &Cancellation::default(),
        )?;
        if result.outcome != Outcome::Success {
            bail!("The sync engine could not report its version.");
        }
        if result.stdout.lines().next() != Some(PINNED_VERSION) {
            bail!("This build requires {PINNED_VERSION}. Restore the bundled sync engine.");
        }
        Ok(engine)
    }

    pub fn bundled() -> Result<Self> {
        let executable = std::env::current_exe()?;
        Self::open(
            &executable
                .parent()
                .context("The app location is unavailable.")?
                .join("rclone"),
        )
    }

    fn execute(
        &self,
        args: &[OsString],
        timeout: Duration,
        cancel: &Cancellation,
    ) -> Result<RunResult> {
        self.execute_with_lease(args, timeout, cancel, None)
    }

    fn execute_with_lease(
        &self,
        args: &[OsString],
        timeout: Duration,
        cancel: &Cancellation,
        lease: Option<&File>,
    ) -> Result<RunResult> {
        self.execute_observed(args, timeout, cancel, lease, |_| {})
    }

    fn execute_observed(
        &self,
        args: &[OsString],
        timeout: Duration,
        cancel: &Cancellation,
        lease: Option<&File>,
        progress: impl FnMut(TransferProgress),
    ) -> Result<RunResult> {
        let _guard = self
            .gate
            .try_lock()
            .map_err(|_| anyhow::anyhow!("The sync engine is already busy."))?;
        let grace = if args.first().is_some_and(|arg| arg == "bisync") {
            Duration::from_secs(100)
        } else {
            Duration::ZERO
        };
        process::run_with_lease(
            &self.executable,
            args,
            timeout,
            grace,
            cancel,
            lease,
            progress,
        )
    }

    pub(crate) fn verify_drive_config(
        &self,
        config: &Path,
        lease: &File,
        cancel: &Cancellation,
    ) -> Result<()> {
        let result = self.execute_with_lease(
            &[
                "about".into(),
                "google-drive:".into(),
                "--json".into(),
                "--config".into(),
                config.as_os_str().into(),
            ],
            Duration::from_secs(15),
            cancel,
            Some(lease),
        )?;
        match result.outcome {
            Outcome::Success => Ok(()),
            Outcome::Cancelled => bail!("The Google Drive check was cancelled."),
            _ if result.stderr.contains("\"invalid_grant\"") => {
                bail!(
                    "Your Google Drive sign-in expired or was revoked. Click Sign in again and choose the same Google account."
                )
            }
            _ => bail!(
                "The sync engine could not open My Drive. Check your connection and try again."
            ),
        }
    }

    pub(crate) fn list_drive_directories(
        &self,
        config: &Path,
        parent_id: &str,
        lease: &File,
        cancel: &Cancellation,
    ) -> Result<String> {
        let result = self.execute_with_lease(
            &[
                "lsjson".into(),
                "google-drive:".into(),
                "--dirs-only".into(),
                "--no-modtime".into(),
                "--no-mimetype".into(),
                "--drive-skip-shortcuts".into(),
                "--drive-root-folder-id".into(),
                parent_id.into(),
                "--config".into(),
                config.as_os_str().into(),
            ],
            Duration::from_secs(20),
            cancel,
            Some(lease),
        )?;
        match result.outcome {
            Outcome::Success if !result.output_truncated => Ok(result.stdout),
            Outcome::Success => bail!("This folder has too many entries for the pre-alpha picker."),
            Outcome::Cancelled => bail!("Folder browsing cancelled."),
            Outcome::TimedOut => bail!("Loading Drive folders took too long. Try again."),
            _ => bail!(
                "Could not load this folder. Check your connection or sign in to Google again."
            ),
        }
    }

    pub(crate) fn check_first_sync_source(
        &self,
        config: &Path,
        folder_id: &str,
        lease: &File,
        cancel: &Cancellation,
    ) -> Result<()> {
        let mut args = vec!["size".into(), "google-drive:".into(), "--json".into()];
        args.extend(drive_sync_scope(config, folder_id));
        let result =
            self.execute_with_lease(&args, Duration::from_secs(45), cancel, Some(lease))?;
        match result.outcome {
            Outcome::Success if !result.output_truncated => (),
            Outcome::Cancelled => bail!("First sync cancelled before any transfer."),
            _ => bail!(
                "Could not check the files in this Drive folder. Check your connection and try again."
            ),
        }
        let count = serde_json::from_str::<serde_json::Value>(&result.stdout)
            .ok()
            .and_then(|value| value["count"].as_u64())
            .context("The sync engine could not count the files in this Drive folder.")?;
        if count == 0 {
            bail!(
                "This Drive folder has no files the app can download. Add an ordinary file such as a PDF, then try again."
            );
        }
        Ok(())
    }

    pub(crate) fn sync_drive_pair(
        &self,
        pair: DrivePairPaths<'_>,
        mode: DriveSyncMode,
        lease: &File,
        cancel: &Cancellation,
        progress: impl FnMut(TransferProgress),
    ) -> Result<RunResult> {
        let mut args = vec![
            "bisync".into(),
            "google-drive:".into(),
            pair.local.as_os_str().into(),
            "--workdir".into(),
            pair.work.as_os_str().into(),
            "--use-json-log".into(),
            "--log-level".into(),
            "INFO".into(),
            "--stats".into(),
            "1s".into(),
        ];
        if matches!(mode, DriveSyncMode::Initialize) {
            args.push("--resync".into());
        }
        args.extend(drive_sync_scope(pair.config, pair.folder_id));
        // Transfers can take time. The user can request the standard graceful stop.
        self.execute_observed(&args, Duration::MAX, cancel, Some(lease), progress)
    }
}

fn drive_sync_scope(config: &Path, folder_id: &str) -> [OsString; 6] {
    [
        "--config".into(),
        config.as_os_str().into(),
        "--drive-root-folder-id".into(),
        folder_id.into(),
        "--drive-skip-gdocs".into(),
        "--drive-skip-shortcuts".into(),
    ]
}

pub fn check_engine() -> Result<String> {
    Engine::bundled()?;
    Ok(PINNED_VERSION.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn expired_google_authorization_prompts_for_sign_in() {
        let _test_guard = TEST_EXEC_LOCK.lock().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fake-rclone");
        std::fs::write(&path, format!(
            "#!/bin/sh\nif [ \"$1\" = version ]; then\n    printf '%s\\n' '{PINNED_VERSION}'\n    exit 0\nfi\nprintf '%s\\n' 'oauth2: \"invalid_grant\" \"Token has been expired or revoked.\"' >&2\nexit 1\n"
        )).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let engine = Engine::open(&path).unwrap();
        let lease = tempfile::tempfile().unwrap();
        let error = engine
            .verify_drive_config(Path::new("/dev/null"), &lease, &Cancellation::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("Click Sign in again"));
        assert!(!error.contains("invalid_grant"));
    }

    #[test]
    fn rejects_wrong_version_and_busy_engine() {
        let _test_guard = TEST_EXEC_LOCK.lock().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fake-rclone");
        std::fs::write(&path, "#!/bin/sh\nprintf 'rclone v0.0.0\\n'\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Engine::open(&path).is_err());
        std::fs::write(&path, format!("#!/bin/sh\nprintf '{PINNED_VERSION}\\n'\n")).unwrap();
        let engine = Engine::open(&path).unwrap();
        let clone = engine.clone();
        let _guard = engine.gate.lock().unwrap();
        assert!(
            clone
                .execute(
                    &["version".into()],
                    Duration::from_secs(1),
                    &Cancellation::default()
                )
                .is_err()
        );
    }
}
