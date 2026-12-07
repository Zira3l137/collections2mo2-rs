//! Thin client for the Nexus Mods v2 GraphQL API, the v1 REST API and CDN downloads.
//!
//! One [`NexusClient`] is shared by every worker thread: `reqwest::blocking::Client` is
//! `Send + Sync` and pools connections, so parallel downloads reuse TLS sessions instead
//! of each thread paying for its own handshake.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::header::HeaderValue;
use serde_json::{json, Value};

use crate::VERSION;

pub const API_BASE: &str = "https://api.nexusmods.com";
pub const API_HOST: &str = "api.nexusmods.com";
pub const GRAPHQL_URL: &str = "https://api.nexusmods.com/v2/graphql";
pub const APPLICATION_NAME: &str = "collections2mo2-rs";

pub fn user_agent() -> String {
    format!("{APPLICATION_NAME}/{VERSION} (+{})", env!("CARGO_PKG_REPOSITORY"))
}

pub const SIGN_IN_HINT: &str = "Enter your Nexus Mods personal API key in the GUI or set NEXUS_API_KEY.";
pub const NOT_SIGNED_IN: &str = SIGN_IN_HINT;

static COLLECTION_URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^https?://(?:www\.)?nexusmods\.com/games/(?P<game>[a-z0-9_-]+)/collections/(?P<slug>[a-z0-9]+)").unwrap());

#[derive(Debug, thiserror::Error)]
pub enum NexusError {
    #[error("{0}")]
    AuthRequired(String),
    #[error("{0}")]
    Api(String),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl NexusError {
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::AuthRequired(_))
    }

    /// Nexus answered that the file or mod is not there (404 or 410): hidden, removed
    /// or moved. Its page may still offer it to a browser; retrying will not.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Api(m) if m.contains(": HTTP 404 ") || m.contains(": HTTP 410 "))
    }
}

pub type NexusResult<T> = Result<T, NexusError>;

/// True for requests to the API host itself -- the only place credentials go. Download
/// URLs point at signed CDN hosts; sending the token there would leak it for nothing.
pub fn is_api_request(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some(API_HOST) && u.port_or_known_default() == Some(443))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CollectionRef {
    pub game: String,
    pub slug: String,
}

impl CollectionRef {
    pub fn parse(url: &str) -> NexusResult<Self> {
        let caps = COLLECTION_URL_RE
            .captures(url.trim())
            .ok_or_else(|| NexusError::Api(format!("not a Nexus collection URL: {url}")))?;
        Ok(Self {
            game: caps["game"].to_lowercase(),
            slug: caps["slug"].to_lowercase(),
        })
    }

    pub fn url(&self) -> String {
        format!("https://www.nexusmods.com/games/{}/collections/{}", self.game, self.slug)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RevisionInfo {
    pub collection_id: i64,
    pub revision_id: i64,
    pub revision_number: i64,
    pub name: String,
    pub game: String,
    pub mod_count: i64,
    pub total_size: i64,
    pub download_link_path: String,
}

fn as_i64(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0)
}

/// Client for the Nexus API, authenticated by an optional Nexus credential.
#[derive(Clone)]
pub struct NexusClient {
    http: reqwest::blocking::Client,
    api_key: Option<HeaderValue>,
}

/// Build the shared HTTP client with the identifying headers Nexus's policy asks for.
pub fn http_client(timeout: Duration) -> reqwest::blocking::Client {
    http_client_builder(timeout).build().expect("HTTP client")
}

fn http_client_builder(timeout: Duration) -> reqwest::blocking::ClientBuilder {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("Application-Name", APPLICATION_NAME.parse().unwrap());
    headers.insert("Application-Version", VERSION.parse().unwrap());
    reqwest::blocking::Client::builder()
        .user_agent(user_agent())
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(30))
        .timeout(timeout)
        .pool_max_idle_per_host(32)
        .tcp_nodelay(true)
}

impl NexusClient {
    pub fn new(api_key: Option<HeaderValue>) -> Self {
        Self {
            // API credentials must never follow a redirect to a CDN or another origin.
            http: http_client_builder(Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("Nexus API client"),
            api_key,
        }
    }

    pub fn authenticated(&self) -> bool {
        self.api_key.is_some()
    }

    /// Plain HTTP client (no credentials), for CDN and third-party downloads. Downloads get
    /// no overall timeout: a 4 GB archive legitimately takes longer than a minute.
    pub fn download_http(&self) -> reqwest::blocking::Client {
        static CDN: Lazy<reqwest::blocking::Client> = Lazy::new(|| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert("Application-Name", APPLICATION_NAME.parse().unwrap());
            headers.insert("Application-Version", VERSION.parse().unwrap());
            reqwest::blocking::Client::builder()
                .user_agent(user_agent())
                .default_headers(headers)
                .connect_timeout(Duration::from_secs(30))
                .timeout(None::<Duration>)
                .tcp_keepalive(Duration::from_secs(30))
                .pool_max_idle_per_host(32)
                .build()
                .expect("HTTP client")
        });
        CDN.clone()
    }

