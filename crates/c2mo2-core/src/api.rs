//! The facade the GUI calls the engine through.
//!
//! Besides thin wrappers, two kinds of thing live here:
//!
//! - **Sign-in helpers** over [`crate::oauth`]: the browser sign-in Nexus requires of a
//!   public app. The engine picks the sign-in up through `oauth::default_auth()`.
//! - **GUI-only lookups** (Steam game detection, default instance path, disk usage, path
//!   warnings) the CLI does not need because it takes `--game-path` and `--out` as
//!   explicit arguments.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use once_cell::sync::Lazy;
use rayon::prelude::*;
use regex::Regex;
use serde_json::{json, Value};

use crate::create::{self, migrate_legacy_instance, Paths};
use crate::game_version::{self, VersionStatus};
use crate::installer::rmtree;
use crate::ledger::{self, Ledger, SkippedMod};
use crate::nexus::{CollectionRef, NexusClient, NexusError, NexusResult};
use crate::oauth;
use crate::reporter::{NullReporter, Reporter};
use crate::sevenzip;
use crate::tools;

/// Something the GUI should show the user, not a bug in the GUI.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    Message(String),
    #[error("{0}")]
    Cancelled(String),
}

impl ApiError {
    fn msg(s: impl Into<String>) -> Self {
        Self::Message(s.into())
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

// ------------------------------------------------------------- per-user data folder

const LEGACY_DATA_DIR_NAME: &str = "collections2wabbajack";

/// The per-user folder 7-Zip, MO2 and tool downloads are cached in. An install that
/// bootstrapped under the project's old name keeps using that folder.
pub fn default_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(dirs::data_local_dir)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    let current = base.join("collections2mo2");
    if !current.exists() {
        let legacy = base.join(LEGACY_DATA_DIR_NAME);
        if legacy.is_dir() {
            return legacy;
        }
    }
    current
}

/// Pick where the tools cache lives, once at start-up. `C2MO2_DATA_DIR` (or the legacy
/// `C2WJ_DATA_DIR`) wins; a portable `tools/` folder next to the executable is kept;
/// otherwise the per-user data folder, so caches survive wherever the binary is run from.
/// Returns the chosen base, or `None` when the existing tools folder was kept.
pub fn init_data_dir() -> Option<PathBuf> {
    if std::env::var_os("C2MO2_TOOLS_DIR").is_some() {
        return None;
    }
    let override_dir = std::env::var_os("C2MO2_DATA_DIR")
        .or_else(|| std::env::var_os("C2WJ_DATA_DIR"))
        .map(PathBuf::from);
    let base = match override_dir {
        Some(d) => d,
        None if sevenzip::tools_dir().is_dir() => return None,
        None => default_data_dir(),
    };
    sevenzip::set_tools_dir(base.join("tools"));
    Some(base)
}

// ------------------------------------------------------------------------ sign-in

pub fn nexus_authorized_apps_url() -> &'static str {
    oauth::AUTHORIZED_APPS_URL
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInResult {
    pub name: String,
    pub is_premium: bool,
}

/// Whether a sign-in exists to try. It may still turn out to be revoked: [`check_signin`].
pub fn has_saved_signin() -> bool {
    oauth::default_auth().is_some()
}

/// Run the browser sign-in and confirm the account with Nexus. Setting `cancel` abandons
/// the wait with [`ApiError::Cancelled`].
pub fn sign_in(open_url: Option<&dyn Fn(&str)>, cancel: Option<&AtomicBool>) -> ApiResult<SignInResult> {
    if let Some(key) = oauth::personal_api_key() {
        key.map_err(|e| ApiError::msg(e.to_string()))?;
        return check_signin();
    }
    if oauth::client_id().is_none() && has_saved_signin() {
        return check_signin();
    }
    if let Err(e) = oauth::login(open_url, cancel) {
        let text = e.to_string();
        return Err(if text.contains("cancelled") {
            ApiError::Cancelled(text)
        } else {
            ApiError::msg(text)
        });
    }
    check_signin()
}

/// Verify a pasted key before activating it. The boolean indicates whether the
/// operating system saved it for future sessions.
pub fn sign_in_with_personal_key(key: &str) -> ApiResult<(SignInResult, bool)> {
    if oauth::client_id().is_some() || oauth::personal_api_key_configured() {
        return Err(ApiError::msg("Use the configured Nexus Mods sign-in for this build."));
    }
    let key = oauth::parse_personal_api_key(key).map_err(|error| ApiError::msg(error.to_string()))?;
    let account = validate_signin(oauth::NexusAuth::PersonalApiKey(key.clone())).map_err(personal_signin_error)?;
    let stored = oauth::remember_personal_key(key);
    Ok((account, stored))
}

pub fn sign_out() -> ApiResult<()> {
    if oauth::client_id().is_none() {
        oauth::forget_personal_key().map_err(|_| ApiError::msg("Could not remove the saved key from the system credential store."))?;
    } else {
        oauth::sign_out(true);
    }
    Ok(())
}

fn personal_signin_error(error: NexusError) -> ApiError {
    match error {
        NexusError::AuthRequired(_) => ApiError::msg("Nexus Mods rejected the personal API key. Copy the key from your Nexus Mods API Access page."),
        other => signin_request_error(other),
    }
}

fn signin_request_error(error: NexusError) -> ApiError {
    ApiError::msg(format!("Could not verify your Nexus Mods account: {error}"))
}

/// Verify the active credential and discard a revoked saved sign-in.
pub fn check_signin() -> ApiResult<SignInResult> {
    let auth = oauth::default_auth().ok_or_else(|| ApiError::msg("Not signed in to Nexus Mods."))?;
    let personal = matches!(auth, oauth::NexusAuth::PersonalApiKey(_));
    match validate_signin(auth) {
        Err(error) if personal => {
            if error.is_auth() && !oauth::personal_api_key_configured() {
                let _ = oauth::forget_personal_key();
            }
            Err(personal_signin_error(error))
        }
        Err(NexusError::AuthRequired(_)) => {
            oauth::sign_out(false);
            Err(ApiError::msg("Nexus Mods no longer accepts this sign-in. Sign in again."))
        }
        Err(error) => Err(signin_request_error(error)),
        Ok(account) => Ok(account),
    }
}

fn validate_signin(auth: oauth::NexusAuth) -> NexusResult<SignInResult> {
    let bearer = match &auth {
        oauth::NexusAuth::Bearer(auth) => Some(auth.clone()),
        oauth::NexusAuth::PersonalApiKey(_) => None,
    };
    let client = NexusClient::new(Some(auth));
    let body = client.get_v1_json("/v1/users/validate.json", 1)?;
    let tokens = bearer.map(|auth| auth.tokens());
    let mut name = body.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("?").to_string();
    if name == "?" {
        if let Some(u) = tokens.as_ref().and_then(|tokens| tokens.username()) {
            name = u;
        }
    }
    let is_premium = match body.get("is_premium") {
        Some(v) => v.as_bool().unwrap_or(false),
        None => tokens.and_then(|tokens| tokens.is_premium()).unwrap_or(false),
    };
    Ok(SignInResult { name, is_premium })
}

// ---------------------------------------------------- collection metadata (GraphQL)

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionChoice {
    pub revision_number: i64,
    pub status: String,
}

#[derive(Debug, Clone, Default)]
pub struct CollectionSummary {
    pub url: String,
    pub slug: String,
    pub game_domain: String,
    pub name: String,
    pub summary: String,
    pub author: String,
    pub mod_count: i64,
    pub total_size: i64,
    pub revision_number: i64,
    pub latest_revision_number: i64,
    pub revisions: Vec<RevisionChoice>,
    /// Game versions the revision was built against (`1.6.1170.0`).
    pub game_versions: Vec<String>,
}

impl CollectionSummary {
    /// Published revisions, newest first; every revision if none is published.
    pub fn published_revisions(&self) -> Vec<RevisionChoice> {
        let published: Vec<RevisionChoice> = self.revisions.iter().filter(|r| r.status == "published").cloned().collect();
        if published.is_empty() {
            self.revisions.clone()
        } else {
            published
        }
    }
}

const SUMMARY_QUERY: &str = r#"
query($slug: String!, $revision: Int) {
  collection(slug: $slug, viewAdultContent: true) {
    name summary
    game { domainName }
    user { name }
    latestPublishedRevision { revisionNumber }
    revisions { revisionNumber status }
  }
  collectionRevision(slug: $slug, revision: $revision, viewAdultContent: true) {
    revisionNumber modCount totalSize downloadLink
    gameVersions { reference }
  }
}
"#;

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Metadata for a collection URL without downloading anything. A sign-in is used when
/// there is one but is not required.
pub fn fetch_collection_summary(url: &str, revision: Option<i64>) -> ApiResult<CollectionSummary> {
    let cref = CollectionRef::parse(url).map_err(|e| ApiError::msg(e.to_string()))?;
    let client = NexusClient::new(oauth::default_auth());
    let data = client
        .graphql(SUMMARY_QUERY, json!({"slug": cref.slug, "revision": revision}))
        .map_err(|e| ApiError::msg(e.to_string()))?;
    let coll = data
        .get("collection")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ApiError::msg(format!("Collection '{}' was not found.", cref.slug)))?;
    let rev = data.get("collectionRevision").filter(|v| !v.is_null()).ok_or_else(|| {
        ApiError::msg(format!(
            "Revision {} of '{}' was not found.",
            revision.map_or("latest".into(), |r| r.to_string()),
            cref.slug
        ))
    })?;
    let mut revisions: Vec<RevisionChoice> = coll
        .get("revisions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some(RevisionChoice {
                revision_number: as_i64(r.get("revisionNumber"))?,
                status: r.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
            })
        })
        .collect();
    revisions.sort_by_key(|r| std::cmp::Reverse(r.revision_number));
    let rev_number = as_i64(rev.get("revisionNumber")).unwrap_or(0);
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
    let game_versions = rev
        .get("gameVersions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| match e {
            Value::Object(o) => o.get("reference").and_then(Value::as_str).map(str::to_string),
            Value::String(s) => Some(s.clone()),
            _ => None,
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let name = text(coll.get("name"));
    let domain = text(coll.pointer("/game/domainName"));
    Ok(CollectionSummary {
        url: url.to_string(),
        slug: cref.slug.clone(),
        game_domain: if domain.is_empty() { cref.game.clone() } else { domain },
        name: if name.is_empty() { cref.slug.clone() } else { name },
        summary: text(coll.get("summary")),
        author: text(coll.pointer("/user/name")),
        mod_count: as_i64(rev.get("modCount")).unwrap_or(0),
        total_size: as_i64(rev.get("totalSize")).unwrap_or(0),
        revision_number: rev_number,
        latest_revision_number: as_i64(coll.pointer("/latestPublishedRevision/revisionNumber")).unwrap_or(rev_number),
        revisions,
        game_versions,
    })
}

