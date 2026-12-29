use super::storage;
use crate::{
    rclone::{Cancellation, Engine},
    state::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const FOLDER_KEY: &str = "chosen_drive_folder";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub id: String,
    name: String,
    duplicate_name: bool,
}

impl Folder {
    pub fn label(&self) -> String {
        if self.duplicate_name {
            format!("{} ({})", self.name, self.id)
        } else {
            self.name.clone()
        }
    }
}

pub struct Page {
    pub path: String,
    pub can_choose: bool,
    pub folders: Vec<Folder>,
}

pub enum Action {
    Open,
    Enter(String),
    Back,
    Refresh,
    Choose,
}

pub enum Reply {
    Page(Page),
    Saved(String),
}

/// A browsing session on the serial storage worker. Child IDs can only come
/// from the currently listed page. Display names never form rclone arguments.
pub struct Picker {
    engine: Engine,
    connection: storage::Connection,
    trail: Vec<Folder>,
    children: Vec<Folder>,
}

pub fn handle(
    picker: &mut Option<Picker>,
    store: &Store,
    action: Action,
    cancel: &Cancellation,
) -> Result<Reply> {
    ensure!(!cancel.requested(), "Folder browsing cancelled.");
    if matches!(action, Action::Open) {
        *picker = None;
        let connection =
            storage::load(store)?.context("Sign in to Google before choosing a Drive folder.")?;
        let mut session = Picker {
            engine: Engine::bundled()?,
            connection,
            trail: Vec::new(),
            children: Vec::new(),
        };
        let reply = session.navigate(store, Vec::new(), cancel)?;
        *picker = Some(session);
        return Ok(reply);
    }
    let session = picker
        .as_mut()
        .context("Reopen the Drive folder picker to try again.")?;
    let mut trail = session.trail.clone();
    match action {
        Action::Enter(id) => {
            let folder = session
                .children
                .iter()
                .find(|folder| folder.id == id)
                .context("That folder is no longer in the current list. Refresh and try again.")?;
            ensure!(
                folder.id != session.connection.account.root_id
                    && !trail.iter().any(|parent| parent.id == folder.id),
                "A repeated folder reference was returned by Drive."
            );
            trail.push(folder.clone());
        }
        Action::Back => {
            trail.pop();
        }
        Action::Refresh => (),
        Action::Choose => return session.save(store, cancel),
        Action::Open => unreachable!("Open is handled before using an existing session"),
    }
    session.navigate(store, trail, cancel)
}

impl Picker {
    fn list(&self, store: &Store, parent: &str, cancel: &Cancellation) -> Result<Vec<Folder>> {
        ensure!(!cancel.requested(), "Folder browsing cancelled.");
        ensure!(valid_id(parent), "Drive returned an unsupported folder ID.");
        let current = storage::load(store)?.context("Sign in to Google first.")?;
        ensure!(
            current.config_path(store) == self.connection.config_path(store),
            "Your Google connection changed. Reopen the Drive folder picker."
        );
        let text = self.engine.list_drive_directories(
            &current.config_path(store),
            parent,
            &store.child_lease()?,
            cancel,
        )?;
        parse_folders(&text)
    }

    fn navigate(
        &mut self,
        store: &Store,
        trail: Vec<Folder>,
        cancel: &Cancellation,
    ) -> Result<Reply> {
        let parent = trail
            .last()
            .map_or(self.connection.account.root_id.as_str(), |folder| {
                folder.id.as_str()
            });
        let children = self.list(store, parent, cancel)?;
        let page = Page {
            path: display_path(&trail),
            can_choose: !trail.is_empty(),
            folders: children.clone(),
        };
        self.trail = trail;
        self.children = children;
        Ok(Reply::Page(page))
    }

