use super::{google_agent, google_metadata, picker, shortcut, storage, sync};
use crate::{
    rclone::{Cancellation, Engine},
    state::Store,
};
use anyhow::{Context, Result, ensure};
use oauth2::url::Url;
use serde_json::Value;
use std::{collections::HashSet, path::PathBuf};

const PREVIEW_LIMIT: usize = 8;
const DOC: &str = "application/vnd.google-apps.document";
const SHEET: &str = "application/vnd.google-apps.spreadsheet";
const SLIDES: &str = "application/vnd.google-apps.presentation";

pub struct FolderLink {
    pub path: String,
    pub url: String,
}

#[derive(Clone)]
pub struct DocumentLink {
    pub name: String,
    pub kind: &'static str,
    pub url: String,
    id: String,
    parent: String,
}

pub struct Preview {
    pub documents: Vec<DocumentLink>,
    pub has_more: bool,
}

pub fn saved_folder(store: &Store) -> Result<Option<FolderLink>> {
    Ok(picker::saved_selection(store)?.map(|folder| FolderLink {
        path: folder.path,
        url: format!("https://drive.google.com/drive/folders/{}", folder.id),
    }))
}

pub fn list_documents(store: &Store, cancel: &Cancellation) -> Result<Preview> {
    ensure!(
        !cancel.requested(),
        "Loading online documents was cancelled."
    );
    let folder = picker::saved_selection(store)?.context("Choose a Drive folder first.")?;
    let connection = storage::load(store)?.context("Sign in to Google first.")?;
    // Read through the saved app connection and let rclone refresh it if needed.
    Engine::bundled()?.verify_drive_config(
        &connection.config_path(store),
        &store.child_lease()?,
        cancel,
    )?;
    let token = storage::access_token(store, &connection)?;
    let agent = google_agent();
    let query = format!(
        "'{}' in parents and trashed = false and (mimeType = '{DOC}' or mimeType = '{SHEET}' or mimeType = '{SLIDES}')",
        folder.id
    );
    let mut documents = Vec::new();
    let mut seen = HashSet::new();
    let mut page_token = None::<String>;
    let mut unverifiable = false;
    // Show a short preview on the desktop. The folder link opens the full tree.
    for _ in 0..4 {
        ensure!(
            !cancel.requested(),
            "Loading online documents was cancelled."
        );
        let mut url = Url::parse("https://www.googleapis.com/drive/v3/files")?;
        url.query_pairs_mut()
            .append_pair("q", &query)
            .append_pair(
                "fields",
                "nextPageToken,incompleteSearch,files(id,name,mimeType,webViewLink)",
            )
            .append_pair("orderBy", "name_natural")
            .append_pair("pageSize", "8")
            .append_pair("spaces", "drive");
        if let Some(next) = &page_token {
            url.query_pairs_mut().append_pair("pageToken", next);
        }
        let page = google_metadata(&agent, &token, url.as_str())?;
        let files = match page.get("files") {
            Some(files) => files
                .as_array()
                .map(Vec::as_slice)
                .context("Google returned an incomplete list of online documents.")?,
            None if page.is_object() => &[],
            None => anyhow::bail!("Google returned an incomplete list of online documents."),
        };
        page_token = page["nextPageToken"]
            .as_str()
            .filter(|token| !token.is_empty())
            .map(str::to_owned);
        unverifiable |= page["incompleteSearch"] == true;
        for file in files {
            let Some(document) = document_link(file, &folder.id) else {
                unverifiable = true;
                continue;
            };
            if !seen.insert(document.id.clone()) {
                continue;
            }
            if documents.len() == PREVIEW_LIMIT {
                return Ok(Preview {
                    documents,
                    has_more: true,
                });
            }
            documents.push(document);
        }
        if page_token.is_none() {
            return Ok(Preview {
                documents,
                has_more: unverifiable,
            });
        }
        if documents.len() == PREVIEW_LIMIT {
            break;
        }
    }
    Ok(Preview {
        documents,
        has_more: true,
    })
}

pub fn save_shortcut(store: &Store, document: &DocumentLink) -> Result<PathBuf> {
    let (folder, identity) = sync::shortcut_folder(store, &document.parent)?;
    let url = browser_url(&document.url, &document.id)
        .context("Refresh the document list to get a valid browser link.")?;
    shortcut::save(store, &folder, identity, &document.id, &document.name, &url)
}

fn document_link(file: &Value, parent: &str) -> Option<DocumentLink> {
    let id = file["id"].as_str().filter(|id| picker::valid_id(id))?;
    let name = file["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())?;
    let kind = match file["mimeType"].as_str()? {
        DOC => "Google Docs",
        SHEET => "Google Sheets",
        SLIDES => "Google Slides",
        _ => return None,
    };
    let url = browser_url(file["webViewLink"].as_str()?, id)?;
    Some(DocumentLink {
        name: name.replace('\0', "�"),
        kind,
        url: url.into(),
        id: id.into(),
        parent: parent.into(),
    })
}

fn browser_url(value: &str, id: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    if url.scheme() != "https"
        || !matches!(url.host_str(), Some("docs.google.com" | "drive.google.com"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !(url
            .path_segments()
            .is_some_and(|mut segments| segments.any(|segment| segment == id))
            || url
                .query_pairs()
                .any(|(key, value)| key == "id" && value == id))
    {
        return None;
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn online_links_only_open_the_listed_document_on_google() {
        let file = |mime: &str, url: &str| json!({"id": "abc123", "name": "Project notes", "mimeType": mime, "webViewLink": url});
        let valid = file(
            DOC,
            "https://docs.google.com/document/d/abc123/edit?usp=drivesdk",
        );
        assert_eq!(
            document_link(&valid, "parent").unwrap().name,
            "Project notes"
        );
        for url in [
            "http://docs.google.com/document/d/abc123/edit",
            "https://docs.google.com.example.org/document/d/abc123/edit",
            "https://docs.google.com@elsewhere.invalid/document/d/abc123/edit",
            "https://docs.google.com/document/d/other/edit",
            "https://docs.google.com:8443/document/d/abc123/edit",
        ] {
            assert!(document_link(&file(DOC, url), "parent").is_none());
        }
        assert!(
            document_link(
                &file("application/pdf", "https://drive.google.com/open?id=abc123"),
                "parent"
            )
            .is_none()
        );
    }
}