    fn api_request(&self, method: reqwest::Method, url: &str) -> reqwest::blocking::RequestBuilder {
        tracing::debug!(%method, url = %crate::logging::redact_url(url), "Nexus request");
        let mut req = self.http.request(method, url).header("Accept", "application/json");
        if is_api_request(url) {
            if let Some(key) = &self.api_key {
                req = req.header("apikey", key.clone());
            }
        }
        req
    }

    // -- GraphQL ---------------------------------------------------------------

    pub fn graphql(&self, query: &str, variables: Value) -> NexusResult<Value> {
        let resp = self
            .api_request(reqwest::Method::POST, GRAPHQL_URL)
            .json(&json!({"query": query, "variables": &variables}))
            .send()?;
        if resp.status().as_u16() == 401 {
            return Err(NexusError::AuthRequired("Nexus API rejected the request: authentication required".into()));
        }
        if !resp.status().is_success() {
            return Err(refused(resp, "GraphQL query"));
        }
        let body: Value = resp.json()?;
        if let Some(errors) = body.get("errors").filter(|e| !e.is_null() && e.as_array().is_none_or(|a| !a.is_empty())) {
            tracing::warn!(%errors, variables = %variables, "GraphQL errors");
            return Err(NexusError::Api(format!("GraphQL errors: {errors}")));
        }
        Ok(body.get("data").cloned().unwrap_or(Value::Null))
    }

