mod callback;
pub mod first_sync;
pub mod online;
pub mod picker;
mod shortcut;
mod storage;
pub mod sync;

use crate::{
    rclone::{Cancellation, Engine, TransferProgress},
    state::Store,
};
use anyhow::{Context, Result, bail, ensure};
use oauth2::{
    AuthType, AuthUrl, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, RedirectUrl, Scope,
    TokenResponse, TokenUrl,
    basic::{BasicClient, BasicTokenType},
    ureq,
};
use serde_json::Value;
use std::{path::Path, time::Duration};

pub use storage::{Account, saved_account};

pub enum SyncEvent {
    Started,
    Progress(TransferProgress),
}

const SCOPE: &str = "https://www.googleapis.com/auth/drive";

/// A sign-in runs on the app's storage worker. Only the generated Google URL is
/// sent to the UI thread so it can open the system browser.
pub fn sign_in(
    store: &Store,
    client_file: Option<&Path>,
    cancel: &Cancellation,
    open_browser: impl FnOnce(String) -> Result<()>,
) -> Result<Account> {
    let previous = storage::load(store)?;
    let credentials = match previous.as_ref() {
        Some(connection) => storage::saved_client(store, connection)?,
        None => storage::read_client(
            client_file.context("Choose the development OAuth client file first.")?,
        )?,
    };
    let engine = Engine::bundled()?;
    ensure!(!cancel.requested(), "Sign-in cancelled.");
    let listener = callback::Listener::bind()?;
    let client = BasicClient::new(ClientId::new(credentials.id.clone()))
        .set_client_secret(ClientSecret::new(credentials.secret.clone()))
        .set_auth_type(AuthType::RequestBody)
        .set_auth_uri(AuthUrl::new(
            "https://accounts.google.com/o/oauth2/v2/auth".into(),
        )?)
        .set_token_uri(TokenUrl::new("https://oauth2.googleapis.com/token".into())?)
        .set_redirect_uri(RedirectUrl::new(listener.redirect_uri()?)?);
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state) = client
        .authorize_url(CsrfToken::new_random)
        .add_scope(Scope::new(SCOPE.into()))
        .add_extra_param("access_type", "offline")
        .add_extra_param("prompt", "consent select_account")
        .set_pkce_challenge(challenge)
        .url();
    open_browser(url.into())?;
    let code = listener.wait(&state, cancel)?;
    ensure!(!cancel.requested(), "Sign-in cancelled.");

    let agent = google_agent();
    let token = client
        .exchange_code(code)
        .set_pkce_verifier(verifier)
        .request(&agent)
        .map_err(|_| anyhow::anyhow!("Google sign-in could not finish. Try again."))?;
    ensure!(!cancel.requested(), "Sign-in cancelled.");
    ensure!(
        token.token_type() == &BasicTokenType::Bearer,
        "Google returned an unsupported sign-in token."
    );
    ensure!(
        token
            .scopes()
            .is_none_or(|scopes| scopes.iter().any(|scope| scope.as_ref() == SCOPE)),
        "Google did not grant the Drive permission. Sign in again and approve Drive access."
    );
    let refresh_token = token.refresh_token().context(
        "Google did not grant access for future sessions. Sign in again and approve Drive access.",
    )?;
    let expiry = token
        .expires_in()
        .context("Google returned an incomplete sign-in response.")?;
    let expiry = gtk::glib::DateTime::now_utc()?
        .add_seconds(expiry.as_secs_f64())?
        .format_iso8601()?;
    let account = verify_account(&agent, token.access_token().secret(), cancel)?;
    if let Some(previous) = &previous {
        ensure!(
            previous.account.permission_id == account.permission_id
                && previous.account.root_id == account.root_id,
            "This is a different Google Drive. Sign in again with the account already connected to the app."
        );
    }
    let rclone_token = serde_json::json!({
        "access_token": token.access_token().secret(), "refresh_token": refresh_token.secret(),
        "token_type": "Bearer", "expiry": expiry.as_str(),
    });
    storage::activate(
        store,
        &account,
        &credentials,
        &rclone_token,
        cancel,
        |path| engine.verify_drive_config(path, &store.child_lease()?, cancel),
    )?;
    Ok(account)
}

fn google_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .try_proxy_from_env(false)
        .timeout(Duration::from_secs(10))
        .build()
}

fn verify_account(agent: &ureq::Agent, token: &str, cancel: &Cancellation) -> Result<Account> {
    let about = google_metadata(
        agent,
        token,
        "https://www.googleapis.com/drive/v3/about?fields=user(permissionId,emailAddress,displayName,me)",
    )?;
    ensure!(!cancel.requested(), "Sign-in cancelled.");
    let root = google_metadata(
        agent,
        token,
        "https://www.googleapis.com/drive/v3/files/root?fields=id,mimeType",
    )?;
    account_from_metadata(&about, &root)
}

fn google_metadata(agent: &ureq::Agent, token: &str, url: &str) -> Result<Value> {
    let response = agent
        .get(url)
        .set("Authorization", &format!("Bearer {token}"))
        .call();
    let response = match response {
        Err(ureq::Error::Status(401 | 403, _)) => bail!(
            "Google did not allow Drive access. Check that the Drive API is enabled and approve Drive access when signing in."
        ),
        Ok(response) if response.status() == 200 => response,
        _ => bail!("Could not verify access to My Drive. Check your connection and try again."),
    };
    serde_json::from_reader(std::io::Read::take(response.into_reader(), 32 * 1024))
        .map_err(|_| anyhow::anyhow!("Google returned an unexpected account response."))
}

fn account_from_metadata(about: &Value, root: &Value) -> Result<Account> {
    ensure!(
        about["user"]["me"] == true && root["mimeType"] == "application/vnd.google-apps.folder",
        "Could not verify the Google account and its My Drive folder."
    );
    let field = |value: &Value| {
        value
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 512)
            .map(str::to_owned)
    };
    Ok(Account {
        permission_id: field(&about["user"]["permissionId"])
            .context("Google did not return a Drive account ID.")?,
        root_id: field(&root["id"])
            .filter(|id| id != "root")
            .context("Google did not return the My Drive folder ID.")?,
        label: field(&about["user"]["emailAddress"])
            .or_else(|| field(&about["user"]["displayName"]))
            .context("Google did not return an account name.")?,
    })
}
