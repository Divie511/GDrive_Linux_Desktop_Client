use super::picker;
use crate::state::Store;
use anyhow::{Context, Result, ensure};
use oauth2::url::Url;
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink},
    },
    path::{Path, PathBuf},
};

pub(super) fn save(
    store: &Store,
    local: &Path,
    identity: (u64, u64),
    id: &str,
    name: &str,
    url: &Url,
) -> Result<PathBuf> {
    ensure!(picker::valid_id(id), "The document ID is invalid.");
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(local)
        .context("Open the original local folder before saving a shortcut.")?;
    let metadata = directory.metadata()?;
    ensure!(
        (metadata.dev(), metadata.ino()) == identity && local.canonicalize()? == local,
        "Reconnect the original local folder before saving a shortcut."
    );

    // Keep the page in private app storage. Default bisync skips the symlink
    // in the local folder, including for pairs that already have saved history.
    let pages = store.directory.join("web-shortcuts");
    private_directory(&pages)?;
    let (prefix, suffix) = id.split_at(id.len().saturating_sub(128));
    let pages = pages.join(format!("id-{prefix}"));
    private_directory(&pages)?;
    let target = pages.join(format!("{suffix}.html"));
    let mut page = tempfile::NamedTempFile::new_in(&pages)?;
    let escaped = url
        .as_str()
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    write!(
        page,
        "<!doctype html>\n<html lang=\"en\"><meta charset=\"utf-8\">\n<title>Open Google document</title>\n\
         <meta http-equiv=\"refresh\" content=\"0; url={escaped}\">\n\
         <p><a href=\"{escaped}\">Open Google document</a></p>\n</html>\n"
    )?;
    page.as_file().sync_all()?;
    page.persist(&target)
        .context("Could not save the browser shortcut.")?;

    // Resolve the destination through the checked directory handle, even if
    // the folder is moved between the identity check and link creation.
    let open_folder = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    let stem = file_stem(name);
    for index in 1..=100 {
        let file_name = if index == 1 {
            format!("{stem} (Google Drive link).html")
        } else {
            format!("{stem} (Google Drive link {index}).html")
        };
        let link = open_folder.join(&file_name);
        match symlink(&target, &link) {
            Ok(()) => return Ok(local.join(file_name)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if fs::read_link(&link).is_ok_and(|path| path == target) {
                    return Ok(local.join(file_name));
                }
            }
            Err(error) => {
                return Err(error).context("Could not save a shortcut in the local folder.");
            }
        }
    }
    anyhow::bail!("Too many shortcuts share this name. Rename an existing shortcut and try again.")
}

fn private_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("Could not create shortcut storage."),
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && metadata.mode() & 0o077 == 0,
        "The app’s shortcut storage is unavailable."
    );
    Ok(())
}

fn file_stem(name: &str) -> String {
    let mut stem = String::new();
    for character in name.chars() {
        if stem.len() + character.len_utf8() > 160 {
            break;
        }
        stem.push(match character {
            '/' | '\\' => '_',
            character if character.is_control() => ' ',
            character => character,
        });
    }
    let stem = stem.trim().trim_start_matches('.').trim_start();
    if stem.is_empty() {
        "Google document".into()
    } else {
        stem.into()
    }
}
