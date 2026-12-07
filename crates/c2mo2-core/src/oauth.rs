//! Nexus Mods sign-in: OAuth 2.0 with PKCE, as a public desktop client.
//!
//! 1. generate a random `code_verifier` and its SHA-256 `code_challenge`;
//! 2. open `https://users.nexusmods.com/oauth/authorize?...` in the browser;
//! 3. Nexus redirects to a loopback listener on `127.0.0.1` with a one-shot `code`;
//! 4. POST code + verifier to the token endpoint for an access + refresh token.
//!
//! Tokens live in the OS credential store, chunked because Windows Credential Manager
//! caps a secret at 1280 UTF-16 characters. The JWT is decoded *unverified*, for display
//! only; Nexus makes every real decision when it accepts or rejects the token.
//!
//! `C2MO2_NEXUS_CLIENT_ID` and `C2MO2_OAUTH_PORT` (environment or `.env`) override the
//! registered client id and the callback port for testing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use rand::RngCore;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::nexus::{NexusError, NexusResult, APPLICATION_NAME};
use crate::VERSION;

pub const AUTHORIZE_URL: &str = "https://users.nexusmods.com/oauth/authorize";
pub const TOKEN_URL: &str = "https://users.nexusmods.com/oauth/token";
pub const REVOKE_URL: &str = "https://users.nexusmods.com/oauth/revoke";
pub const AUTHORIZED_APPS_URL: &str = "https://users.nexusmods.com/oauth/authorized_applications";
pub const REDIRECT_PATH: &str = "/callback";
/// Refresh this many seconds before expiry so a long download run never trips over it.
pub const REFRESH_MARGIN: f64 = 300.0;
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);
pub const KEYRING_SERVICE: &str = APPLICATION_NAME;
pub const KEYRING_USERNAME: &str = "nexus-oauth";
const CHUNK_CHARS: usize = 1000;
const PERSONAL_KEY_USERNAME: &str = "nexus-personal-api-key";

/// Read settings from the working directory without changing the process environment.
fn setting(name: &str) -> Option<String> {
    static DOTENV: Lazy<std::collections::HashMap<String, String>> = Lazy::new(|| {
        let Ok(text) = std::fs::read_to_string(".env") else {
            return Default::default();
        };
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.strip_prefix("export ").unwrap_or(line).split_once('='))
            .map(|(key, value)| (key.trim().to_owned(), value.trim().trim_matches(['"', '\'']).to_owned()))
            .collect()
    });
    std::env::var(name).ok().or_else(|| DOTENV.get(name).cloned())
}

pub fn client_id() -> Option<&'static str> {
    static CLIENT_ID: Lazy<Option<String>> = Lazy::new(|| {
        setting("C2MO2_NEXUS_CLIENT_ID")
            .filter(|id| !id.trim().is_empty())
            .or_else(|| option_env!("C2MO2_NEXUS_CLIENT_ID").map(str::to_owned))
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty() && id != "collections2mo2")
    });
    CLIENT_ID.as_deref()
}

pub const REGISTRATION_HINT: &str = "Browser sign-in requires a Nexus Mods OAuth client registered for collections2mo2-rs (C2MO2_NEXUS_CLIENT_ID). For personal use or testing, use the GUI's personal API key sign-in or set NEXUS_API_KEY. See docs/development.md.";

fn require_client_id() -> NexusResult<&'static str> {
    client_id().ok_or_else(|| oauth_err(REGISTRATION_HINT))
}

pub fn personal_api_key_configured() -> bool {
    personal_api_key().is_some()
}

pub(crate) fn personal_api_key() -> Option<NexusResult<HeaderValue>> {
    let key = setting("NEXUS_API_KEY")?;
    (!key.trim().is_empty()).then(|| parse_personal_api_key(&key))
}

pub(crate) fn parse_personal_api_key(key: &str) -> NexusResult<HeaderValue> {
    let key = key.trim();
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(oauth_err("Enter a valid personal API key from Nexus Mods."));
    }
    let mut header = HeaderValue::from_str(key).map_err(|_| oauth_err("The personal API key contains invalid characters."))?;
    header.set_sensitive(true);
    Ok(header)
}

fn personal_key_entry() -> Result<keyring::Entry, keyring::Error> {
    keyring::Entry::new(KEYRING_SERVICE, PERSONAL_KEY_USERNAME)
}

/// A key entered in the GUI, with an in-memory copy for this session.
struct PersonalKey {
    header: Option<HeaderValue>,
    stored: bool,
}

