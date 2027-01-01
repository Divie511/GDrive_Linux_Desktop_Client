use super::{SyncEvent, first_sync, picker, storage};
use crate::{
    rclone::{
        Cancellation, DrivePairPaths, DriveSyncMode, Engine, Outcome, PINNED_VERSION, PairState,
    },
    state::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

struct SavedPair {
    id: i64,
    local: PathBuf,
    local_identity: (u64, u64),
    work: PathBuf,
    record: Value,
}

impl SavedPair {
    fn ready(store: &Store) -> Result<Self> {
        let (id, definition, state) = store.load_single_pair()?;
        ensure!(
            state == PairState::Ready,
            "This folder pair needs review before syncing."
        );
        let record: Value =
            serde_json::from_str(&definition).context("The saved folder pair is unreadable.")?;
        ensure!(
            record["type"] == "google-drive"
                && record["version"] == 1
                && record["engine"] == PINNED_VERSION
                && record["skip_gdocs"] == true
                && record["skip_shortcuts"] == true,
            "This build cannot use the saved folder pair."
        );
        let path = |key: &str| -> Result<PathBuf> {
            let bytes: Vec<u8> = serde_json::from_value(record[key].clone())
                .context("The saved folder location is unreadable.")?;
            Ok(PathBuf::from(OsString::from_vec(bytes)))
        };
        let identity = |key: &str| {
            record[key]
                .as_u64()
                .context("The saved local folder identity is missing.")
        };
        let pair = Self {
            id,
            local: path("local_path")?,
            local_identity: (identity("local_device")?, identity("local_inode")?),
            work: path("work_path")?,
            record,
        };
        ensure!(
            store.folder()?.as_ref() == Some(&pair.local),
            "The local folder choice changed. Review the folder pair before continuing."
        );
        pair.check_local(store)?;
        Ok(pair)
    }

    fn check_local(&self, store: &Store) -> Result<()> {
        first_sync::check_local_location(store, &self.local, self.local_identity)
    }

    fn check_work(&self, store: &Store) -> Result<()> {
        let available = self.work.parent() == Some(store.directory.as_path())
            && self
                .work
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("drive-pair-"))
            && fs::symlink_metadata(&self.work)
                .is_ok_and(|metadata| metadata.is_dir() && metadata.mode() & 0o077 == 0)
            && fs::read_dir(&self.work)
                .is_ok_and(|mut entries| entries.next().is_some_and(|entry| entry.is_ok()));
        ensure!(
            available,
            "The saved sync history is unavailable. Restore the app data before syncing."
        );
        Ok(())
    }

    fn check_selection(&self, store: &Store) -> Result<picker::Selection> {
        let selection =
            picker::saved_selection(store)?.context("The saved Drive folder is missing.")?;
        ensure!(
            self.record["drive_folder"] == selection.id,
            "The Drive folder choice changed. Review the folder pair before continuing."
        );
        Ok(selection)
    }
}

pub(super) fn shortcut_folder(store: &Store, parent: &str) -> Result<(PathBuf, (u64, u64))> {
    let pair = SavedPair::ready(store)?;
    ensure!(
        pair.check_selection(store)?.id == parent,
        "The Drive folder changed. Refresh the document list and try again."
    );
    Ok((pair.local, pair.local_identity))
}

pub fn automatic_enabled(store: &Store) -> Result<bool> {
    let value: Option<Vec<u8>> = store
        .connection
        .query_row(
            "SELECT value FROM settings WHERE key = 'automatic_sync'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() == Some(b"1"))
}

pub fn set_automatic(store: &Store, enabled: bool) -> Result<()> {
    store.connection.execute(
        "INSERT INTO settings(key, value) VALUES ('automatic_sync', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [if enabled {
            b"1".as_slice()
        } else {
            b"0".as_slice()
        }],
    )?;
    Ok(())
}