// ------------------------------------------------------ install location / game

static UNSAFE_DIR_CHARS: Lazy<Regex> = Lazy::new(|| Regex::new(r#"[<>:"/\\|?*]"#).unwrap());

fn sanitize_name(name: &str) -> String {
    let cleaned = UNSAFE_DIR_CHARS.replace_all(name, "");
    let cleaned = cleaned.trim().trim_end_matches('.');
    if cleaned.is_empty() {
        "Instance".into()
    } else {
        cleaned.into()
    }
}

/// `D:\<name>` when a D: drive exists, else `C:\Modding\<name>`. Short and outside
/// Program Files, which is what MO2 and the game's path limits want.
pub fn default_instance_dir(collection_name: &str) -> PathBuf {
    let safe = sanitize_name(collection_name);
    if cfg!(windows) {
        if Path::new("D:/").exists() {
            return PathBuf::from("D:/").join(safe);
        }
        return PathBuf::from("C:/Modding").join(safe);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("Modding").join(safe)
}

pub fn path_warnings(path: &Path, game_path: Option<&Path>) -> Vec<String> {
    create::instance_path_warnings(path, game_path)
}

pub fn downloads_path_warnings(downloads: &Path, instance: Option<&Path>, game_path: Option<&Path>) -> Vec<String> {
    create::downloads_path_warnings(downloads, instance, game_path)
}

/// The custom archive store an existing instance records, or `None` for the default.
/// Offline and ledger-only.
pub fn instance_downloads_dir(instance_dir: &Path) -> Option<PathBuf> {
    let d = ledger::downloads_dir(instance_dir);
    (d != instance_dir.join(ledger::DEFAULT_DOWNLOADS_NAME)).then_some(d)
}

/// Compare a collection's target game version with the installed one. `None` when the
/// collection lists none. Never blocking: a mismatch is a warning.
pub fn game_version_check(collection_versions: &[String], game_path: Option<&Path>, game_name: Option<&str>) -> Option<(VersionStatus, String)> {
    game_version::check_game_version(collection_versions, game_path, game_name.or(Some("skyrimspecialedition")))
}

pub fn installed_game_version(game_path: Option<&Path>, game_name: Option<&str>) -> Option<String> {
    game_version::installed_game_version(game_path, game_name.or(Some("skyrimspecialedition")))
}

pub fn short_game_version(version: &str) -> String {
    game_version::short_version(version)
}

#[cfg(windows)]
fn steam_install_path() -> Option<PathBuf> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;
    let keys = [
        (HKEY_CURRENT_USER, r"Software\Valve\Steam"),
        (HKEY_LOCAL_MACHINE, r"Software\Valve\Steam"),
        (HKEY_LOCAL_MACHINE, r"Software\WOW6432Node\Valve\Steam"),
    ];
    keys.iter().find_map(|(hive, sub)| {
        let v: String = RegKey::predef(*hive).open_subkey(sub).ok()?.get_value("InstallPath").ok()?;
        (!v.is_empty()).then(|| PathBuf::from(v))
    })
}

#[cfg(not(windows))]
fn steam_install_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".steam").join("steam")).filter(|p| p.is_dir())
}