    /// Resolve a collection slug (+ optional revision) to ids and the download path.
    pub fn revision_info(&self, cref: &CollectionRef, revision: Option<i64>) -> NexusResult<RevisionInfo> {
        let query = r#"
        query($slug: String!, $revision: Int) {
          collection(slug: $slug, viewAdultContent: true) {
            id name game { domainName }
            latestPublishedRevision { revisionNumber }
          }
          collectionRevision(slug: $slug, revision: $revision, viewAdultContent: true) {
            id revisionNumber modCount totalSize downloadLink
          }
        }"#;
        let data = self.graphql(query, json!({"slug": cref.slug, "revision": revision}))?;
        let coll = data.get("collection").filter(|v| !v.is_null());
        let rev = data.get("collectionRevision").filter(|v| !v.is_null());
        let Some(coll) = coll else {
            return Err(NexusError::Api(format!("collection '{}' not found", cref.slug)));
        };
        let Some(rev) = rev else {
            let r = revision.map(|r| r.to_string()).unwrap_or_else(|| "None".into());
            return Err(NexusError::Api(format!("revision {r} of '{}' not found", cref.slug)));
        };
        let link = rev.get("downloadLink").and_then(|v| v.as_str()).unwrap_or("");
        if link.is_empty() {
            return Err(NexusError::Api("revision has no downloadLink (unpublished or retracted?)".into()));
        }
        Ok(RevisionInfo {
            collection_id: as_i64(&coll["id"]),
            revision_id: as_i64(&rev["id"]),
            revision_number: as_i64(&rev["revisionNumber"]),
            name: coll["name"].as_str().unwrap_or("").to_string(),
            game: coll
                .pointer("/game/domainName")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&cref.game)
                .to_string(),
            mod_count: as_i64(&rev["modCount"]),
            total_size: as_i64(&rev["totalSize"]),
            download_link_path: link.to_string(),
        })
    }

    /// The newest published revision number, or `None` if the API does not say.
    pub fn latest_revision(&self, cref: &CollectionRef) -> NexusResult<Option<i64>> {
        let query = r#"query($slug: String!) {
          collection(slug: $slug, viewAdultContent: true) { latestPublishedRevision { revisionNumber } }
        }"#;
        let data = self.graphql(query, json!({"slug": cref.slug}))?;
        let coll = data
            .get("collection")
            .filter(|v| !v.is_null())
            .ok_or_else(|| NexusError::Api(format!("collection '{}' not found", cref.slug)))?;
        Ok(coll.pointer("/latestPublishedRevision/revisionNumber").filter(|v| !v.is_null()).map(as_i64))
    }

    /// Every revision of a collection, newest first:
    /// `{revisionNumber, revisionStatus, modCount, totalSize, updatedAt}`.
    pub fn collection_revisions(&self, cref: &CollectionRef) -> NexusResult<Vec<Value>> {
        let query = r#"query($slug: String!) {
          collection(slug: $slug, viewAdultContent: true) {
            revisions { revisionNumber revisionStatus modCount totalSize updatedAt }
          }
        }"#;
        let data = self.graphql(query, json!({"slug": cref.slug}))?;
        let coll = data
            .get("collection")
            .filter(|v| !v.is_null())
            .ok_or_else(|| NexusError::Api(format!("collection '{}' not found", cref.slug)))?;
        Ok(coll.get("revisions").and_then(|r| r.as_array()).cloned().unwrap_or_default())
    }

    /// The curator's changelog for a revision (`{revisionNumber, description, createdAt}`).
    pub fn collection_changelog(&self, cref: &CollectionRef, revision: Option<i64>) -> NexusResult<Option<Value>> {
        let query = r#"query($slug: String!, $revision: Int) {
          collectionRevision(slug: $slug, revision: $revision, viewAdultContent: true) {
            revisionNumber
            collectionChangelog { revisionNumber description createdAt }
          }
        }"#;
        let data = self.graphql(query, json!({"slug": cref.slug, "revision": revision}))?;
        Ok(data.pointer("/collectionRevision/collectionChangelog").filter(|v| v.is_object()).cloned())
    }

    /// Metadata the wizard shows before a run: name, author, size, game versions, image.
    pub fn collection_overview(&self, cref: &CollectionRef, revision: Option<i64>) -> NexusResult<Value> {
        let query = r#"query($slug: String!, $revision: Int) {
          collection(slug: $slug, viewAdultContent: true) {
            id name summary user { name } game { domainName name }
            tileImage { url } latestPublishedRevision { revisionNumber }
          }
          collectionRevision(slug: $slug, revision: $revision, viewAdultContent: true) {
            revisionNumber modCount totalSize gameVersions { reference }
          }
        }"#;
        self.graphql(query, json!({"slug": cref.slug, "revision": revision}))
    }

    // -- Collection archive ---------------------------------------------------

    pub fn collection_download_url(&self, info: &RevisionInfo) -> NexusResult<String> {
        if !self.authenticated() {
            return Err(NexusError::AuthRequired(format!(
                "downloading a collection manifest needs a Nexus sign-in. {SIGN_IN_HINT}"
            )));
        }
        let url = format!("{API_BASE}{}", info.download_link_path);
        let resp = self.api_request(reqwest::Method::GET, &url).send()?;
        if resp.status().as_u16() == 401 {
            return Err(NexusError::AuthRequired("Nexus rejected the sign-in (401)".into()));
        }
        if !resp.status().is_success() {
            return Err(refused(resp, "collection download link"));
        }
        let body: Value = resp.json()?;
        if let Some(uri) = body.pointer("/download_links/0/URI").and_then(|v| v.as_str()) {
            return Ok(uri.to_string());
        }
        Err(NexusError::Api(format!(
            "unexpected download_link response: {}",
            truncate(&body.to_string(), 300)
        )))
    }

    /// Stream `url` to `dest` (through a `.part` file).
    pub fn download(&self, url: &str, dest: &Path) -> NexusResult<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let resp = self.download_http().get(url).send().map_err(|e| NexusError::Http(e.without_url()))?;
        if !resp.status().is_success() {
            return Err(refused(resp, "download"));
        }
        let mut resp = resp;
        let tmp = dest.with_extension("part");
        {
            let mut out = std::io::BufWriter::with_capacity(1 << 20, fs::File::create(&tmp)?);
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = resp.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
            }
            out.flush()?;
        }
        crate::util::replace_file(&tmp, dest)?;
        Ok(())
    }

    // -- Mod files (v1 REST) ---------------------------------------------------

    /// GET a v1 REST endpoint. Retries 429 (honouring Retry-After, else 30 s) and 5xx /
    /// connection errors with exponential backoff (2, 4, 8 s), up to `max_retries`.
    pub fn get_v1_json(&self, path: &str, max_retries: u32) -> NexusResult<Value> {
        if !self.authenticated() {
            return Err(NexusError::AuthRequired(format!("the Nexus v1 API needs a sign-in. {SIGN_IN_HINT}")));
        }
        let url = format!("{API_BASE}{path}");
        let mut attempt = 0u32;
        loop {
            let resp = match self.api_request(reqwest::Method::GET, &url).send() {
                Ok(r) => r,
                Err(e) if e.is_connect() || e.is_timeout() || e.is_request() => {
                    attempt += 1;
                    tracing::warn!(path, attempt, max_retries, error = %e, "Nexus connection error");
                    if attempt > max_retries {
                        return Err(NexusError::Api(format!("connection error fetching {path}: {e}")));
                    }
                    std::thread::sleep(Duration::from_secs(1 << attempt));
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status().as_u16();
            match status {
                401 => return Err(NexusError::AuthRequired("Nexus rejected the sign-in (401)".into())),
                403 => {
                    let detail = refused(resp, "Nexus API");
                    return Err(NexusError::AuthRequired(format!(
                        "Nexus rejected the request (403): a Premium account is required for file downloads ({detail})"
                    )));
                }
                429 => {
                    attempt += 1;
                    tracing::warn!(path, attempt, max_retries, "Nexus rate limit (429)");
                    if attempt > max_retries {
                        return Err(refused(resp, "Nexus rate limit"));
                    }
                    let delay = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        .unwrap_or(30.0);
                    std::thread::sleep(Duration::from_secs_f64(delay.max(0.0)));
                    continue;
                }
                s if s >= 500 => {
                    attempt += 1;
                    tracing::warn!(path, attempt, max_retries, status = s, "Nexus server error");
                    if attempt > max_retries {
                        return Err(refused(resp, "Nexus API"));
                    }
                    std::thread::sleep(Duration::from_secs(1 << attempt));
                    continue;
                }
                s if !(200..300).contains(&s) => return Err(refused(resp, "Nexus API")),
                _ => return Ok(resp.json()?),
            }
        }
    }

    /// A game's v1 record; used for its `categories` list.
    pub fn game_info(&self, domain: &str) -> NexusResult<Value> {
        let body = self.get_v1_json(&format!("/v1/games/{domain}.json"), 3)?;
        if !body.is_object() {
            return Err(NexusError::Api(format!("unexpected game info response: {}", truncate(&body.to_string(), 300))));
        }
        Ok(body)
    }

    /// File details for a specific mod file (`file_name`, `version`, `category_id`, ...).
    pub fn mod_file_info(&self, domain: &str, mod_id: i64, file_id: i64) -> NexusResult<Value> {
        let body = self.get_v1_json(&format!("/v1/games/{domain}/mods/{mod_id}/files/{file_id}.json"), 3)?;
        if !body.is_object() {
            return Err(NexusError::Api(format!("unexpected file info response: {}", truncate(&body.to_string(), 300))));
        }
        Ok(body)
    }

    /// Every file of a mod (`{"files": [...], "file_updates": [...]}`).
    pub fn mod_files(&self, domain: &str, mod_id: i64) -> NexusResult<Value> {
        self.get_v1_json(&format!("/v1/games/{domain}/mods/{mod_id}/files.json"), 3)
    }

    /// Exchange a mod file id for a time-limited CDN URL (Premium only).
    pub fn mod_file_download_url(&self, domain: &str, mod_id: i64, file_id: i64) -> NexusResult<String> {
        let body = self.get_v1_json(&format!("/v1/games/{domain}/mods/{mod_id}/files/{file_id}/download_link.json"), 3)?;
        if let Some(uri) = body.pointer("/0/URI").and_then(|v| v.as_str()) {
            return Ok(uri.to_string());
        }
        Err(NexusError::Api(format!(
            "unexpected download_link response: {}",
            truncate(&body.to_string(), 300)
        )))
    }
}

/// The error for a refused response, saying why: status, URL and what the server
/// answered (Nexus puts a `message` in its JSON). The whole body goes to the log.
fn refused(resp: reqwest::blocking::Response, what: &str) -> NexusError {
    let status = resp.status();
    let url = crate::logging::redact_url(resp.url().as_str());
    let body = resp.text().unwrap_or_default();
    tracing::warn!(%status, url = %url, body = %truncate(body.trim(), 2000), "{what} refused");
    let reason = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| truncate(body.trim().lines().next().unwrap_or(""), 200));
    let reason = if reason.is_empty() { String::new() } else { format!(": {reason}") };
    NexusError::Api(format!("{what}: HTTP {status} from {url}{reason}"))
}

