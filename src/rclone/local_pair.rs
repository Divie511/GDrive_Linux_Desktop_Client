//! Persisted local-only feasibility harness. Not a Google Drive pair or a UI API.
use super::{Cancellation, Engine, Outcome, RunResult};
use crate::state::{RunSummary, Store};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairState {
    New,
    Ready,
    Running,
    NeedsAttention,
}

struct Location {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Location {
    fn encode(&self) -> serde_json::Value {
        use std::os::unix::ffi::OsStrExt;
        serde_json::json!({"path": self.path.as_os_str().as_bytes(), "device": self.device, "inode": self.inode})
    }

    fn decode(value: &serde_json::Value) -> Result<Self> {
        use std::os::unix::ffi::OsStringExt;
        let bytes: Vec<u8> = serde_json::from_value(value["path"].clone())?;
        let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        if !path.is_absolute() {
            bail!("The saved location must be absolute.");
        }
        Ok(Self {
            path,
            device: value["device"]
                .as_u64()
                .context("Missing folder identity.")?,
            inode: value["inode"]
                .as_u64()
                .context("Missing folder identity.")?,
        })
    }

    fn open(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .context("A sync location is unavailable.")?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir() {
            bail!("A sync location must be a directory.");
        }
        Ok(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn check(&self) -> Result<()> {
        let metadata =
            fs::symlink_metadata(&self.path).context("Reconnect the original sync location.")?;
        if !metadata.is_dir() || metadata.dev() != self.device || metadata.ino() != self.inode {
            bail!("A sync location was replaced. Review the folder before continuing.");
        }
        Ok(())
    }
}

/// A persisted test pair. Retains engine history and refuses automatic resync.
/// A nonempty work directory is never reopened as a new pair.
pub struct LocalPair {
    engine: Engine,
    source: Location,
    destination: Location,
    work: Location,
    _lock: File,
    state: PairState,
    store: Store,
    pair_id: i64,
}

impl LocalPair {
    pub fn create_for_testing(
        engine: Engine,
        source: &Path,
        destination: &Path,
        work: &Path,
    ) -> Result<Self> {
        let source = Location::open(source)?;
        let destination = Location::open(destination)?;
        let work = Location::open(work)?;
        let paths = [&source.path, &destination.path, &work.path];
        for a in 0..paths.len() {
            for b in a + 1..paths.len() {
                if paths[a].starts_with(paths[b]) || paths[b].starts_with(paths[a]) {
                    bail!(
                        "Sync folders and engine state must be separate, non-overlapping directories."
                    );
                }
            }
        }
        require_empty(&destination.path)?;
        require_empty(&work.path)?;
        // Claim the directory once. Keeping this file also prevents accidental reinitialization.
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(work.path.join("pair.lock"))?;
        lock.try_lock_exclusive()?;
        let store = Store::open(&work.path.join("app"))?;
        let definition = serde_json::json!({"version": 1, "engine": super::PINNED_VERSION,
            "source": source.encode(), "destination": destination.encode(), "work": work.encode()})
        .to_string();
        let pair_id = store.create_pair(&definition)?;
        Ok(Self {
            engine,
            source,
            destination,
            work,
            _lock: lock,
            state: PairState::New,
            store,
            pair_id,
        })
    }

    pub fn reopen_for_testing(engine: Engine, work: &Path) -> Result<Self> {
        let actual_work = work.canonicalize()?;
        let app = actual_work.join("app");
        if !app.join("state.sqlite").is_file() {
            bail!("The saved pair database is missing.");
        }
        let store = Store::open(&app)?;
        let (pair_id, definition, state) = store.load_single_pair()?;
        let definition: serde_json::Value = serde_json::from_str(&definition)?;
        if definition["version"] != 1 || definition["engine"] != super::PINNED_VERSION {
            bail!(
                "This saved pair requires a different engine or format. Review it before continuing."
            );
        }
        let source = Location::decode(&definition["source"])?;
        let destination = Location::decode(&definition["destination"])?;
        let work = Location::decode(&definition["work"])?;
        if actual_work != work.path {
            bail!("The pair's engine state was moved.");
        }
        work.check()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(work.path.join("pair.lock"))?;
        lock.try_lock_exclusive()?;
        Ok(Self {
            engine,
            source,
            destination,
            work,
            _lock: lock,
            state,
            store,
            pair_id,
        })
    }

    pub fn recent_runs(&self) -> Result<Vec<RunSummary>> {
        self.store.recent_runs()
    }

    pub fn state(&self) -> PairState {
        self.state
    }

    pub fn initialize(&mut self, cancel: &Cancellation) -> Result<RunResult> {
        if self.state != PairState::New {
            bail!("Initialization is only allowed once for a fresh pair.");
        }
        self.run(true, cancel)
    }

    pub fn sync(&mut self, cancel: &Cancellation) -> Result<RunResult> {
        if self.state != PairState::Ready {
            bail!("This pair needs review before syncing can continue.");
        }
        self.run(false, cancel)
    }

    fn run(&mut self, initialize: bool, cancel: &Cancellation) -> Result<RunResult> {
        // Fail closed, including preflight or spawn errors. Never retry as resync.
        self.state = PairState::NeedsAttention;
        let run_id = self.store.begin_run(self.pair_id, initialize)?;
        if let Err(error) = self.preflight(initialize) {
            self.store.finish_run(run_id, None, false)?;
            return Err(error);
        }
        let args = self.arguments(initialize);
        let lease = match self.store.child_lease() {
            Ok(lease) => lease,
            Err(error) => {
                self.store.finish_run(run_id, None, false)?;
                return Err(error);
            }
        };
        let result = match self.engine.execute_with_lease(
            &args,
            Duration::from_secs(300),
            cancel,
            Some(&lease),
        ) {
            Ok(result) => result,
            Err(error) => {
                // A supervisor I/O error may follow partial transfers. Do not guess.
                self.store.finish_run(run_id, None, true)?;
                return Err(error);
            }
        };
        self.store.finish_run(run_id, Some(&result), true)?;
        if result.outcome == Outcome::Success {
            self.state = PairState::Ready;
        }
        Ok(result)
    }

    fn preflight(&self, initialize: bool) -> Result<()> {
        self.source.check()?;
        self.destination.check()?;
        self.work.check()?;
        if initialize {
            require_empty(&self.destination.path)?;
        }
        Ok(())
    }

    fn arguments(&self, initialize: bool) -> Vec<OsString> {
        let mut args = vec![
            "bisync".into(),
            self.source.path.as_os_str().to_owned(),
            self.destination.path.as_os_str().to_owned(),
            "--config".into(),
            "/dev/null".into(),
            "--workdir".into(),
            self.work.path.join("bisync").into_os_string(),
            "--use-json-log".into(),
            "--log-level".into(),
            "INFO".into(),
        ];
        if initialize {
            args.push("--resync".into());
        }
        args
    }
}

fn require_empty(path: &Path) -> Result<()> {
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        bail!("Initialization requires an empty destination and fresh engine state.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn journal_write_failure_prevents_launch() {
        let _guard = super::super::TEST_EXEC_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        let work = dir.path().join("work");
        for path in [&source, &destination, &work] {
            fs::create_dir(path).unwrap();
        }
        let executable = dir.path().join("fake-engine");
        let marker = dir.path().join("must-not-exist");
        fs::write(&executable, format!("#!/bin/sh\nif [ \"$1\" = version ]; then printf 'rclone v1.76.0\\n'; exit 0; fi\nprintf 'started' > '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let mut pair = LocalPair::create_for_testing(
            Engine::open(&executable).unwrap(),
            &source,
            &destination,
            &work,
        )
        .unwrap();
        pair.store.connection.execute_batch("CREATE TRIGGER fail_start BEFORE INSERT ON sync_runs BEGIN SELECT RAISE(ABORT, 'test write failure'); END;").unwrap();
        assert!(pair.initialize(&Cancellation::default()).is_err());
        assert!(!marker.exists());
        assert!(pair.recent_runs().unwrap().is_empty());
    }
}