    fn save(&self, store: &Store, cancel: &Cancellation) -> Result<Reply> {
        store.ensure_setup_editable()?;
        ensure!(!self.trail.is_empty(), "Choose a folder inside My Drive.");
        // Recheck the complete ancestry by ID before saving. A moved, trashed,
        // or replaced folder must be chosen again from its current location.
        let mut verified = Vec::new();
        let mut parent = self.connection.account.root_id.as_str();
        for expected in &self.trail {
            let folder = self
                .list(store, parent, cancel)?
                .into_iter()
                .find(|folder| folder.id == expected.id)
                .context("This folder moved or is no longer available. Browse to it again.")?;
            verified.push(folder);
            parent = &expected.id;
        }
        let selected = verified
            .last()
            .context("Choose a folder inside My Drive.")?;
        let path = display_path(&verified);
        let account = &self.connection.account;
        let value = serde_json::to_vec(&json!({
            "version": 1, "account": account.permission_id, "root": account.root_id,
            "id": selected.id, "path": path,
        }))?;
        ensure!(!cancel.requested(), "Folder browsing cancelled.");
        store.connection.execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![FOLDER_KEY, value],
        )?;
        Ok(Reply::Saved(path))
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Selection {
    pub(super) id: String,
    pub(super) path: String,
}

pub(super) fn saved_selection(store: &Store) -> Result<Option<Selection>> {
    let Some(connection) = storage::load(store)? else {
        return Ok(None);
    };
    let saved: Option<Vec<u8>> = store
        .connection
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [FOLDER_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(saved) = saved else {
        return Ok(None);
    };
    let value: Value =
        serde_json::from_slice(&saved).context("The saved Drive folder is unreadable.")?;
    ensure!(
        value["version"] == 1,
        "The saved Drive folder format is unsupported."
    );
    if value["account"] != connection.account.permission_id
        || value["root"] != connection.account.root_id
    {
        return Ok(None);
    }
    let id = value["id"]
        .as_str()
        .filter(|id| valid_id(id) && *id != connection.account.root_id)
        .context("The saved Drive folder ID is missing or invalid.")?;
    Ok(Some(Selection {
        id: id.to_owned(),
        path: value["path"]
            .as_str()
            .context("The saved Drive folder name is missing.")?
            .to_owned(),
    }))
}

pub fn saved_path(store: &Store) -> Result<Option<String>> {
    Ok(saved_selection(store)?.map(|selection| selection.path))
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn display_path(trail: &[Folder]) -> String {
    std::iter::once("My Drive".into())
        .chain(trail.iter().map(Folder::label))
        .collect::<Vec<_>>()
        .join(" / ")
}

fn parse_folders(text: &str) -> Result<Vec<Folder>> {
    let rows: Vec<Value> = serde_json::from_str(text).map_err(|_| {
        anyhow::anyhow!("Drive returned an incomplete folder list. Refresh and try again.")
    })?;
    let mut folders = Vec::new();
    let mut ids = HashSet::new();
    for row in rows {
        ensure!(
            row["IsDir"] == true,
            "Drive returned an unexpected item in the folder list."
        );
        let id = row["ID"]
            .as_str()
            .filter(|id| valid_id(id))
            .context("Drive returned a folder without a usable ID.")?;
        let name = row["Name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .context("Drive returned an unnamed folder.")?;
        ensure!(
            ids.insert(id.to_owned()),
            "Drive returned the same folder more than once. Refresh and try again."
        );
        folders.push(Folder {
            id: id.into(),
            name: name.into(),
            duplicate_name: false,
        });
    }
    // Drive allows duplicate names in the same parent. Keep both choices and
    // show their distinct IDs only where a name alone cannot distinguish them.
    let mut names = HashMap::new();
    for folder in &folders {
        *names.entry(folder.name.clone()).or_insert(0) += 1;
    }
    folders.sort_by_cached_key(|folder| (folder.name.to_lowercase(), folder.id.clone()));
    for folder in &mut folders {
        folder.duplicate_name = names[&folder.name] > 1;
    }
    Ok(folders)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn duplicate_names_remain_distinct_and_missing_ids_are_rejected() {
        let folders = parse_folders(r#"[{"ID":"folder-A","Name":"Projects","IsDir":true},{"ID":"folder-B","Name":"Projects","IsDir":true}]"#).unwrap();
        assert_eq!(folders[0].name, folders[1].name);
        assert_ne!(folders[0].label(), folders[1].label());
        assert!(parse_folders(r#"[{"Name":"Projects","IsDir":true}]"#).is_err());
        assert!(
            parse_folders(r#"[{"ID":"target\tshortcut","Name":"Projects","IsDir":true}]"#).is_err()
        );
    }

    #[test]
    fn choose_rechecks_ancestry_and_preserves_previous_choice_if_folder_moves() {
        let _guard = crate::rclone::TEST_EXEC_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = storage::Account {
            label: "Test".into(),
            permission_id: "tester".into(),
            root_id: "drive-root".into(),
        };
        let client = storage::Credentials {
            id: "test.apps.googleusercontent.com".into(),
            secret: "test-secret".into(),
        };
        let cancel = Cancellation::default();
        storage::activate(&store, &account, &client, &json!({}), &cancel, |_| Ok(())).unwrap();
        let script = dir.path().join("fake-rclone");
        let listings = dir.path().join("listings");
        fs::create_dir(&listings).unwrap();
        fs::write(
            grandparent_listing(&listings),
            r#"[{"ID":"original","Name":"Projects","IsDir":true}]"#,
        )
        .unwrap();
        fs::write(listings.join("original"), "[]").unwrap();
        fs::write(&script, format!(r#"#!/bin/sh
if [ "$1" = version ]; then printf 'rclone v1.76.0\n'; exit 0; fi
[ "$1" = lsjson ] && [ "$3" = --dirs-only ] && [ "$6" = --drive-skip-shortcuts ] && [ "$7" = --drive-root-folder-id ] || exit 2
cat '{}/'"$8"
"#, listings.display())).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let connection = storage::load(&store).unwrap().unwrap();
        let mut picker = Picker {
            engine: Engine::open(&script).unwrap(),
            connection,
            trail: Vec::new(),
            children: Vec::new(),
        };
        // My Drive itself is never an eligible selection.
        assert!(picker.save(&store, &cancel).is_err());
        picker.navigate(&store, Vec::new(), &cancel).unwrap();
        let original = picker.children[0].clone();
        picker.navigate(&store, vec![original], &cancel).unwrap();
        picker.save(&store, &cancel).unwrap();
        assert_eq!(
            saved_path(&store).unwrap().as_deref(),
            Some("My Drive / Projects")
        );
        fs::write(
            grandparent_listing(&listings),
            r#"[{"ID":"different","Name":"Projects","IsDir":true}]"#,
        )
        .unwrap();
        assert!(picker.save(&store, &cancel).is_err());
        let selection: Vec<u8> = store
            .connection
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [FOLDER_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&selection).unwrap()["id"],
            "original"
        );
    }

    fn grandparent_listing(listings: &std::path::Path) -> std::path::PathBuf {
        listings.join("drive-root")
    }
}