pub(crate) fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_collection_url() {
        let r = CollectionRef::parse("https://www.nexusmods.com/games/SkyrimSpecialEdition/collections/H2UQA3?tab=mods").unwrap();
        assert_eq!(r.game, "skyrimspecialedition");
        assert_eq!(r.slug, "h2uqa3");
        assert!(CollectionRef::parse("https://example.com").is_err());
    }

    #[test]
    fn personal_key_only_goes_to_the_nexus_api_origin() {
        let mut key = reqwest::header::HeaderValue::from_static("test-value");
        key.set_sensitive(true);
        let client = NexusClient::new(Some(key));
        let request = |url| client.api_request(reqwest::Method::GET, url).build().unwrap();
        assert!(request("https://api.nexusmods.com/v1/users/validate.json").headers()["apikey"].is_sensitive());
        for url in [
            "https://cf-files.nexusmods.com/x",
            "http://api.nexusmods.com/x",
            "https://api.nexusmods.com:8080/x",
        ] {
            assert!(!request(url).headers().contains_key("apikey"));
        }
    }

    #[test]
    fn api_host_only() {
        assert!(is_api_request("https://api.nexusmods.com/v1/x"));
        assert!(!is_api_request("https://cf-files.nexusmods.com/x"));
        assert!(!is_api_request("nonsense"));
    }
}
