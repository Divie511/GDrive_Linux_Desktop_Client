pub use crate::journal::RunSummary;
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use rusqlite::Connection;
use std::{
    env,
    fs::{self, File, OpenOptions},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub struct Store {
    pub(crate) connection: Connection,
    pub(crate) directory: PathBuf,
    _lock: File,
}

pub fn data_directory() -> Result<PathBuf> {
    if let Some(path) = env::var_os("XDG_DATA_HOME").filter(|path| Path::new(path).is_absolute()) {
        return Ok(PathBuf::from(path).join("drive-desktop"));
    }
    let home = env::var_os("HOME").context("Your home folder could not be found.")?;
    let home = PathBuf::from(home);
    if !home.is_absolute() {
        bail!("Your home folder must be an absolute path.");
    }
    Ok(home.join(".local/share/drive-desktop"))
}

impl Store {
    pub fn open(directory: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() {
            bail!("The app data location must be a directory.");
        }
        for name in ["instance.lock", "state.sqlite"] {
            let path = directory.join(name);
            if let Ok(metadata) = fs::symlink_metadata(&path)
                && !metadata.is_file()
            {
                bail!("The app state contains an unexpected file.");
            }
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(directory.join("instance.lock"))?;
        lock.try_lock_exclusive()
            .context("Another copy of the app is already using this setup.")?;
        let path = directory.join("state.sqlite");
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let mut connection = Connection::open(path)?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 2 {
            bail!("This setup was saved by a newer version of the app.");
        }
        if version == 0 {
            let transaction = connection.transaction()?;
            transaction.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value BLOB NOT NULL); PRAGMA user_version = 1;")?;
            transaction.commit()?;
        }
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        if version < 2 {
            let transaction = connection.transaction()?;
            transaction.execute_batch(crate::journal::SCHEMA)?;
            transaction.commit()?;
        }
        // The instance lock is acquired before recovery. A surviving engine
        // inherits this lock, so opening cannot race with its unfinished writes.
        let transaction = connection.transaction()?;
        transaction.execute_batch(
            "UPDATE sync_pairs SET state = 'attention' WHERE state = 'running';
             UPDATE sync_runs SET outcome = 'unknown' WHERE outcome = 'running';",
        )?;
        transaction.commit()?;
        Ok(Self {
            connection,
            directory: directory.canonicalize()?,
            _lock: lock,
        })
    }

    pub(crate) fn child_lease(&self) -> Result<File> {
        Ok(self._lock.try_clone()?)
    }

    pub fn folder(&self) -> Result<Option<PathBuf>> {
        use rusqlite::OptionalExtension;
        let bytes: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT value FROM settings WHERE key = 'local_folder'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(bytes.map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes))))
    }

    pub fn save_folder(&self, folder: &Path) -> Result<PathBuf> {
        self.ensure_setup_editable()?;
        let folder = validate_folder(folder)?;
        self.connection.execute(
            "INSERT INTO settings(key, value) VALUES ('local_folder', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [folder.as_os_str().as_bytes()],
        )?;
        Ok(folder)
    }
}

pub fn validate_folder(path: &Path) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .context("This folder is unavailable. Choose it again after reconnecting its drive.")?;
    if !path.is_dir() {
        bail!("Choose a folder for your downloaded files.");
    }
    if fs::read_dir(&path)?.next().transpose()?.is_some() {
        bail!("Choose an empty folder so setup can start with a fresh local copy.");
    }
    // A temporary file tests actual write permission and is removed on drop.
    let probe =
        tempfile::NamedTempFile::new_in(&path).context("The app cannot write to this folder.")?;
    probe.close()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_version_one_without_losing_the_selected_folder() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("state.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY, value BLOB NOT NULL); PRAGMA user_version=1;").unwrap();
        let path = b"/tmp/folder-\xff";
        db.execute(
            "INSERT INTO settings VALUES ('local_folder', ?1)",
            [path.as_slice()],
        )
        .unwrap();
        drop(db);
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(
            store.folder().unwrap().unwrap().as_os_str().as_bytes(),
            path
        );
        assert!(store.recent_runs().unwrap().is_empty());
        let version: i64 = store
            .connection
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 2);
    }

    #[test]
    fn selection_survives_restart_and_lock_excludes_another_writer() {
        let directory = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        assert!(Store::open(directory.path()).is_err());
        store.save_folder(folder.path()).unwrap();
        drop(store);
        let reopened = Store::open(directory.path()).unwrap();
        assert_eq!(
            reopened.folder().unwrap(),
            Some(folder.path().canonicalize().unwrap())
        );
    }

    #[test]
    fn rejects_existing_files_without_touching_them() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("work.txt"), b"keep me").unwrap();
        assert!(validate_folder(folder.path()).is_err());
        assert_eq!(
            fs::read(folder.path().join("work.txt")).unwrap(),
            b"keep me"
        );
    }

    #[test]
    fn refuses_a_newer_database() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        store
            .connection
            .pragma_update(None, "user_version", 3)
            .unwrap();
        drop(store);
        assert!(Store::open(directory.path()).is_err());
    }
}