/// Library folders listed in Steam's `libraryfolders.vdf`.
pub fn steam_library_paths(steam_root: &Path) -> Vec<PathBuf> {
    static PATH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#""path"\s*"([^"]+)""#).unwrap());
    let vdf = steam_root.join("steamapps").join("libraryfolders.vdf");
    let Ok(bytes) = fs::read(&vdf) else { return vec![] };
    let text = String::from_utf8_lossy(&bytes);
    PATH_RE.captures_iter(&text).map(|c| PathBuf::from(c[1].replace("\\\\", "\\"))).collect()
}

/// Best-effort Steam detection of the Skyrim Special Edition install folder.
pub fn detect_skyrim_se_path() -> Option<PathBuf> {
    let root = steam_install_path()?;
    std::iter::once(root.clone())
        .chain(steam_library_paths(&root))
        .map(|lib| lib.join("steamapps").join("common").join("Skyrim Special Edition"))
        .find(|c| c.is_dir())
}

/// Total size of everything under `path`, walked in parallel. Can still take a while on
/// a large game folder: call it off the UI thread.
pub fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(path) else {
        return fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    };
    let children: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    children
        .par_iter()
        .map(|c| {
            walkdir::WalkDir::new(c)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum::<u64>()
        })
        .sum()
}

fn existing_ancestor(path: &Path) -> PathBuf {
    let mut p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    while !p.exists() {
        if !p.pop() {
            break;
        }
    }
    p
}