static CACHED_PERSONAL: Mutex<Option<PersonalKey>> = Mutex::new(None);

fn load_personal_key() -> PersonalKey {
    let saved = personal_key_entry().and_then(|entry| entry.get_password()).ok();
    PersonalKey {
        stored: saved.is_some(),
        header: saved.and_then(|key| parse_personal_api_key(&key).ok()),
    }
}

fn saved_personal_key() -> Option<HeaderValue> {
    CACHED_PERSONAL.lock().get_or_insert_with(load_personal_key).header.clone()
}

/// Remember an already-validated key. It remains usable for this session if the OS
/// credential store is unavailable.
pub(crate) fn remember_personal_key(key: HeaderValue) -> bool {
    let mut cached = CACHED_PERSONAL.lock();
    let stored = key
        .to_str()
        .is_ok_and(|text| personal_key_entry().and_then(|entry| entry.set_password(text)).is_ok());
    let has_stored_key = stored || cached.as_ref().is_some_and(|state| state.stored);
    *cached = Some(PersonalKey {
        header: Some(key),
        stored: has_stored_key,
    });
    stored
}

pub(crate) fn forget_personal_key() -> Result<(), keyring::Error> {
    // Populate the cache if called from a CLI logout before any credential lookup.
    let mut cached = CACHED_PERSONAL.lock();
    let state = cached.get_or_insert_with(load_personal_key);
    state.header = None;
    if state.stored {
        match personal_key_entry().and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => state.stored = false,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn redirect_port() -> u16 {
    setting("C2MO2_OAUTH_PORT")
        .and_then(|s| s.parse().ok())
        .filter(|port| *port != 0)
        .unwrap_or(43119)
}

pub fn redirect_uri() -> String {
    format!("http://127.0.0.1:{}{REDIRECT_PATH}", redirect_port())
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn oauth_err(msg: impl Into<String>) -> NexusError {
    NexusError::Api(msg.into())
}

// -- tokens --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Absolute epoch seconds at which `access_token` stops being accepted.
    #[serde(default)]
    pub expires_at: f64,
    #[serde(default = "bearer")]
    pub token_type: String,
}

fn bearer() -> String {
    "Bearer".into()
}

impl Tokens {
    /// Build from the token endpoint's JSON (`access_token`, `refresh_token`,
    /// `expires_in`, `token_type`).
    pub fn from_response(body: &Value) -> NexusResult<Self> {
        let get = |k: &str| body.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let (Some(access), Some(refresh)) = (get("access_token"), get("refresh_token").or(Some(String::new()))) else {
            return Err(oauth_err(format!(
                "unexpected token response: {}",
                crate::nexus::truncate(&body.to_string(), 200)
            )));
        };
        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0.0);
        let expires_at = if expires_in <= 0.0 {
            jwt_claims(&access).get("exp").and_then(|v| v.as_f64()).unwrap_or(0.0)
        } else {
            now() + expires_in
        };
        Ok(Self {
            access_token: access,
            refresh_token: refresh,
            expires_at,
            token_type: get("token_type").unwrap_or_else(bearer),
        })
    }

    pub fn expires_within(&self, seconds: f64) -> bool {
        now() + seconds >= self.expires_at
    }

    pub fn claims(&self) -> serde_json::Map<String, Value> {
        jwt_claims(&self.access_token)
    }

    pub fn username(&self) -> Option<String> {
        self.claims()
            .get("user")?
            .get("username")?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// `Some(true/false)` from the token's `membership_roles`, `None` if it has none.
    pub fn is_premium(&self) -> Option<bool> {
        let claims = self.claims();
        let roles = claims.get("user")?.get("membership_roles")?.as_array()?;
        Some(roles.iter().any(|r| {
            let s = r.as_str().map(str::to_lowercase).unwrap_or_default();
            s == "premium" || s == "lifetimepremium"
        }))
    }
}

/// The payload of a JWT, **without** checking its signature; empty when not a JWT.
pub fn jwt_claims(token: &str) -> serde_json::Map<String, Value> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Default::default();
    }
    URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

// -- storage ---------------------------------------------------------------------------

/// [`Tokens`] in the OS credential store, chunked to fit Windows's blob limit. A
/// locked-down store reads as "signed out", never as a crash.
#[derive(Debug, Clone)]
pub struct TokenStore {
    pub service: String,
    pub username: String,
}

impl TokenStore {
    fn for_client(id: &str) -> Self {
        let client = hex::encode(Sha256::digest(id.as_bytes()));
        Self {
            service: KEYRING_SERVICE.into(),
            username: format!("{KEYRING_USERNAME}-{client}"),
        }
    }

    fn get(&self, user: &str) -> Option<String> {
        keyring::Entry::new(&self.service, user).ok()?.get_password().ok()
    }

    fn set(&self, user: &str, value: &str) -> Result<(), keyring::Error> {
        keyring::Entry::new(&self.service, user)?.set_password(value)
    }

    fn delete(&self, user: &str) {
        if let Ok(e) = keyring::Entry::new(&self.service, user) {
            let _ = e.delete_credential();
        }
    }

    pub fn load(&self) -> Option<Tokens> {
        let count: usize = self.get(&self.username)?.parse().ok()?;
        let mut text = String::new();
        for i in 0..count {
            text.push_str(&self.get(&format!("{}.{i}", self.username))?);
        }
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self, tokens: &Tokens) -> NexusResult<()> {
        let text = serde_json::to_string(tokens).expect("tokens serialize");
        let chars: Vec<char> = text.chars().collect();
        let chunks: Vec<String> = chars.chunks(CHUNK_CHARS).map(|c| c.iter().collect()).collect();
        let old: usize = self.get(&self.username).and_then(|s| s.parse().ok()).unwrap_or(0);
        let store = || -> Result<(), keyring::Error> {
            for (i, chunk) in chunks.iter().enumerate() {
                self.set(&format!("{}.{i}", self.username), chunk)?;
            }
            self.set(&self.username, &chunks.len().to_string())
        };
        store().map_err(|e| oauth_err(format!("could not store the sign-in in the credential store: {e}")))?;
        for i in chunks.len()..old {
            self.delete(&format!("{}.{i}", self.username));
        }
        Ok(())
    }

    pub fn clear(&self) {
        let old: usize = self.get(&self.username).and_then(|s| s.parse().ok()).unwrap_or(0);
        for i in 0..old.max(4) {
            self.delete(&format!("{}.{i}", self.username));
        }
        self.delete(&self.username);
    }
}

// -- the PKCE dance ------------------------------------------------------------------

pub fn make_verifier() -> String {
    let mut bytes = [0u8; 64];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn make_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_state() -> String {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn authorize_url(id: &str, challenge: &str, state: &str) -> String {
    let mut url = url::Url::parse(AUTHORIZE_URL).expect("authorize url");
    url.query_pairs_mut()
        .append_pair("client_id", id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri())
        .append_pair("state", state)
        .append_pair("code_challenge_method", "S256")
        .append_pair("code_challenge", challenge);
    url.into()
}

fn page(title: &str, text: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>collections2mo2-rs</title>\
<style>body{{font-family:system-ui,sans-serif;background:#1c1c1e;color:#eee;display:flex;\
align-items:center;justify-content:center;height:100vh;margin:0}}div{{max-width:32rem;text-align:center}}</style>\
</head><body><div><h1>{title}</h1><p>{text}</p></div></body></html>"
    )
}

/// Listen on the loopback redirect port until the browser delivers the code. `ready` is
/// called once the socket is bound (safe to open the browser); `cancel` aborts the wait.
pub fn wait_for_code(state: &str, timeout: Duration, cancel: Option<&AtomicBool>, ready: impl FnOnce()) -> NexusResult<String> {
    let port = redirect_port();
    let server = tiny_http::Server::http(("127.0.0.1", port)).map_err(|e| {
        oauth_err(format!(
            "could not listen on 127.0.0.1:{port} for the sign-in callback ({e}). \
             Another program (or another copy of collections2mo2-rs) is using that port."
        ))
    })?;
    ready();
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(oauth_err("sign-in cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(oauth_err(
                "timed out waiting for the browser sign-in; try again and press Allow on the Nexus Mods page.",
            ));
        }
        let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(250)) else {
            continue;
        };
        let full = format!("http://127.0.0.1{}", req.url());
        let parsed = url::Url::parse(&full).ok();
        let respond = |req: tiny_http::Request, status: u16, title: &str, text: &str| {
            let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
            let nocache = tiny_http::Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap();
            let _ = req.respond(
                tiny_http::Response::from_string(page(title, text))
                    .with_status_code(status)
                    .with_header(header)
                    .with_header(nocache),
            );
        };
        let Some(parsed) = parsed.filter(|u| u.path() == REDIRECT_PATH) else {
            respond(req, 404, "Not found", "This is the collections2mo2-rs sign-in listener.");
            continue;
        };
        let q: std::collections::HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        if q.get("state").map(String::as_str) != Some(state) {
            respond(
                req,
                400,
                "Sign-in mismatch",
                "This response does not belong to the current sign-in attempt. Go back to collections2mo2-rs and try again.",
            );
            continue;
        }
        if let Some(err) = q.get("error") {
            let msg = q.get("error_description").unwrap_or(err).clone();
            respond(
                req,
                200,
                "Sign-in cancelled",
                "collections2mo2-rs was not given access. You can close this tab.",
            );
            return Err(oauth_err(format!("Nexus Mods did not authorise the app: {msg}")));
        }
        match q.get("code").filter(|c| !c.is_empty()) {
            Some(code) => {
                respond(
                    req,
                    200,
                    "Authorization received",
                    "You can close this tab and return to collections2mo2-rs to finish signing in.",
                );
                return Ok(code.clone());
            }
            None => {
                respond(req, 400, "Sign-in failed", "No authorization code was received.");
                return Err(oauth_err("Nexus Mods did not authorise the app: Nexus Mods sent no authorization code"));
            }
        }
    }
}