pub fn run(
    store: &mut Store,
    cancel: &Cancellation,
    notify: impl FnMut(SyncEvent),
) -> Result<Outcome> {
    ensure!(!cancel.requested(), "Sync cancelled before any transfer.");
    let pair = SavedPair::ready(store)?;
    pair.check_work(store)?;
    let selection = pair.check_selection(store)?;
    let connection = storage::load(store)?.context("Sign in to Google before syncing.")?;
    ensure!(
        pair.record["account"] == connection.account.permission_id
            && pair.record["drive_root"] == connection.account.root_id,
        "Reconnect the Google account used for the first sync."
    );
    let engine = Engine::bundled()?;
    let (_, ancestors) =
        first_sync::verify_drive_folder(store, &engine, &connection, &selection.id, cancel)?;
    ensure!(
        pair.record["drive_ancestors"] == serde_json::to_value(ancestors)?,
        "The Drive folder moved. Return it to its original location before syncing."
    );
    run_verified(
        store,
        &engine,
        pair,
        &connection.config_path(store),
        &selection.id,
        cancel,
        notify,
    )
}

fn run_verified(
    store: &mut Store,
    engine: &Engine,
    pair: SavedPair,
    config: &Path,
    folder_id: &str,
    cancel: &Cancellation,
    mut notify: impl FnMut(SyncEvent),
) -> Result<Outcome> {
    let lease = store.child_lease()?;
    pair.check_local(store)?;
    pair.check_work(store)?;
    ensure!(!cancel.requested(), "Sync cancelled before any transfer.");

    let run = store.begin_run(pair.id, false)?;
    notify(SyncEvent::Started);
    let result = engine.sync_drive_pair(
        DrivePairPaths {
            config,
            folder_id,
            local: &pair.local,
            work: &pair.work,
        },
        DriveSyncMode::Normal,
        &lease,
        cancel,
        |progress| notify(SyncEvent::Progress(progress)),
    );
    match result {
        Ok(mut result) => {
            // The supervisor only returns cancellation without an exit status
            // when it observes the request before it spawns the engine.
            let spawned = !(result.outcome == Outcome::Cancelled
                && result.exit_code.is_none()
                && result.signal.is_none());
            if result.outcome == Outcome::Success && pair.check_local(store).is_err() {
                result.outcome = Outcome::Failed;
            }
            store.finish_run(run, Some(&result), spawned)?;
            Ok(result.outcome)
        }
        Err(_) => {
            store.finish_run(run, None, true)?;
            anyhow::bail!(
                "Could not confirm the sync result. Review your folders before syncing again."
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::shortcut;
    use oauth2::url::Url;
    use serde_json::json;
    use std::os::unix::{ffi::OsStrExt, fs::DirBuilderExt};

    #[test]
    #[ignore = "requires pinned rclone; uses a disposable local alias"]
    fn saved_drive_pair_uploads_and_downloads_without_syncing_shortcuts() {
        let fixture = tempfile::tempdir().unwrap();
        let app = fixture.path().join("app");
        let cloud = fixture.path().join("cloud");
        let local = fixture.path().join("local");
        fs::create_dir(&cloud).unwrap();
        fs::create_dir(&local).unwrap();
        let mut store = Store::open(&app).unwrap();
        let local = store.save_folder(&local).unwrap();
        let work = store.directory.join("drive-pair-test");
        fs::DirBuilder::new().mode(0o700).create(&work).unwrap();
        let config = app.join("fixture.conf");
        fs::write(
            &config,
            format!(
                "[google-drive]\ntype = alias\nremote = {}\n",
                cloud.display()
            ),
        )
        .unwrap();
        for name in ["first.txt", "second.txt", "removed.txt"] {
            fs::write(cloud.join(name), name).unwrap();
        }
        let executable = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/rclone");
        let engine = Engine::open(&executable).unwrap();
        let cancel = Cancellation::default();
        let metadata = fs::metadata(&local).unwrap();
        // Version 1 matches the data already saved by existing pre-alpha builds.
        let definition = json!({
            "type": "google-drive", "version": 1, "engine": PINNED_VERSION,
            "account": "fixture-user", "drive_root": "root", "drive_folder": "leaf",
            "drive_label": "My Drive / Test", "drive_ancestors": ["root"],
            "local_path": local.as_os_str().as_bytes(), "local_device": metadata.dev(),
            "local_inode": metadata.ino(), "work_path": work.as_os_str().as_bytes(),
            "skip_gdocs": true, "skip_shortcuts": true,
        })
        .to_string();
        let id = store.reserve_initial_run(&definition).unwrap();
        let initial = engine
            .sync_drive_pair(
                DrivePairPaths {
                    config: &config,
                    folder_id: "leaf",
                    local: &local,
                    work: &work,
                },
                DriveSyncMode::Initialize,
                &store.child_lease().unwrap(),
                &cancel,
                |_| {},
            )
            .unwrap();
        assert_eq!(initial.outcome, Outcome::Success, "{}", initial.stderr);
        store.finish_run(id, Some(&initial), true).unwrap();
        assert!(!automatic_enabled(&store).unwrap());
        set_automatic(&store, true).unwrap();
        drop(store);

        let mut store = Store::open(&app).unwrap();
        assert!(automatic_enabled(&store).unwrap());
        let pair = SavedPair::ready(&store).unwrap();
        let collision = local.join("Project notes (Google Drive link).html");
        fs::write(&collision, "Keep this ordinary file").unwrap();
        let url = Url::parse("https://docs.google.com/document/d/abc123/edit?x=1&y=2").unwrap();
        let save = || {
            shortcut::save(
                &store,
                &local,
                pair.local_identity,
                "abc123",
                "Project notes",
                &url,
            )
            .unwrap()
        };
        let link = save();
        assert_ne!(link, collision);
        assert_eq!(save(), link);
        assert!(
            fs::read_to_string(&link)
                .unwrap()
                .contains("edit?x=1&amp;y=2")
        );

        let cancelled = Cancellation::default();
        assert_eq!(
            run_verified(
                &mut store,
                &engine,
                pair,
                &config,
                "leaf",
                &cancelled,
                |event| {
                    if matches!(event, SyncEvent::Started) {
                        cancelled.request();
                    }
                }
            )
            .unwrap(),
            Outcome::Cancelled
        );
        let saved = SavedPair::ready(&store).unwrap();
        fs::write(local.join("new local.txt"), "upload").unwrap();
        fs::write(cloud.join("new cloud.txt"), "download").unwrap();
        fs::remove_file(local.join("removed.txt")).unwrap();
        let mut progress_seen = false;
        let result = run_verified(
            &mut store,
            &engine,
            saved,
            &config,
            "leaf",
            &cancel,
            |event| {
                if let SyncEvent::Progress(progress) = event {
                    progress_seen |= progress.bytes > 0 && progress.total_bytes.is_some();
                }
            },
        )
        .unwrap();
        assert_eq!(result, Outcome::Success);
        assert!(progress_seen);
        assert_eq!(
            fs::read_to_string(cloud.join("new local.txt")).unwrap(),
            "upload"
        );
        assert_eq!(
            fs::read_to_string(local.join("new cloud.txt")).unwrap(),
            "download"
        );
        assert!(!cloud.join("removed.txt").exists());
        assert!(!cloud.join(link.file_name().unwrap()).exists());
        assert!(link.is_symlink());
        assert_eq!(
            fs::read_to_string(cloud.join(collision.file_name().unwrap())).unwrap(),
            "Keep this ordinary file"
        );
        let runs = store.recent_runs().unwrap();
        assert_eq!(
            (runs[0].mode.as_str(), runs[0].outcome.as_str()),
            ("normal", "success")
        );
        assert_eq!(runs[1].outcome, "cancelled");
        assert_eq!(runs[2].mode, "initialize");
    }
}