/// Free space on the volume that holds `path` (or its nearest existing ancestor).
pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    let p = existing_ancestor(path);
    free_space(&p)
}

#[cfg(windows)]
fn free_space(p: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free: u64 = 0;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the out-pointers are valid
    // or null as the API allows.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

#[cfg(not(windows))]
fn free_space(p: &Path) -> Option<u64> {
    let out = std::process::Command::new("df").arg("-Pk").arg(p).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1)?;
    line.split_whitespace().nth(3)?.parse::<u64>().ok().map(|k| k * 1024)
}

/// `1.23 GB`-style sizes for the wizard.
pub fn format_bytes(n: u64) -> String {
    let mut size = n as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if size < 1024.0 || unit == "TB" {
            return if unit == "B" {
                format!("{size:.0} {unit}")
            } else {
                format!("{size:.2} {unit}")
            };
        }
        size /= 1024.0;
    }
    unreachable!()
}

// ---------------------------------------------------------------------- tools

#[derive(Debug, Clone)]
pub struct ToolChoice {
    pub id: String,
    pub name: String,
    pub group: String,
    pub default: bool,
    pub requires: String,
    pub note: String,
    pub size_hint_mb: Option<f64>,
    pub disabled: bool,
    /// `installed`, `not installed` or `unavailable`.
    pub status: String,
}

