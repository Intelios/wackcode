//! ChatGPT plan connections. The signed-in account is bound to an issued client and
//! a connection ID. Never hand tokens to the API-key editor, CLI or generic key paths.
//! Network calls are user initiated or on demand for a request, never at startup.

mod login;
mod models;
mod store;
use crate::secrets::SecretStore;
pub use login::{Login, Verified};
pub use models::{Catalogue, Config};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
pub use wack_llm::CHATGPT_LIMIT;
use wack_llm::{CHATGPT_API, ChatGptSession, ErrorKind, LlmError};
pub const USAGE: &str = "https://chatgpt.com/settings/usage";
const ISSUER: &str = "https://auth.openai.com";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const REVOKE: &str = "https://auth.openai.com/api/accounts/oauth/revoke";
const UNREACHABLE: &str = "Could not reach OpenAI. Check your connection and try again.";
const SIGN_IN: &str = "Sign in to ChatGPT again in Settings › Providers.";
const DISABLED: &str = "Enable ChatGPT plan usage in Settings › Providers.";
const DIRECT: &str = "chatgpt.tokens.use.direct";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    SignedOut,
    Permission,
    Confirm,
    Connected,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::SignedOut => "Signed out",
            Self::Permission => "Permission needed",
            Self::Confirm => "Ready to enable",
            Self::Connected => "Connected",
        }
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[derive(Default, Serialize, Deserialize)]
struct Account {
    client_id: String,
    subject: String,
    email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<Session>,
}

#[derive(Serialize, Deserialize)]
struct Session {
    generation: String,
    access: String,
    refresh: String,
    identity: String,
    scopes: String,
    expires: u64,
    earliest_refresh: u64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Tokens {
    token_type: String,
    scope: Option<String>,
    expires_in: u64,
    earliest_refresh_at: Value,
    access_token: String,
    refresh_token: String,
    id_token: String,
}

impl Account {
    fn read(store: &SecretStore, id: &str) -> Result<Self, String> {
        let record = store.account(id).ok_or(SIGN_IN)?;
        serde_json::from_str(record).map_err(|_| SIGN_IN.into())
    }

    fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|_| "Could not save your ChatGPT connection.".into())
    }

    fn status(&self) -> Status {
        match &self.session {
            None => Status::SignedOut,
            Some(s) if s.scopes.split_ascii_whitespace().any(|scope| scope == DIRECT) => Status::Connected,
            Some(_) => Status::Permission,
        }
    }

    fn apply(&mut self, tokens: Tokens, renewal: bool) -> Result<(), String> {
        let previous = self.session.as_ref();
        let scopes = tokens.scope.or_else(|| previous.map(|s| s.scopes.clone())).unwrap_or_default();
        if scopes.split_ascii_whitespace().any(|s| s == DIRECT)
            && (!tokens.token_type.eq_ignore_ascii_case("bearer")
                || tokens.access_token.is_empty()
                || tokens.expires_in == 0
                || (renewal && tokens.refresh_token.is_empty()))
        {
            return Err("OpenAI returned an incomplete ChatGPT session. Sign in again.".into());
        }
        self.session = Some(Session {
            generation: previous
                .map(|s| s.generation.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            access: tokens.access_token,
            refresh: tokens.refresh_token,
            identity: previous.map(|s| s.identity.clone()).unwrap_or(tokens.id_token),
            scopes,
            expires: now().saturating_add(tokens.expires_in),
            earliest_refresh: tokens
                .earliest_refresh_at
                .as_u64()
                .or_else(|| tokens.earliest_refresh_at.as_str()?.parse().ok())
                .unwrap_or_default(),
        });
        Ok(())
    }
}

fn http() -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| LlmError::new(ErrorKind::Network, UNREACHABLE))
}

async fn json_reply(mut reply: reqwest::Response) -> Result<(u16, Value), LlmError> {
    let invalid = || LlmError::new(ErrorKind::Invalid, "OpenAI sent an unexpected reply. Try again.");
    if reply.status().is_redirection() {
        return Err(invalid());
    }
    let mut data = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(|_| LlmError::new(ErrorKind::Network, UNREACHABLE))? {
        if data.len() + chunk.len() > 8 * 1024 * 1024 {
            return Err(invalid());
        }
        data.extend_from_slice(&chunk);
    }
    if !reply.status().is_success() {
        return Ok((reply.status().as_u16(), serde_json::from_slice(&data).unwrap_or_default()));
    }
    Ok((reply.status().as_u16(), serde_json::from_slice(&data).map_err(|_| invalid())?))
}

