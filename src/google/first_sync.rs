use super::{SyncEvent, google_agent, google_metadata, picker, storage, verify_account};
use crate::{
    rclone::{
        Cancellation, DrivePairPaths, DriveSyncMode, Engine, Outcome, PINNED_VERSION, PairState,
        RunResult,
    },
    state::{Store, validate_folder},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

pub enum Status {
    ChooseDriveFolder,
    ChooseLocalFolder,
    CanReview,
    Ready,
    Held(Recovery),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    DeletionGuard,
    EngineSafetyStop,
    UnconfirmedDownload,
    Cancelled,
    Interrupted,
    TimedOut,
    Unknown,
    BeforeLaunch,
    InvalidInvocation,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Recovery {
    pub first_sync: bool,
    pub reason: StopReason,
}

impl Recovery {
    fn from_run(run: &crate::state::RunSummary) -> Self {
        let reason = match (run.outcome.as_str(), run.exit_code) {
            // Exit 1 with an attention outcome means the supervisor saw the
            // structured deletion guard. Plain exit 1 is recorded as failed.
            ("attention", Some(1)) => StopReason::DeletionGuard,
            ("attention", Some(0)) if run.mode == "initialize" => StopReason::UnconfirmedDownload,
            ("attention", _) => StopReason::EngineSafetyStop,
            ("cancelled", _) if run.exit_code.is_none() && run.signal.is_none() => {
                StopReason::BeforeLaunch
            }
            ("cancelled", _) => StopReason::Cancelled,
            ("interrupted", _) => StopReason::Interrupted,
            ("timeout", _) => StopReason::TimedOut,
            ("unknown" | "running", _) => StopReason::Unknown,
            ("not_started", _) => StopReason::BeforeLaunch,
            ("invalid", _) => StopReason::InvalidInvocation,
            _ => StopReason::Failed,
        };
        Self {
            first_sync: run.mode == "initialize",
            reason,
        }
    }
}

impl Status {
    pub fn folders_locked(&self) -> bool {
        matches!(self, Self::Ready | Self::Held(_))
    }
}

pub fn status(store: &Store) -> Result<Status> {
    let has_pair: bool =
        store
            .connection
            .query_row("SELECT EXISTS(SELECT 1 FROM sync_pairs)", [], |row| {
                row.get(0)
            })?;
    if has_pair {
        let (pair, _, state) = store.load_single_pair()?;
        return Ok(if state == PairState::Ready {
            Status::Ready
        } else {
            let recovery = store
                .recent_runs()?
                .into_iter()
                .find(|run| run.pair_id == pair)
                .map_or(
                    Recovery {
                        first_sync: false,
                        reason: StopReason::Unknown,
                    },
                    |run| Recovery::from_run(&run),
                );
            Status::Held(recovery)
        });
    }
    if picker::saved_selection(store)?.is_none() {
        return Ok(Status::ChooseDriveFolder);
    }
    if store.folder()?.is_none() {
        return Ok(Status::ChooseLocalFolder);
    }
    Ok(Status::CanReview)
}

#[derive(Clone)]
pub struct Review {
    pub drive_path: String,
    pub local_path: PathBuf,
}

pub struct Prepared {
    pub review: Review,
    selection: picker::Selection,
    config_path: PathBuf,
    local_identity: (u64, u64),
    drive_ancestors: Vec<String>,
}

pub fn prepare(store: &Store, cancel: &Cancellation) -> Result<Prepared> {
    store.ensure_setup_editable()?;
    let local_path = store.folder()?.context("Choose a local folder first.")?;
    let local_identity = local_identity(store, &local_path)?;
    let selection =
        picker::saved_selection(store)?.context("Choose a folder in My Drive first.")?;
    let connection = storage::load(store)?.context("Sign in to Google first.")?;
    let engine = Engine::bundled()?;
    let (drive_path, drive_ancestors) =
        verify_drive_folder(store, &engine, &connection, &selection.id, cancel)?;
    Ok(Prepared {
        review: Review {
            drive_path,
            local_path,
        },
        selection,
        config_path: connection.config_path(store),
        local_identity,
        drive_ancestors,
    })
}

pub fn start(
    store: &mut Store,
    prepared: Prepared,
    cancel: &Cancellation,
    notify: impl FnMut(SyncEvent),
) -> Result<Outcome> {
    store.ensure_setup_editable()?;
    ensure!(
        !cancel.requested(),
        "First sync cancelled before any transfer."
    );
    let connection = storage::load(store)?.context("Sign in to Google first.")?;
    let local = &prepared.review.local_path;
    ensure!(
        connection.config_path(store) == prepared.config_path
            && store.folder()?.as_ref() == Some(local)
            && picker::saved_selection(store)?.as_ref() == Some(&prepared.selection),
        "Your setup changed. Review the folders again before starting."
    );
    let engine = Engine::bundled()?;
    let folder = &prepared.selection.id;
    let (latest_path, latest_ancestors) =
        verify_drive_folder(store, &engine, &connection, folder, cancel)?;
    ensure!(
        latest_path == prepared.review.drive_path && latest_ancestors == prepared.drive_ancestors,
        "The Drive folder moved or was renamed. Review both folders again."
    );
    let lease = store.child_lease()?;
    engine.check_first_sync_source(&prepared.config_path, folder, &lease, cancel)?;
    initialize_with_journal(
        store,
        &engine,
        &connection.account,
        &prepared,
        cancel,
        notify,
    )
}

fn initialize_with_journal(
    store: &mut Store,
    engine: &Engine,
    account: &storage::Account,
    prepared: &Prepared,
    cancel: &Cancellation,
    mut notify: impl FnMut(SyncEvent),
) -> Result<Outcome> {
    let local = &prepared.review.local_path;
    let folder = &prepared.selection.id;
    let lease = store.child_lease()?;
    ensure!(
        local_identity(store, local)? == prepared.local_identity,
        "The local folder changed since review. Review it again before starting."
    );
    ensure!(
        !cancel.requested(),
        "First sync cancelled before any transfer."
    );

    let work = tempfile::Builder::new()
        .prefix("drive-pair-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&store.directory)?;
    File::open(&store.directory)?.sync_all()?;
    let definition = json!({
        "type": "google-drive", "version": 1, "engine": PINNED_VERSION,
        "account": account.permission_id, "drive_root": account.root_id,
        "drive_folder": folder, "drive_label": prepared.review.drive_path,
        "drive_ancestors": prepared.drive_ancestors,
        "local_path": local.as_os_str().as_bytes(), "local_device": prepared.local_identity.0,
        "local_inode": prepared.local_identity.1, "work_path": work.path().as_os_str().as_bytes(),
        "skip_gdocs": true, "skip_shortcuts": true,
    })
    .to_string();
    let run = store.reserve_initial_run(&definition)?;
    let work = work.keep();
    if let Err(error) = check_local_before_launch(store, local, prepared.local_identity) {
        store.finish_run(run, None, false)?;
        return Err(error);
    }
    notify(SyncEvent::Started);
    let result = engine
        .sync_drive_pair(
            DrivePairPaths {
                config: &prepared.config_path,
                folder_id: folder,
                local,
                work: &work,
            },
            DriveSyncMode::Initialize,
            &lease,
            cancel,
            |progress| notify(SyncEvent::Progress(progress)),
        )
        .map(|mut result| {
            if result.outcome == Outcome::Success
                && !contains_download(local, prepared.local_identity)
            {
                result.outcome = Outcome::NeedsAttention;
            }
            result
        });
    finish(store, run, result)
}

fn finish(store: &mut Store, run: i64, result: Result<RunResult>) -> Result<Outcome> {
    match result {
        Ok(result) => {
            store.finish_run(run, Some(&result), true)?;
            Ok(result.outcome)
        }
        Err(_) => {
            store.finish_run(run, None, true)?;
            anyhow::bail!(
                "Could not confirm the first sync result. Review the local folder before continuing."
            )
        }
    }
}

fn local_identity(store: &Store, local: &Path) -> Result<(u64, u64)> {
    ensure!(
        local.is_absolute()
            && !local.starts_with(&store.directory)
            && !store.directory.starts_with(local),
        "Choose a local folder separate from the app’s private data."
    );
    let canonical = local
        .canonicalize()
        .context("The local folder is unavailable. Reconnect it or choose another folder.")?;
    ensure!(
        canonical == local,
        "The local folder moved or became a shortcut. Choose it again."
    );
    let metadata = fs::symlink_metadata(local)?;
    ensure!(metadata.is_dir(), "Choose a local folder again.");
    ensure!(
        validate_folder(local)? == local,
        "The local folder changed while it was being checked."
    );
    Ok((metadata.dev(), metadata.ino()))
}

fn contains_download(path: &Path, expected: (u64, u64)) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_dir() && (metadata.dev(), metadata.ino()) == expected)
        && fs::read_dir(path)
            .is_ok_and(|mut entries| entries.next().is_some_and(|entry| entry.is_ok()))
}

pub(super) fn check_local_location(store: &Store, path: &Path, expected: (u64, u64)) -> Result<()> {
    let metadata = fs::symlink_metadata(path).context("The local folder is unavailable.")?;
    ensure!(
        path.canonicalize()? == path
            && !path.starts_with(&store.directory)
            && !store.directory.starts_with(path)
            && metadata.is_dir()
            && (metadata.dev(), metadata.ino()) == expected,
        "Reconnect the original local folder before continuing."
    );
    Ok(())
}

fn check_local_before_launch(store: &Store, path: &Path, expected: (u64, u64)) -> Result<()> {
    check_local_location(store, path, expected)?;
    ensure!(
        fs::read_dir(path)?.next().transpose()?.is_none(),
        "The local folder is no longer empty. First sync did not start."
    );
    Ok(())
}

pub(super) fn verify_drive_folder(
    store: &Store,
    engine: &Engine,
    connection: &storage::Connection,
    id: &str,
    cancel: &Cancellation,
) -> Result<(String, Vec<String>)> {
    // rclone refreshes the token when needed. This read-only command also
    // confirms the active config is still usable before we read its token.
    engine.verify_drive_config(
        &connection.config_path(store),
        &store.child_lease()?,
        cancel,
    )?;
    let token = storage::access_token(store, connection)?;
    let agent = google_agent();
    let account = verify_account(&agent, &token, cancel)?;
    ensure!(
        account.permission_id == connection.account.permission_id
            && account.root_id == connection.account.root_id,
        "The Google account changed. Sign in again before syncing."
    );
    verify_ancestry(id, &account.root_id, |parent| {
        ensure!(!cancel.requested(), "The Google Drive check was cancelled.");
        google_metadata(
            &agent,
            &token,
            &format!(
                "https://www.googleapis.com/drive/v3/files/{parent}?fields=id,name,mimeType,trashed,parents,driveId"
            ),
        )
    })
}

fn verify_ancestry(
    id: &str,
    root: &str,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<(String, Vec<String>)> {
    ensure!(id != root, "Choose a folder inside My Drive.");
    let mut path = Vec::new();
    let mut ancestors = Vec::new();
    let mut visited = HashSet::new();
    let mut current = id.to_owned();
    while current != root {
        ensure!(
            path.len() < 100 && picker::valid_id(&current) && visited.insert(current.clone()),
            "Could not confirm that the selected folder belongs to My Drive."
        );
        let item = get(&current)?;
        ensure!(
            item["id"] == current
                && item["mimeType"] == "application/vnd.google-apps.folder"
                && item["trashed"] == false
                && item.get("driveId").is_none(),
            "The selected folder is no longer available in My Drive."
        );
        let name = item["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .context("Drive returned a folder without a name.")?;
        path.push(name.to_owned());
        let parents = item["parents"]
            .as_array()
            .filter(|parents| parents.len() == 1)
            .context("Could not trace the selected folder back to My Drive.")?;
        current = parents[0]
            .as_str()
            .context("Drive returned an invalid parent folder.")?
            .into();
        ancestors.push(current.clone());
    }
    path.push("My Drive".into());
    path.reverse();
    Ok((path.join(" / "), ancestors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_pair_recovers_the_recorded_reason_after_restart() {
        for (result, expected) in [
            (
                Some(RunResult {
                    outcome: Outcome::NeedsAttention,
                    exit_code: Some(1),
                    signal: None,
                    forced_stop: false,
                    stdout: String::new(),
                    stderr: String::new(),
                    output_truncated: false,
                    deletion_safety_stop: true,
                }),
                StopReason::DeletionGuard,
            ),
            (None, StopReason::Unknown),
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let mut store = Store::open(fixture.path()).unwrap();
            let run = store.reserve_initial_run("{}").unwrap();
            if let Some(result) = result {
                store.finish_run(run, Some(&result), true).unwrap();
            }
            drop(store);

            let reopened = Store::open(fixture.path()).unwrap();
            let status = status(&reopened).unwrap();
            assert!(status.folders_locked());
            assert!(matches!(
                status,
                Status::Held(Recovery { first_sync: true, reason }) if reason == expected
            ));
        }
    }

    #[test]
    #[ignore = "requires pinned rclone; uses local alias only"]
    fn confirmed_first_sync_copies_files_and_commits_the_result() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("drive source");
        let local = fixture.path().join("local destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&local).unwrap();
        fs::write(source.join("test file.txt"), b"disposable file").unwrap();
        let app = fixture.path().join("app");
        let mut store = Store::open(&app).unwrap();
        let config = app.join("fixture.conf");
        fs::write(
            &config,
            format!(
                "[google-drive]\ntype = alias\nremote = {}\n",
                source.display()
            ),
        )
        .unwrap();
        let executable = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/rclone");
        let engine = Engine::open(&executable).unwrap();
        let account = storage::Account {
            label: "Fixture".into(),
            permission_id: "test-user".into(),
            root_id: "test-root".into(),
        };
        let prepared = Prepared {
            review: Review {
                drive_path: "My Drive / Test".into(),
                local_path: local.clone(),
            },
            selection: picker::Selection {
                id: "test-folder".into(),
                path: "My Drive / Test".into(),
            },
            config_path: config,
            local_identity: local_identity(&store, &local).unwrap(),
            drive_ancestors: vec!["test-root".into()],
        };
        let cancel = Cancellation::default();
        engine
            .check_first_sync_source(
                &prepared.config_path,
                &prepared.selection.id,
                &store.child_lease().unwrap(),
                &cancel,
            )
            .unwrap();
        let mut progress_seen = false;
        let run =
            initialize_with_journal(&mut store, &engine, &account, &prepared, &cancel, |event| {
                if let SyncEvent::Progress(progress) = event {
                    progress_seen |= progress.bytes > 0 && progress.total_bytes.is_some();
                }
            })
            .unwrap();
        assert_eq!(run, Outcome::Success);
        assert!(progress_seen);
        assert_eq!(
            fs::read(local.join("test file.txt")).unwrap(),
            b"disposable file"
        );
        assert_eq!(
            fs::read(source.join("test file.txt")).unwrap(),
            b"disposable file"
        );
        drop(store);
        let store = Store::open(&app).unwrap();
        assert!(matches!(status(&store).unwrap(), Status::Ready));
        assert_eq!(store.recent_runs().unwrap()[0].outcome, "success");
        let (_, definition, _) = store.load_single_pair().unwrap();
        let pair: Value = serde_json::from_str(&definition).unwrap();
        assert_eq!(pair["drive_folder"], "test-folder");
        assert_eq!(pair["skip_gdocs"], true);
    }

    #[test]
    fn verifies_ancestry_and_rejects_trashed_shared_or_replaced_folders() {
        let folder = |id: &str, name: &str, parent: &str| {
            json!({
                "id": id, "name": name, "mimeType": "application/vnd.google-apps.folder", "trashed": false, "parents": [parent]
            })
        };
        let child = folder("leaf", "Test", "parent");
        let parent = folder("parent", "Projects", "root-id");
        let check = |leaf: Value, ancestor: Value| {
            verify_ancestry("leaf", "root-id", |id| match id {
                "leaf" => Ok(leaf.clone()),
                "parent" => Ok(ancestor.clone()),
                _ => anyhow::bail!("Unexpected folder ID"),
            })
        };
        assert_eq!(
            check(child.clone(), parent.clone()).unwrap(),
            (
                "My Drive / Projects / Test".into(),
                vec!["parent".into(), "root-id".into()]
            )
        );
        for change in [
            json!({"trashed": true}),
            json!({"driveId": "shared-drive"}),
            json!({"id": "replacement"}),
            json!({"parents": ["leaf"]}),
        ] {
            let mut wrong = parent.clone();
            wrong
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            assert!(check(child.clone(), wrong).is_err());
        }
    }

    #[test]
    fn blocks_local_changes_between_review_and_launch() {
        let fixture = tempfile::tempdir().unwrap();
        let local = fixture.path().join("downloads");
        fs::create_dir(&local).unwrap();
        let store = Store::open(&fixture.path().join("app")).unwrap();
        let expected = local_identity(&store, &local).unwrap();
        let added = local.join("added-after-review.txt");
        fs::write(&added, "keep me").unwrap();
        assert!(check_local_before_launch(&store, &local, expected).is_err());
        assert_eq!(fs::read_to_string(&added).unwrap(), "keep me");
        fs::rename(&local, fixture.path().join("old-downloads")).unwrap();
        fs::create_dir(&local).unwrap();
        assert!(check_local_before_launch(&store, &local, expected).is_err());
        assert!(!contains_download(&local, expected));
    }
}