/// The tools catalogue grouped in catalogue order, marked against `mo2_dir` when given.
pub fn list_tool_groups(mo2_dir: Option<&Path>) -> Vec<(String, Vec<ToolChoice>)> {
    let dir = mo2_dir.map(|d| std::path::absolute(d).unwrap_or_else(|_| d.to_path_buf()));
    if let Some(d) = dir.as_deref().filter(|d| d.is_dir()) {
        migrate_legacy_instance(&Paths::new(d), &NullReporter);
    }
    let led = dir.as_deref().filter(|d| d.join(ledger::LEDGER_NAME).exists()).map(Ledger::load);
    let mut groups: Vec<(String, Vec<ToolChoice>)> = Vec::new();
    for t in &tools::catalog().tools {
        let choice = ToolChoice {
            id: t.id.clone(),
            name: t.name.clone(),
            group: t.group.clone(),
            default: t.default,
            requires: t.requires.join("; "),
            note: t.install.note.clone().unwrap_or_default(),
            size_hint_mb: t.size_hint_mb,
            disabled: t.is_disabled(),
            status: tools::tool_status(t, dir.as_deref(), led.as_ref()).to_string(),
        };
        match groups.iter_mut().find(|(g, _)| *g == t.group) {
            Some((_, v)) => v.push(choice),
            None => groups.push((t.group.clone(), vec![choice])),
        }
    }
    groups
}

/// Install `tool_ids` into an instance. Returns whether every tool installed.
pub fn install_tools(mo2_dir: &Path, tool_ids: &[String], force: bool, rep: &dyn Reporter) -> bool {
    rep.stage("tools", (!tool_ids.is_empty()).then_some(tool_ids.len()));
    let ok = match tools::install_tools(mo2_dir, tool_ids, force, rep) {
        Ok(ok) => ok,
        Err(e) => {
            rep.warn(&format!("{e:#}"));
            false
        }
    };
    rep.done("tools", if ok { "installed" } else { "one or more tools failed" });
    ok
}

// ----------------------------------------------------------- manage: instance status

#[derive(Debug, Clone)]
pub struct LayerSummary {
    pub slug: String,
    pub revision: i64,
    pub name: String,
    pub author: String,
    pub is_base: bool,
    pub mod_count: usize,
    pub latest_revision_number: Option<i64>,
    pub update_available: bool,
    /// Mods the last run on this layer went in without (`--skip-errors`).
    pub skipped: Vec<SkippedMod>,
}

#[derive(Debug, Clone)]
pub struct InstanceSummary {
    pub out: PathBuf,
    pub game_domain: String,
    pub game_name: String,
    pub mo2_version: String,
    pub layers: Vec<LayerSummary>,
    pub user_mod_count: usize,
    /// The archive store the instance uses.
    pub downloads_dir: PathBuf,
}

/// Offline check for the recent-instances list: does the folder still hold a ledger?
pub fn instance_exists(instance_dir: &Path) -> bool {
    instance_dir.join(ledger::LEDGER_NAME).is_file() || instance_dir.join(ledger::LEGACY_LEDGER_NAME).is_file()
}

/// An instance's ledger plus (network permitting) each layer's latest revision, looked
/// up in parallel. Works without a sign-in: collection metadata is anonymous GraphQL.
pub fn load_instance(instance_dir: &Path) -> ApiResult<InstanceSummary> {
    let paths = Paths::for_instance(instance_dir);
    migrate_legacy_instance(&paths, &NullReporter);
    if !paths.out.join(ledger::LEDGER_NAME).exists() {
        return Err(ApiError::msg(format!(
            "{} is not a c2mo2 instance ({} not found).",
            paths.out.display(),
            ledger::LEDGER_NAME
        )));
    }
    let led = Ledger::load(&paths.out);
    let game = &led.data.game;
    let client = NexusClient::new(oauth::default_auth());
    let domain = game.domain.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| "unknown".into());
    let latest: Vec<Option<i64>> = led
        .data
        .layers
        .par_iter()
        .map(|l| {
            client
                .revision_info(
                    &CollectionRef {
                        game: domain.clone(),
                        slug: l.slug.clone(),
                    },
                    None,
                )
                .ok()
                .map(|i| i.revision_number)
        })
        .collect();
    let layers = led
        .data
        .layers
        .iter()
        .zip(latest)
        .enumerate()
        .map(|(i, (l, latest))| LayerSummary {
            slug: l.slug.clone(),
            revision: l.revision,
            name: if l.name.is_empty() { l.slug.clone() } else { l.name.clone() },
            author: l.author.clone(),
            is_base: i == 0,
            mod_count: led.mods_owned_by(&l.owner(), false).len(),
            latest_revision_number: latest,
            update_available: latest.is_some_and(|v| v > l.revision),
            skipped: Ledger::layer_skipped(l),
        })
        .collect();
    let user_mod_count = led
        .scan_mods_dir(Some(&paths.mods()))
        .values()
        .filter(|o| o.as_slice() == [ledger::USER_OWNER])
        .count();
    Ok(InstanceSummary {
        out: paths.out.clone(),
        game_domain: game.domain.clone().unwrap_or_default(),
        game_name: game.mo2_name.clone().unwrap_or_default(),
        mo2_version: led.data.mo2.version.clone().unwrap_or_default(),
        layers,
        user_mod_count,
        downloads_dir: led.downloads_dir(),
    })
}