/// A provider holds a connection reference, never a snapshot of its rotating token.
#[derive(Clone)]
pub struct AccountHandle {
    folder: PathBuf,
    id: String,
    generation: String,
}

impl AccountHandle {
    async fn renew(&self, rejected: Option<&str>, endpoint: &str) -> Result<String, LlmError> {
        let auth = |message: String| LlmError::new(ErrorKind::Auth, message);
        let folder = self.folder.clone();
        let id = self.id.clone();
        // Do not hold the shared credentials lock across the network. Serialize just
        // this registration across app and CLI, then read the newest token on disk.
        let (_lock, mut secrets) = tokio::task::spawn_blocking(move || {
            use std::os::unix::fs::OpenOptionsExt;
            let path = folder.join(format!("chatgpt-{}.lock", uuid::Uuid::parse_str(&id).map_err(|_| SIGN_IN)?));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .mode(0o600)
                .read(true)
                .write(true)
                .open(path)
                .map_err(|_| "Could not open the ChatGPT session lock.")?;
            file.lock().map_err(|_| "Could not lock the ChatGPT session.")?;
            Ok::<_, String>((file, SecretStore::load(&folder)?))
        })
        .await
        .map_err(|_| auth(SIGN_IN.into()))?
        .map_err(auth)?;
        let mut account = Account::read(&secrets, &self.id).map_err(auth)?;
        if account.status() == Status::Permission {
            return Err(auth(DISABLED.into()));
        }
        let session = account
            .session
            .as_ref()
            .filter(|s| s.generation == self.generation)
            .ok_or_else(|| auth(SIGN_IN.into()))?;
        let rejected = rejected == Some(session.access.as_str());
        if !rejected
            && (session.expires > now() + 60
                || (session.expires > now() && (session.earliest_refresh > now() || session.refresh.is_empty())))
        {
            return Ok(session.access.clone());
        }
        if session.refresh.is_empty() || session.earliest_refresh > now() {
            return Err(auth(SIGN_IN.into()));
        }
        let original = secrets.account(&self.id).map(str::to_owned);
        let reply = http()?
            .post(endpoint)
            .form(&[
                ("client_id", account.client_id.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", &session.refresh),
                ("resource", CHATGPT_API),
            ])
            .send()
            .await
            .map_err(|_| LlmError::new(ErrorKind::Network, UNREACHABLE))?;
        let (status, value) = json_reply(reply).await?;
        if status != 200 {
            let code = value["error"]
                .as_str()
                .or_else(|| value["error"]["code"].as_str())
                .unwrap_or_default();
            match code {
                "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused" => {
                    account.session = None;
                    secrets
                        .replace_account(&self.id, original.as_deref(), Some(&account.encode().map_err(auth)?))
                        .map_err(auth)?;
                    return Err(auth(SIGN_IN.into()));
                }
                "invalid_client" => {
                    return Err(auth(
                        "ChatGPT did not recognize this registration. Reconnect it in Settings › Providers.".into(),
                    ));
                }
                _ => return Err(wack_llm::plan_error(crate::identity::app(), status, &value["error"])),
            }
        }
        let tokens = serde_json::from_value(value).map_err(|_| auth(SIGN_IN.into()))?;
        account.apply(tokens, true).map_err(auth)?;
        secrets
            .replace_account(&self.id, original.as_deref(), Some(&account.encode().map_err(auth)?))
            .map_err(auth)?;
        if account.status() != Status::Connected {
            return Err(auth(DISABLED.into()));
        }
        Ok(account.session.unwrap().access)
    }
}

#[async_trait::async_trait]
impl ChatGptSession for AccountHandle {
    async fn access(&self, rejected: Option<&str>) -> Result<String, LlmError> {
        // Finishing a rotating exchange must outlive Stop in a single chat.
        let handle = self.clone();
        let rejected = rejected.map(str::to_owned);
        tokio::spawn(async move { handle.renew(rejected.as_deref(), TOKEN).await })
            .await
            .map_err(|_| LlmError::new(ErrorKind::Auth, SIGN_IN))?
    }
}

/// The caller has already invalidated the local session. Revoke only at the pinned
/// OpenAI discovery endpoint, with bounded retries on transient failures.
pub struct Revocation {
    client_id: String,
    refresh: String,
}

impl Revocation {
    pub async fn finish(self) -> Result<(), String> {
        self.revoke(REVOKE).await
    }

