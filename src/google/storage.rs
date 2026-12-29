use crate::{rclone::Cancellation, state::Store};
use anyhow::{Context, Result, ensure};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const CONNECTION_KEY: &str = "google_connection";
const CONFIG: &str = "rclone.conf";

#[derive(Clone)]
pub struct Account {
    pub label: String,
    pub permission_id: String,
    pub root_id: String,
}

pub(super) struct Connection {
    pub(super) account: Account,
    generation: String,
}

impl Connection {
    pub(super) fn config_path(&self, store: &Store) -> PathBuf {
        credential_directory(store)
            .join(&self.generation)
            .join(CONFIG)
    }
}

// No Debug implementation or serialization of client credentials outside config.
pub(super) struct Credentials {
    pub(super) id: String,
    pub(super) secret: String,
}

fn checked_credentials(id: &str, secret: &str) -> Result<Credentials> {
    // These values go into rclone's INI file. Reject delimiters and line breaks.
    let valid = |value: &str| {
        !value.is_empty()
            && value.len() <= 512
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    ensure!(
        id.ends_with(".apps.googleusercontent.com") && valid(id) && valid(secret),
        "Choose the JSON file downloaded for a Google Desktop app OAuth client."
    );
    Ok(Credentials {
        id: id.to_owned(),
        secret: secret.to_owned(),
    })
}

pub(super) fn read_client(path: &Path) -> Result<Credentials> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .context("Could not open the OAuth client file.")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= 32 * 1024,
        "Choose the downloaded OAuth client JSON file."
    );
    let value: Value = serde_json::from_reader(file.take(32 * 1024))
        .map_err(|_| anyhow::anyhow!("The OAuth client file is not valid JSON."))?;
    let client = &value["installed"];
    checked_credentials(
        client["client_id"].as_str().unwrap_or_default(),
        client["client_secret"].as_str().unwrap_or_default(),
    )
}

fn credential_directory(store: &Store) -> PathBuf {
    store.directory.join("google-auth")
}