/// Every mod an instance's layers were built without, with the layer slug. Offline.
pub fn skipped_mods(instance_dir: &Path) -> Vec<(String, SkippedMod)> {
    if !instance_exists(instance_dir) {
        return vec![];
    }
    let led = Ledger::load(instance_dir);
    led.data
        .layers
        .iter()
        .flat_map(|l| Ledger::layer_skipped(l).into_iter().map(|s| (l.slug.clone(), s)))
        .collect()
}

/// Delete a whole instance folder. There is no undo. A custom archive store outside the
/// folder is left alone. Refuses a drive root and anything without a ledger, so a
/// mistyped path cannot take out an unrelated folder.
pub fn delete_instance(instance_dir: &Path, rep: &dyn Reporter) -> ApiResult<()> {
    let target = std::path::absolute(instance_dir).unwrap_or_else(|_| instance_dir.to_path_buf());
    if target.parent().is_none() {
        return Err(ApiError::msg(format!(
            "Refusing to delete {}: that is a drive root, not an instance.",
            target.display()
        )));
    }
    if !instance_exists(&target) {
        return Err(ApiError::msg(format!(
            "{} is not a c2mo2 instance ({} not found), so it will not be deleted.",
            target.display(),
            ledger::LEDGER_NAME
        )));
    }
    rep.stage("delete", None);
    rep.log(&format!("deleting {}", target.display()));
    // Top-level children in parallel: `mods/` and `Stock Game` dominate.
    let children: Vec<PathBuf> = fs::read_dir(&target)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    children.par_iter().for_each(|c| {
        if c.is_dir() {
            rmtree(c);
        } else {
            let _ = fs::remove_file(c);
        }
    });
    rmtree(&target);
    if target.exists() {
        return Err(ApiError::msg(format!(
            "{} could not be fully removed: a file is in use or could not be deleted. Close Mod Organizer 2 (and anything else using this folder) and try again. Whatever was already deleted has been deleted -- the folder is now a partial instance.",
            target.display()
        )));
    }
    rep.done("delete", &format!("removed {}", target.display()));
    Ok(())
}

// ------------------------------------------------------------------------ post-run

pub fn launch_mod_organizer(instance_dir: &Path) -> ApiResult<()> {
    let exe = instance_dir.join("ModOrganizer.exe");
    if !exe.exists() {
        return Err(ApiError::msg(format!("{} does not exist.", exe.display())));
    }
    crate::util::command(&exe)
        .current_dir(instance_dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| ApiError::msg(format!("could not start {}: {e}", exe.display())))
}

pub fn open_folder(path: &Path) -> ApiResult<()> {
    if !path.exists() {
        return Err(ApiError::msg(format!("{} does not exist.", path.display())));
    }
    open::that_detached(path).map_err(|e| ApiError::msg(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(sanitize_name("A: B?."), "A B");
        assert_eq!(sanitize_name("..."), "Instance");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
    }

    #[test]
    fn vdf_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("steamapps")).unwrap();
        fs::write(dir.path().join("steamapps/libraryfolders.vdf"), "\"0\" { \"path\"  \"D:\\\\SteamLibrary\" }").unwrap();
        assert_eq!(steam_library_paths(dir.path()), vec![PathBuf::from("D:\\SteamLibrary")]);
    }

    #[test]
    fn refuses_non_instance() {
        let dir = tempfile::tempdir().unwrap();
        assert!(delete_instance(dir.path(), &NullReporter).is_err());
        assert!(dir.path().exists());
    }
}