    async fn revoke(self, endpoint: &str) -> Result<(), String> {
        if self.refresh.is_empty() {
            return Ok(());
        }
        let failed = "Signed out locally. Remote revocation was not confirmed. Disconnect WackCode in ChatGPT settings.";
        let http = http().map_err(|_| failed)?;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(attempt)).await;
            }
            let reply = http
                .post(endpoint)
                .timeout(Duration::from_secs(8))
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("token", &self.refresh),
                ])
                .send()
                .await;
            if let Ok(response) = reply {
                if response.status().as_u16() == 200 {
                    return Ok(());
                }
                if !response.status().is_server_error() {
                    break;
                }
            }
        }
        Err(failed.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewConnection, Store};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    pub(super) async fn reply(status: u16, body: Value) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut len = 0;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                    break;
                }
                if let Some(s) = header.to_lowercase().strip_prefix("content-length:") {
                    len = s.trim().parse().unwrap();
                }
            }
            let mut data = vec![0; len];
            reader.read_exact(&mut data).await.unwrap();
            let _ = tx.send(String::from_utf8(data).unwrap());
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(response.as_bytes()).await.unwrap();
        });
        (endpoint, rx)
    }

    fn registration(client: &str, scope: &str) -> Verified {
        let mut account = Account {
            client_id: client.into(),
            subject: "test-subject".into(),
            email: "test@example.invalid".into(),
            ..Default::default()
        };
        account
            .apply(
                Tokens {
                    access_token: "first".into(),
                    refresh_token: "rotating-value".into(),
                    id_token: "test-identity".into(),
                    token_type: "Bearer".into(),
                    scope: Some(scope.into()),
                    expires_in: 3600,
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        Verified { prior: None, account }
    }

    fn setup() -> (tempfile::TempDir, Store, String) {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open(root.path()).unwrap();
        let c = store.save_chatgpt(registration("issued", DIRECT)).unwrap();
        assert_eq!(c.chatgpt.as_ref().unwrap().status, Status::Confirm);
        assert!(!c.usable());
        assert!(store.chatgpt_handle(&c.id).is_err());
        assert!(store.provider(&c).is_err());
        store.confirm_chatgpt(&c.id).unwrap();
        (root, store, c.id)
    }

    #[test]
    fn catalogue_pins_membership_order_and_limits_but_retains_overrides() {
        let (root, mut store, id) = setup();
        let models = json!({"models":[
            {"slug":"z","visibility":"list","display_name":"Z","context_window":128000,"input_modalities":["text"],"supported_reasoning_levels":[{"effort":"high"}]},
            {"slug":"hidden","visibility":"hide"},
            {"slug":"a","visibility":"list"},{"slug":"z","visibility":"list"}
        ]});
        let generation = store.chatgpt_handle(&id).unwrap().generation;
        let catalog = crate::catalog::load(&store.catalog_path());
        let list = || models::parse(&models, &catalog, generation.clone()).unwrap();
        store.save_chatgpt_models(&id, list()).unwrap();
        let c = store.connection("ChatGPT").unwrap();
        assert!(c.usable());
        assert!(store.provider_for(c, Some(&c.models[0])).is_ok());
        assert!(store.provider_for(c, Some(&crate::Model::new("hidden", None))).is_err());
        assert_eq!(c.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["z", "a"]);
        assert!(!c.models[0].accepts_images);
        let mut edit = NewConnection {
            name: "Personal".into(),
            format: c.format,
            base_url: c.base_url.clone(),
            models: c.models.clone(),
        };
        edit.models[0].context_window = Some(64000);
        store.update_connection(&id, edit, None).unwrap();
        store.save_chatgpt_models(&id, list()).unwrap();
        let c = store.connection("Personal").unwrap();
        assert_eq!(c.models[0].context_window, Some(64000));
        let mut bad = NewConnection {
            name: c.name.clone(),
            format: c.format,
            base_url: c.base_url.clone(),
            models: c.models.clone(),
        };
        bad.models[0].accepts_images = true;
        assert!(store.update_connection(&id, bad, None).is_err());
        assert!(store.reveal_connection_key(&id).is_err());
        assert!(store.secrets.get(&format!("chatgpt:{id}")).is_none());
        for file in ["state.json", "state.json.bak"] {
            let state = std::fs::read_to_string(root.path().join(file)).unwrap();
            for private in ["rotating-value", "test-identity", "test@example.invalid", "test-subject"] {
                assert!(!state.contains(private));
            }
        }
        let reopened = Store::open(root.path()).unwrap();
        assert!(reopened.connection("Personal").unwrap().usable());
    }

    #[test]
    fn code_chat_crew_and_helpers_share_the_plan_and_stop_after_sign_out() {
        let (root, mut store, id) = setup();
        store.set_home_override(root.path().join("home"));
        let work = tempfile::tempdir().unwrap();
        let project = store.add_project(work.path()).unwrap();
        let generation = store.chatgpt_handle(&id).unwrap().generation;
        let list = models::parse(
            &json!({"models":[{"slug":"fixture","visibility":"list"}]}),
            &crate::catalog::load(&store.catalog_path()),
            generation,
        )
        .unwrap();
        store.save_chatgpt_models(&id, list).unwrap();
        let choice = crate::ModelChoice {
            connection: Some(id.clone()),
            model: Some("fixture".into()),
            effort: None,
        };
        let code = store
            .create_chat(&project.id, "Code", choice.clone(), crate::AgentMode::Build, None)
            .unwrap();
        let area = store.create_area_chat("Chat", choice.clone()).unwrap();
        let helper = crate::title::AutoTitleConfig {
            enabled: true,
            connection: choice.connection.clone(),
            model: choice.model.clone(),
        };
        store.set_auto_title(helper.clone()).unwrap();
        store.set_step_summary(helper).unwrap();
        for chat in [&code, &area] {
            assert_eq!(store.run_setup(chat).unwrap().settings.model, "fixture");
        }
        assert!(store.crew_model(&choice, &code.id, work.path()).is_ok());
        assert!(store.title_setup().unwrap().is_ok());
        assert!(store.summary_setup().unwrap().is_ok());
        store
            .add_connection(
                NewConnection {
                    name: "Other".into(),
                    format: crate::WireFormat::OpenaiResponses,
                    base_url: CHATGPT_API.into(),
                    models: vec![crate::Model::new("fixture", None)],
                },
                "fake-key",
            )
            .unwrap();
        store.set_connection_enabled(&id, false).unwrap();
        assert!(store.run_setup(&area).is_err());
        store.set_connection_enabled(&id, true).unwrap();
        store.disconnect_chatgpt(&id, false).unwrap();
        assert!(store.run_setup(&code).is_err());
        assert!(store.run_setup(&area).is_err());
        assert!(store.crew_model(&choice, &code.id, work.path()).is_err());
        assert!(store.title_setup().unwrap().is_err());
        assert!(store.summary_setup().unwrap().is_err());
    }

    #[test]
    fn missing_permission_is_inactive_and_cannot_be_confirmed() {
        let (_root, mut store, _) = setup();
        let other = store.save_chatgpt(registration("other", "openid profile")).unwrap();
        assert_eq!(other.name, "ChatGPT 2");
        assert_eq!(other.chatgpt.as_ref().unwrap().status, Status::Permission);
        assert!(!other.usable());
        assert!(store.confirm_chatgpt(&other.id).is_err());
        assert!(store.chatgpt_handle(&other.id).is_err());
    }

    #[tokio::test]
    async fn signing_out_keeps_identity_and_disarms_existing_handles_even_after_reconnect() {
        let (_root, mut store, id) = setup();
        let handle = store.chatgpt_handle(&id).unwrap();
        let original = store.secrets.account(&id).unwrap().to_string();
        let revocation = store.disconnect_chatgpt(&id, false).unwrap();
        let (url, sent) = reply(200, json!({})).await;
        revocation.revoke(&url).await.unwrap();
        let fields = sent.await.unwrap();
        assert!(fields.contains("token=rotating-value"));
        assert!(fields.contains("client_id=issued"));
        assert!(fields.contains("token_type_hint=refresh_token"));
        assert!(store.secrets.replace_account(&id, Some(&original), Some(&original)).is_err());
        let account = Account::read(&store.secrets, &id).unwrap();
        assert_eq!(account.status(), Status::SignedOut);
        assert_eq!(account.client_id, "issued");
        assert!(handle.access(None).await.is_err());
        let login = store.chatgpt_login(Some(&id)).unwrap();
        assert!(login.browser_url().contains("client_id=issued"));
        assert!(!login.browser_url().contains("agent_name_hint"));
        let mut wrong = registration("issued", DIRECT);
        wrong.prior = Some(id.clone());
        wrong.account.subject = "different".into();
        assert!(store.save_chatgpt(wrong).is_err());
        let mut valid = registration("issued", DIRECT);
        valid.prior = Some(id.clone());
        store.save_chatgpt(valid).unwrap();
        assert!(handle.access(None).await.is_err());
        assert_eq!(store.chatgpt_handle(&id).unwrap().access(None).await.unwrap(), "first");
        store.disconnect_chatgpt(&id, true).unwrap();
        assert!(store.connection("ChatGPT").is_none());
        assert!(store.secrets.account(&id).is_none());
    }

    #[test]
    fn credential_recovery_cannot_restore_a_rotated_or_revoked_session() {
        let (root, mut store, id) = setup();
        store.secrets.set("regular", "local-fixture").unwrap();
        store.secrets.set("another", "local-fixture-2").unwrap();
        let backup = std::fs::read_to_string(root.path().join("secrets.json.bak")).unwrap();
        assert!(!backup.contains("rotating-value"));
        assert!(!backup.contains("test@example.invalid"));
        std::fs::write(root.path().join("secrets.json"), "{").unwrap();
        let mut recovered = Store::open(root.path()).unwrap();
        assert!(recovered.has_key("regular"));
        assert!(recovered.chatgpt_handle(&id).is_err());
        assert!(!recovered.connection("ChatGPT").unwrap().usable());
        recovered.disconnect_chatgpt(&id, true).unwrap();
        assert!(recovered.connection("ChatGPT").is_none());
    }

    #[tokio::test]
    async fn parallel_refresh_rotates_once_and_survives_unrelated_key_edits() {
        let (root, mut store, id) = setup();
        let handle = store.chatgpt_handle(&id).unwrap();
        let second = Store::open(root.path()).unwrap().chatgpt_handle(&id).unwrap();
        let (url, sent) = reply(
            200,
            json!({"token_type":"Bearer","access_token":"second","refresh_token":"rotated","expires_in":3600}),
        )
        .await;
        let (a, b) = tokio::join!(handle.renew(Some("first"), &url), second.renew(Some("first"), &url));
        assert_eq!(a.unwrap(), "second");
        assert_eq!(b.unwrap(), "second");
        assert!(sent.await.unwrap().contains("refresh_token=rotating-value"));
        store.secrets.set("unrelated", "fixture").unwrap();
        assert_eq!(Account::read(&store.secrets, &id).unwrap().session.unwrap().refresh, "rotated");
        assert!(
            !std::fs::read_to_string(root.path().join("secrets.json.bak"))
                .unwrap()
                .contains("chatgpt:")
        );
        let (url, _) = reply(503, json!({"error":"temporarily_unavailable"})).await;
        assert!(handle.renew(Some("second"), &url).await.is_err());
        assert_eq!(handle.access(None).await.unwrap(), "second");
        let (url, _) = reply(400, json!({"error":"invalid_grant"})).await;
        assert!(handle.renew(Some("second"), &url).await.is_err());
        store.reload_chatgpt().unwrap();
        assert_eq!(
            store.connection("ChatGPT").unwrap().chatgpt.as_ref().unwrap().status,
            Status::SignedOut
        );
        assert_eq!(store.secrets.get("unrelated"), Some("fixture"));
    }
}