fn generation_name(name: &str) -> bool {
    name.strip_prefix("connection-").is_some_and(|suffix| {
        suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

fn check_private(metadata: &fs::Metadata, directory: bool) -> Result<()> {
    // SAFETY: geteuid has no arguments or side effects.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        (if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        }) && metadata.uid() == uid
            && metadata.mode() & 0o077 == 0,
        "Google sign-in storage must be private to your Linux account."
    );
    Ok(())
}

fn open_config(store: &Store, generation: &str) -> Result<File> {
    let root = credential_directory(store);
    let folder = root.join(generation);
    check_private(&fs::symlink_metadata(root)?, true)?;
    check_private(&fs::symlink_metadata(&folder)?, true)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(folder.join(CONFIG))
        .context("The saved Google connection file is missing.")?;
    check_private(&file.metadata()?, false)?;
    Ok(file)
}

pub(super) fn load(store: &Store) -> Result<Option<Connection>> {
    let saved: Option<Vec<u8>> = store
        .connection
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [CONNECTION_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(saved) = saved else {
        return Ok(None);
    };
    let record: Value =
        serde_json::from_slice(&saved).context("The saved Google account record is unreadable.")?;
    let field = |key: &str| {
        record[key]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .context("The saved Google connection record is incomplete.")
    };
    let generation = field("generation")?;
    ensure!(
        record["version"] == 1 && generation_name(&generation),
        "The saved Google connection format is unsupported."
    );
    open_config(store, &generation)?;
    let account = Account {
        label: field("label")?,
        permission_id: field("permission_id")?,
        root_id: field("root_id")?,
    };
    Ok(Some(Connection {
        account,
        generation,
    }))
}

pub fn saved_account(store: &Store) -> Result<Option<Account>> {
    let connection = load(store)?;
    prune_inactive(
        store,
        connection
            .as_ref()
            .map(|connection| connection.generation.as_str()),
    );
    Ok(connection.map(|connection| connection.account))
}

pub(super) fn saved_client(store: &Store, connection: &Connection) -> Result<Credentials> {
    let config = read_config(store, connection)?;
    // The app owns this file and rclone rewrites it in the same single-remote format.
    let value = |name| {
        config
            .lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(key, value)| (key.trim() == name).then_some(value.trim()))
            .unwrap_or_default()
    };
    checked_credentials(value("client_id"), value("client_secret"))
}

fn read_config(store: &Store, connection: &Connection) -> Result<String> {
    let mut config = String::new();
    open_config(store, &connection.generation)?
        .take(32 * 1024)
        .read_to_string(&mut config)?;
    Ok(config)
}

pub(super) fn access_token(store: &Store, connection: &Connection) -> Result<String> {
    let config = read_config(store, connection)?;
    let token = config
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(key, value)| (key.trim() == "token").then_some(value.trim()))
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .context("The saved Google connection needs sign-in again.")?;
    token["access_token"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .context("The saved Google connection needs sign-in again.")
}

pub(super) fn activate(
    store: &Store,
    account: &Account,
    client: &Credentials,
    token: &Value,
    cancel: &Cancellation,
    verify_config: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let root = credential_directory(store);
    match fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => File::open(&store.directory)?.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    check_private(&fs::symlink_metadata(&root)?, true)?;
    let staged = tempfile::Builder::new()
        .prefix("connection-")
        .rand_bytes(16)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&root)?;
    let generation = staged
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| generation_name(name))
        .context("Could not stage the Google connection.")?
        .to_owned();
    let path = staged.path().join(CONFIG);
    let mut config = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)?;
    writeln!(
        config,
        "[google-drive]\ntype = drive\nscope = drive\nclient_id = {}\nclient_secret = {}\ntoken = {token}",
        client.id, client.secret
    )?;
    config.sync_all()?;
    drop(config);
    verify_config(&path)?;
    check_private(&fs::symlink_metadata(&path)?, false)?;
    File::open(staged.path())?.sync_all()?;
    File::open(&root)?.sync_all()?;
    ensure!(!cancel.requested(), "Sign-in cancelled.");
    let record = serde_json::to_vec(&json!({"version": 1, "generation": generation,
        "label": account.label, "permission_id": account.permission_id, "root_id": account.root_id}))?;

    // Keep the staged config before SQLite commits the reference to it. A crash
    // can leave an unreferenced directory, which can be pruned on a later open.
    let _durable = staged.keep();
    store.connection.execute(
        "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![CONNECTION_KEY, record],
    )?;
    prune_inactive(store, Some(&generation));
    Ok(())
}

fn prune_inactive(store: &Store, active: Option<&str>) {
    let root = credential_directory(store);
    let Ok(metadata) = fs::symlink_metadata(&root) else {
        return;
    };
    if check_private(&metadata, true).is_err() {
        return;
    }
    let Ok(folders) = fs::read_dir(root) else {
        return;
    };
    for entry in folders.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| generation_name(name) && Some(name) != active)
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_or_cancelled_reconnect_preserves_the_verified_generation() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let credentials =
            checked_credentials("example.apps.googleusercontent.com", "example-secret").unwrap();
        let token = json!({"access_token": "fixture", "refresh_token": "fixture"});
        let account = Account {
            label: "Tester".into(),
            permission_id: "user-1".into(),
            root_id: "root-1".into(),
        };
        let cancel = Cancellation::default();
        activate(&store, &account, &credentials, &token, &cancel, |path| {
            let text = fs::read_to_string(path)?;
            assert!(text.contains("[google-drive]\ntype = drive\nscope = drive\n"));
            assert_eq!(fs::metadata(path)?.mode() & 0o777, 0o600);
            Ok(())
        })
        .unwrap();
        let old = load(&store).unwrap().unwrap().generation;
        assert!(
            activate(&store, &account, &credentials, &token, &cancel, |_| Err(
                anyhow::anyhow!("verification failed")
            ))
            .is_err()
        );
        assert!(
            activate(&store, &account, &credentials, &token, &cancel, |_| {
                cancel.request();
                Ok(())
            })
            .is_err()
        );
        drop(store);
        let store = Store::open(directory.path()).unwrap();
        let connection = load(&store).unwrap().unwrap();
        assert_eq!(connection.generation, old);
        assert_eq!(connection.account.permission_id, "user-1");
        assert_eq!(
            saved_client(&store, &connection).unwrap().id,
            credentials.id
        );
        assert_eq!(
            fs::read_dir(credential_directory(&store)).unwrap().count(),
            1
        );
    }
}