fn token_http() -> reqwest::blocking::Client {
    crate::nexus::http_client(Duration::from_secs(30))
}

fn post_token(form: &[(&str, String)]) -> NexusResult<Tokens> {
    let resp = token_http()
        .post(TOKEN_URL)
        .header("Accept", "application/json")
        .header("Application-Name", APPLICATION_NAME)
        .header("Application-Version", VERSION)
        .form(form)
        .send()
        .map_err(|e| oauth_err(format!("could not reach Nexus Mods sign-in: {e}")))?;
    let status = resp.status().as_u16();
    let body: Option<Value> = resp.json().ok();
    if status >= 400 {
        let detail = body
            .as_ref()
            .and_then(|b| b.get("error_description").or_else(|| b.get("error")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let is_refresh = form.iter().any(|(k, v)| *k == "grant_type" && v == "refresh_token");
        if (400..500).contains(&status) && is_refresh {
            let extra = if detail.is_empty() { String::new() } else { format!(" ({detail})") };
            return Err(NexusError::AuthRequired(format!(
                "Nexus Mods no longer accepts this sign-in{extra}; sign in again."
            )));
        }
        let extra = if detail.is_empty() { String::new() } else { format!(": {detail}") };
        return Err(oauth_err(format!("Nexus Mods token request failed (HTTP {status}){extra}")));
    }
    let body = body.ok_or_else(|| oauth_err("Nexus Mods token response was not JSON"))?;
    Tokens::from_response(&body)
}

pub fn exchange_code(code: &str, verifier: &str) -> NexusResult<Tokens> {
    post_token(&[
        ("grant_type", "authorization_code".into()),
        ("redirect_uri", redirect_uri()),
        ("client_id", require_client_id()?.into()),
        ("code", code.into()),
        ("code_verifier", verifier.into()),
    ])
}

/// A fresh token pair from `tokens.refresh_token`; `AuthRequired` on a 4xx (signed out).
pub fn refresh(tokens: &Tokens) -> NexusResult<Tokens> {
    let mut fresh = post_token(&[
        ("grant_type", "refresh_token".into()),
        ("client_id", require_client_id()?.into()),
        ("refresh_token", tokens.refresh_token.clone()),
    ])?;
    if fresh.refresh_token.is_empty() {
        fresh.refresh_token = tokens.refresh_token.clone();
    }
    Ok(fresh)
}

/// Run the whole browser sign-in and persist the result. `open_url` receives the
/// authorize URL once the listener is up (default: the system browser).
pub fn login(open_url: Option<&dyn Fn(&str)>, cancel: Option<&AtomicBool>) -> NexusResult<Tokens> {
    let id = require_client_id()?;
    let verifier = make_verifier();
    let state = random_state();
    let url = authorize_url(id, &make_challenge(&verifier), &state);
    let code = wait_for_code(&state, LOGIN_TIMEOUT, cancel, || match open_url {
        Some(f) => f(&url),
        None => {
            if open::that_detached(&url).is_err() {
                eprintln!("Open this URL to sign in:\n{url}");
            }
        }
    })?;
    let tokens = exchange_code(&code, &verifier)?;
    let store = TokenStore::for_client(id);
    store.save(&tokens)?;
    set_cached(Some(Arc::new(BearerAuth::new(tokens.clone(), Some(store)))));
    Ok(tokens)
}

// -- bearer auth ---------------------------------------------------------------------

/// The access token for Nexus API requests, refreshed under a lock shared by every
/// worker thread so parallel downloads never race a refresh (with refresh-token rotation
/// the loser would be signed out).
pub struct BearerAuth {
    tokens: Mutex<Tokens>,
    store: Option<TokenStore>,
}

impl BearerAuth {
    pub fn new(tokens: Tokens, store: Option<TokenStore>) -> Self {
        Self {
            tokens: Mutex::new(tokens),
            store,
        }
    }

    pub fn tokens(&self) -> Tokens {
        self.tokens.lock().clone()
    }

    pub fn access_token(&self) -> NexusResult<String> {
        let mut tokens = self.tokens.lock();
        if tokens.expires_within(REFRESH_MARGIN) {
            *tokens = refresh(&tokens)?;
            if let Some(store) = &self.store {
                store.save(&tokens)?;
            }
        }
        Ok(tokens.access_token.clone())
    }
}

/// A [`BearerAuth`] over the stored sign-in, or `None` when nobody is signed in.
fn saved_auth() -> Option<Arc<BearerAuth>> {
    let id = client_id()?;
    let store = TokenStore::for_client(id);
    let tokens = store.load()?;
    Some(Arc::new(BearerAuth::new(tokens, Some(store))))
}

static CACHED: Lazy<Mutex<Option<Option<Arc<BearerAuth>>>>> = Lazy::new(|| Mutex::new(None));

#[derive(Clone)]
pub enum NexusAuth {
    Bearer(Arc<BearerAuth>),
    PersonalApiKey(HeaderValue),
}

/// Explicit key overrides, then the sign-in for this build’s mode.
pub fn default_auth() -> Option<NexusAuth> {
    if let Some(key) = personal_api_key() {
        return key.ok().map(NexusAuth::PersonalApiKey);
    }
    if client_id().is_none() {
        return saved_personal_key().map(NexusAuth::PersonalApiKey);
    }

    let mut cached = CACHED.lock();
    if cached.is_none() {
        *cached = Some(saved_auth());
    }
    cached.clone().flatten().map(NexusAuth::Bearer)
}

fn set_cached(auth: Option<Arc<BearerAuth>>) {
    *CACHED.lock() = Some(auth);
}

/// Ask Nexus to invalidate the pair (RFC 7009). Best effort.
pub fn revoke(tokens: &Tokens) -> bool {
    let Some(id) = client_id() else { return false };
    let (token, hint) = if tokens.refresh_token.is_empty() {
        (tokens.access_token.clone(), "access_token")
    } else {
        (tokens.refresh_token.clone(), "refresh_token")
    };
    token_http()
        .post(REVOKE_URL)
        .timeout(Duration::from_secs(15))
        .form(&[("token", token), ("token_type_hint", hint.into()), ("client_id", id.into())])
        .send()
        .map(|r| r.status().as_u16() < 400)
        .unwrap_or(false)
}

/// Forget the sign-in locally and (best effort) revoke it on Nexus.
pub fn sign_out(revoke_remote: bool) {
    let Some(id) = client_id() else { return };
    let store = TokenStore::for_client(id);
    let tokens = store.load();
    store.clear();
    set_cached(None);
    if let (Some(t), true) = (tokens, revoke_remote) {
        revoke(&t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_personal_key_is_trimmed_and_sensitive() {
        let key = parse_personal_api_key("  test-token\r\n").unwrap();
        assert_eq!(key.to_str().unwrap(), "test-token");
        assert!(key.is_sensitive());
        assert!(parse_personal_api_key("  ").is_err());
        assert!(parse_personal_api_key("test-token\r\nInvalid").is_err());
    }

    #[test]
    fn authorization_url_uses_configured_client_and_pkce() {
        let url = url::Url::parse(&authorize_url("registered-client", "challenge", "state")).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(url.host_str(), Some("users.nexusmods.com"));
        assert_eq!(query["client_id"], "registered-client");
        assert_eq!(query["redirect_uri"], redirect_uri());
        assert_eq!(query["state"], "state");
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["code_challenge"], "challenge");
    }

    #[test]
    fn pkce_lengths() {
        let v = make_verifier();
        assert_eq!(v.len(), 86);
        assert_eq!(
            make_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn claims_and_premium() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"user":{"username":"bob","membership_roles":["member","premium"]},"exp":5}"#);
        let t = Tokens::from_response(&serde_json::json!({
            "access_token": format!("a.{payload}.c"), "refresh_token": "r"
        }))
        .unwrap();
        assert_eq!(t.username().as_deref(), Some("bob"));
        assert_eq!(t.is_premium(), Some(true));
        assert_eq!(t.expires_at, 5.0);
    }
}
