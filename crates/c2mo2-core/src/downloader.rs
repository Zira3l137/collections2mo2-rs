//! Download the mods referenced by a collection manifest.
//!
//! Streams each Nexus-pinned file and each `source.type == "direct"` file into the
//! downloads folder, hashing MD5 *while* streaming (one pass over the bytes), verifies it
//! against the manifest, and writes an MO2/Wabbajack-compatible `.meta` sidecar plus a
//! `downloads.json` summary. An interrupted `.part` file is resumed with an HTTP range
//! request instead of starting over.
//!
//! `source.type == "bundle"` needs no network: the curator packed the mod into the
//! collection archive, which `fetch` already unpacked; a folder is zipped and a file is
//! copied into the downloads folder so downstream stages always see an archive.
//! `browse` and `manual` sources are files the user downloads by hand from the curator's
//! link; [`crate::manual_downloads`] finds or asks for them, one at a time, before the
//! parallel downloads start. Any other source type is recorded as `unsupported`.

use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use md5::{Digest, Md5};
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::manifest::{load_manifest, InstallMode, Mod};
use crate::manual_downloads;
use crate::nexus::{NexusClient, NexusError};
use crate::reporter::{Bytes, Reporter};
use crate::util::{fmt_bytes, md5_file, replace_file, write_json, Ini, IO_CHUNK};

const CHECKPOINT_EVERY: usize = 10;
const DIRECT_MAX_RETRIES: u32 = 3;
/// Where `fetch` leaves the collection archive's bundled mods, next to collection.json.
pub const BUNDLED_DIR: &str = "bundled";
/// Source types this stage turns into an archive on disk.
pub const SUPPORTED_SOURCE_TYPES: [&str; 5] = ["nexus", "direct", "bundle", "browse", "manual"];
const REPORT_EVERY: u64 = 2 << 20;

/// Nexus domain -> MO2 short game name.
pub const MO2_GAME_NAMES: [(&str, &str); 13] = [
    ("skyrimspecialedition", "SkyrimSE"),
    ("skyrim", "Skyrim"),
    ("skyrimvr", "SkyrimVR"),
    ("fallout4", "Fallout4"),
    ("fallout4vr", "Fallout4VR"),
    ("newvegas", "FalloutNV"),
    ("falloutnv", "FalloutNV"),
    ("fallout3", "Fallout3"),
    ("oblivion", "Oblivion"),
    ("morrowind", "Morrowind"),
    ("starfield", "Starfield"),
    ("enderal", "Enderal"),
    ("enderalspecialedition", "EnderalSE"),
];

/// The Nexus domain a mod's files live under: its own `domainName` (tools such as
/// BethINI are under `site`), else the collection's game.
pub fn mod_domain<'a>(m: &'a Mod, collection_domain: &'a str) -> &'a str {
    match m.domain_name.trim() {
        "" => collection_domain,
        d => d,
    }
}

/// The `gameName` for a `.meta`: the instance's MO2 game for the collection's own game,
/// the MO2 name of another game, or the bare domain (`site`) Mod Organizer and
/// Wabbajack use for Nexus's non-game section.
fn meta_game_name(domain: &str, collection_domain: &str, game_name: &str) -> String {
    if domain.eq_ignore_ascii_case(collection_domain) {
        return game_name.into();
    }
    mo2_game_name(domain).map(str::to_string).unwrap_or_else(|_| domain.to_string())
}

pub fn mo2_game_name(domain: &str) -> Result<&'static str, NexusError> {
    MO2_GAME_NAMES.iter().find(|(d, _)| *d == domain).map(|(_, n)| *n).ok_or_else(|| {
        let mut all: Vec<&str> = MO2_GAME_NAMES.iter().map(|(d, _)| *d).collect();
        all.sort_unstable();
        NexusError::Api(format!(
            "unknown Nexus domain {}; this game is not supported yet (supported domains: {}). \
             Please open an issue at https://github.com/Zira3l137/collections2mo2-rs/issues",
            crate::util::py_repr(domain),
            all.join(", ")
        ))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Ok,
    Skipped,
    Md5Mismatch,
    #[default]
    Error,
    Unsupported,
    /// A manual download (`browse`/`manual` source) nobody provided.
    Manual,
}

impl DownloadStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Skipped => "skip",
            Self::Md5Mismatch => "MISMATCH",
            Self::Error => "ERROR",
            Self::Unsupported => "unsupported",
            Self::Manual => "MANUAL",
        }
    }
    pub fn is_present(self) -> bool {
        matches!(self, Self::Ok | Self::Skipped)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DownloadEntry {
    pub name: String,
    pub mod_id: Option<i64>,
    pub file_id: Option<i64>,
    pub tag: Option<String>,
    pub md5: Option<String>,
    pub update_policy: Option<String>,
    pub install_mode: InstallMode,
    pub optional: bool,
    pub phase: i64,
    pub mod_type: String,
    pub file_name: Option<String>,
    pub path: Option<String>,
    pub size: Option<u64>,
    pub status: DownloadStatus,
    pub error: Option<String>,
    pub source_type: String,
    pub url: Option<String>,
    /// A manual download the user chose to go without when asked.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub user_skipped: bool,
    /// Why the archive could not be verified, when the user chose to use it anyway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unverified: Option<String>,
    /// Nexus would not serve this file, but its page might: ask the user for it.
    #[serde(skip)]
    pub fetch_by_hand: bool,
}

impl Default for DownloadEntry {
    fn default() -> Self {
        Self {
            name: String::new(),
            mod_id: None,
            file_id: None,
            tag: None,
            md5: None,
            update_policy: None,
            install_mode: InstallMode::Fresh,
            optional: false,
            phase: 0,
            mod_type: String::new(),
            file_name: None,
            path: None,
            size: None,
            status: DownloadStatus::Error,
            error: None,
            source_type: "nexus".into(),
            url: None,
            user_skipped: false,
            unverified: None,
            fetch_by_hand: false,
        }
    }
}

impl DownloadEntry {
    pub fn for_mod(m: &Mod) -> Self {
        Self {
            name: m.name.clone(),
            tag: m.source.tag.clone(),
            md5: m.source.md5.clone(),
            update_policy: m.source.update_policy.clone(),
            install_mode: m.install_mode(),
            optional: m.optional,
            phase: m.phase,
            mod_type: m.details.kind.clone(),
            source_type: if m.source.kind.is_empty() { "unknown".into() } else { m.source.kind.clone() },
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunState {
    pub manifest: String,
    pub domain: String,
    pub game_name: String,
    pub entries: Vec<DownloadEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_optional: Option<crate::optional_mods::Selection>,
}

/// Thread-safe byte counter shared by download workers, reporting at most every ~2 MiB.
struct ByteTracker<'a> {
    rep: &'a dyn Reporter,
    total_files: usize,
    total_bytes: Option<u64>,
    done_files: AtomicUsize,
    bytes_done: AtomicU64,
    last_reported: AtomicU64,
}

impl ByteTracker<'_> {
    fn add_bytes(&self, n: u64, label: &str) {
        let now = self.bytes_done.fetch_add(n, Ordering::Relaxed) + n;
        let last = self.last_reported.load(Ordering::Relaxed);
        if now - last.min(now) >= REPORT_EVERY && self.last_reported.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            self.rep.progress(
                self.done_files.load(Ordering::Relaxed),
                Some(self.total_files),
                label,
                Some(Bytes {
                    done: now,
                    total: self.total_bytes,
                }),
            );
        }
    }

    fn file_done(&self, label: &str, extra_bytes: u64) -> usize {
        let done = self.done_files.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = self.bytes_done.fetch_add(extra_bytes, Ordering::Relaxed) + extra_bytes;
        self.last_reported.store(bytes, Ordering::Relaxed);
        self.rep.progress(
            done,
            Some(self.total_files),
            label,
            Some(Bytes {
                done: bytes,
                total: self.total_bytes,
            }),
        );
        done
    }
}

/// Fields of an MO2 `.meta` sidecar.
pub struct MetaFields<'a> {
    pub game_name: &'a str,
    pub mod_id: i64,
    pub file_id: i64,
    pub name: &'a str,
    pub mod_name: &'a str,
    pub version: &'a str,
    pub file_category: &'a str,
    pub direct_url: Option<&'a str>,
    pub repository: &'a str,
}

/// Write an MO2-compatible `.meta` sidecar next to an archive.
pub fn write_meta(meta_path: &Path, f: &MetaFields) -> Result<()> {
    let mut ini = Ini::default();
    let s = "General";
    ini.set(s, "gameName", f.game_name);
    ini.set(s, "modID", f.mod_id.to_string());
    ini.set(s, "fileID", f.file_id.to_string());
    ini.set(s, "url", f.direct_url.unwrap_or(""));
    ini.set(s, "name", f.name);
    ini.set(s, "description", "");
    ini.set(s, "modName", f.mod_name);
    ini.set(s, "version", f.version);
    ini.set(s, "newestVersion", "");
    ini.set(s, "fileCategory", f.file_category);
    ini.set(s, "category", "");
    ini.set(s, "repository", f.repository);
    ini.set(s, "installed", "false");
    ini.set(s, "uninstalled", "false");
    ini.set(s, "paused", "false");
    ini.set(s, "removed", "false");
    if let Some(url) = f.direct_url {
        ini.set(s, "directURL", url);
    }
    ini.write(meta_path)
}

pub(crate) fn meta_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".meta");
    dest.with_file_name(name)
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

fn json_str(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn write_meta_nexus(m: &Mod, info: &Value, dest: &Path, game_name: &str, mod_id: i64, file_id: i64) -> Result<()> {
    let version = [m.version.clone(), json_str(info, "version"), json_str(info, "mod_version")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let name = Some(json_str(info, "name")).filter(|s| !s.is_empty()).unwrap_or_else(|| m.name.clone());
    let category = json_str(info, "category_id");
    write_meta(
        &meta_path(dest),
        &MetaFields {
            game_name,
            mod_id,
            file_id,
            name: &name,
            mod_name: &m.name,
            version: &version,
            file_category: if category == "0" { "" } else { &category },
            direct_url: None,
            repository: "Nexus",
        },
    )
}

/// A transport error, without the signed download URL reqwest puts in its message.
fn http_failure(e: reqwest::Error, url: &str) -> anyhow::Error {
    let shown = crate::logging::redact_url(url);
    let e = e.without_url();
    tracing::warn!(url = %shown, error = %e, "download request failed");
    anyhow::anyhow!("{e} ({shown})")
}

/// A connection dropped mid-download, again without the signed URL.
fn read_failure(e: io::Error, url: &str) -> anyhow::Error {
    let shown = crate::logging::redact_url(url);
    let kind = e.kind();
    let text = match e.into_inner() {
        Some(inner) => match inner.downcast::<reqwest::Error>() {
            Ok(re) => re.without_url().to_string(),
            Err(other) => other.to_string(),
        },
        None => format!("{kind}"),
    };
    tracing::warn!(url = %shown, error = %text, "download interrupted");
    anyhow::anyhow!("download interrupted: {text} ({shown})")
}

/// `": <first line of the response>"`, or nothing for an empty body.
fn excerpt(body: &str) -> String {
    let first = body.trim().lines().next().unwrap_or("").trim();
    if first.is_empty() {
        String::new()
    } else {
        format!(": {}", crate::nexus::truncate(first, 200))
    }
}

/// Stream `url` into `dest`'s `.part` file, resuming a previous partial download with a
/// range request when possible, and return the MD5 of the complete file.
fn stream_to_part(http: &reqwest::blocking::Client, url: &str, dest: &Path, tracker: Option<&ByteTracker>, label: &str) -> Result<String> {
    let part = part_path(dest);
    let mut hasher = Md5::new();
    let mut resume_from = 0u64;
    if let Ok(meta) = fs::metadata(&part) {
        if meta.len() > 0 {
            // Re-hash what is already there so the final digest covers the whole file.
            let mut f = fs::File::open(&part)?;
            let mut buf = vec![0u8; IO_CHUNK];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            resume_from = meta.len();
        }
    }
    let mut req = http.get(url);
    if resume_from > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
    }
    let mut resp = req.send().map_err(|e| http_failure(e, url))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        let shown = crate::logging::redact_url(url);
        tracing::warn!(%status, url = %shown, body = %crate::nexus::truncate(body.trim(), 2000), "download refused");
        bail!("HTTP {status} from {shown}{}", excerpt(&body));
    }
    let mut file = if resume_from > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        if let Some(t) = tracker {
            t.add_bytes(resume_from, label);
        }
        let mut f = fs::OpenOptions::new().write(true).open(&part)?;
        f.seek(io::SeekFrom::End(0))?;
        f
    } else {
        hasher = Md5::new();
        fs::File::create(&part)?
    };
    let mut out = io::BufWriter::with_capacity(IO_CHUNK, &mut file);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = resp.read(&mut buf).map_err(|e| read_failure(e, url))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        if let Some(t) = tracker {
            t.add_bytes(n as u64, label);
        }
    }
    out.flush()?;
    Ok(hex::encode(hasher.finalize()))
}

/// MD5-verify the finished `.part` and rename it into place (or aside as `.md5mismatch`).
fn finalize(dest: &Path, file_name: &str, out_dir: &Path, expected: Option<&str>, actual: &str, entry: &mut DownloadEntry) {
    let part = part_path(dest);
    let size = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    entry.size = Some(size);
    if let Some(expected) = expected.filter(|e| !e.is_empty() && !e.eq_ignore_ascii_case(actual)) {
        let bad = out_dir.join(format!("{file_name}.md5mismatch"));
        entry.status = DownloadStatus::Md5Mismatch;
        match replace_file(&part, &bad) {
            Ok(()) => {
                entry.error = Some(format!("md5 mismatch: expected {expected}, got {actual}"));
                entry.path = Some(bad.to_string_lossy().into_owned());
            }
            Err(e) => {
                entry.error = Some(format!("md5 mismatch (expected {expected}, got {actual}); also failed to rename bad file: {e}"));
            }
        }
        return;
    }
    match replace_file(&part, dest) {
        Ok(()) => entry.status = DownloadStatus::Ok,
        Err(e) => entry.error = Some(format!("could not move finished download into place: {e}")),
    }
}

/// True when `dest` exists and hashes to `expected`.
fn already_downloaded(dest: &Path, expected: Option<&str>, entry: &mut DownloadEntry) -> bool {
    let Some(expected) = expected.filter(|e| !e.is_empty()) else { return false };
    if !dest.is_file() {
        return false;
    }
    match md5_file(dest) {
        Ok(h) if h.eq_ignore_ascii_case(expected) => {
            entry.status = DownloadStatus::Skipped;
            entry.size = fs::metadata(dest).ok().map(|m| m.len());
            true
        }
        Ok(_) => false,
        Err(e) => {
            entry.error = Some(format!("could not hash existing file: {e}"));
            false
        }
    }
}

struct Ctx<'a> {
    client: &'a NexusClient,
    out_dir: &'a Path,
    domain: &'a str,
    game_name: &'a str,
    bundle_dir: Option<&'a Path>,
    tracker: Option<&'a ByteTracker<'a>>,
}

fn download_nexus(ctx: &Ctx, m: &Mod) -> DownloadEntry {
    let mut entry = DownloadEntry::for_mod(m);
    entry.source_type = "nexus".into();
    let (Some(mod_id), Some(file_id)) = (m.source.mod_id, m.source.file_id) else {
        entry.error = Some("file info failed: manifest entry has no modId/fileId".into());
        return entry;
    };
    entry.mod_id = Some(mod_id);
    entry.file_id = Some(file_id);
    let domain = mod_domain(m, ctx.domain);
    let meta_game = meta_game_name(domain, ctx.domain, ctx.game_name);
    let info = match ctx.client.mod_file_info(domain, mod_id, file_id) {
        Ok(i) => i,
        Err(e) => {
            entry.fetch_by_hand = e.is_not_found();
            entry.error = Some(format!("file info failed: {e}"));
            return entry;
        }
    };
    let file_name = [json_str(&info, "file_name"), m.source.logical_filename.clone().unwrap_or_default()]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{mod_id}_{file_id}.bin"));
    let dest = ctx.out_dir.join(&file_name);
    entry.file_name = Some(file_name.clone());
    entry.path = Some(dest.to_string_lossy().into_owned());
    let expected = m.source.md5.as_deref();
    if already_downloaded(&dest, expected, &mut entry) {
        let _ = write_meta_nexus(m, &info, &dest, &meta_game, mod_id, file_id);
        return entry;
    }
    let url = match ctx.client.mod_file_download_url(domain, mod_id, file_id) {
        Ok(u) => u,
        Err(e) => {
            entry.fetch_by_hand = e.is_not_found();
            entry.error = Some(format!("download link failed: {e}"));
            return entry;
        }
    };
    let _ = fs::create_dir_all(ctx.out_dir);
    match stream_to_part(&ctx.client.download_http(), &url, &dest, ctx.tracker, &file_name) {
        Ok(actual) => {
            finalize(&dest, &file_name, ctx.out_dir, expected, &actual, &mut entry);
            if entry.status == DownloadStatus::Ok {
                let _ = write_meta_nexus(m, &info, &dest, &meta_game, mod_id, file_id);
            }
        }
        Err(e) => {
            // Keep the .part: a later run resumes it with a range request.
            entry.error = Some(format!("download failed: {e:#}"));
        }
    }
    entry
}

/// URL path basename (decoded); else `logicalFilename`; else the mod name if it has an
/// extension.
pub fn direct_file_name(url: &str, m: &Mod) -> Option<String> {
    let base = url::Url::parse(url)
        .ok()
        .and_then(|u| u.path_segments().and_then(|mut s| s.next_back().map(str::to_string)))
        .map(|s| percent_encoding::percent_decode_str(&s).decode_utf8_lossy().into_owned())
        .unwrap_or_default();
    if !base.is_empty() {
        return Some(base);
    }
    if let Some(l) = m.source.logical_filename.clone().filter(|s| !s.is_empty()) {
        return Some(l);
    }
    Path::new(&m.name).extension().is_some().then(|| m.name.clone())
}

fn download_direct(ctx: &Ctx, m: &Mod) -> DownloadEntry {
    let mut entry = DownloadEntry::for_mod(m);
    entry.source_type = "direct".into();
    let url = m.source.url.clone().unwrap_or_default();
    entry.url = Some(url.clone()).filter(|u| !u.is_empty());
    if url.is_empty() {
        entry.error = Some("direct source has no url".into());
        return entry;
    }
    let Some(file_name) = direct_file_name(&url, m) else {
        entry.error = Some("could not determine a file name for direct download".into());
        return entry;
    };
    let dest = ctx.out_dir.join(&file_name);
    entry.file_name = Some(file_name.clone());
    entry.path = Some(dest.to_string_lossy().into_owned());
    let expected = m.source.md5.as_deref();
    let write = |dest: &Path| {
        write_meta(
            &meta_path(dest),
            &MetaFields {
                game_name: ctx.game_name,
                mod_id: 0,
                file_id: 0,
                name: &m.name,
                mod_name: &m.name,
                version: &m.version,
                file_category: "",
                direct_url: Some(&url),
                repository: "",
            },
        )
    };
    if already_downloaded(&dest, expected, &mut entry) {
        let _ = write(&dest);
        return entry;
    }
    let _ = fs::create_dir_all(ctx.out_dir);
    let http = ctx.client.download_http();
    let mut last_err = None;
    for attempt in 1..=DIRECT_MAX_RETRIES + 1 {
        match stream_to_part(&http, &url, &dest, ctx.tracker, &file_name) {
            Ok(actual) => {
                last_err = None;
                finalize(&dest, &file_name, ctx.out_dir, expected, &actual, &mut entry);
                break;
            }
            Err(e) => {
                last_err = Some(e);
                if attempt <= DIRECT_MAX_RETRIES {
                    std::thread::sleep(Duration::from_secs(1 << attempt));
                }
            }
        }
    }
    if let Some(e) = last_err {
        entry.error = Some(format!("download failed: {e:#}"));
        return entry;
    }
    if entry.status == DownloadStatus::Ok {
        let _ = write(&dest);
    }
    entry
}

/// Locate a bundle mod's content inside the unpacked collection archive.
pub fn bundled_source(bundle_dir: &Path, m: &Mod) -> Option<PathBuf> {
    if !bundle_dir.is_dir() {
        return None;
    }
    for name in [&m.source.file_expression, &m.source.logical_filename].into_iter().flatten() {
        if name.is_empty() {
            continue;
        }
        let c = bundle_dir.join(name);
        if c.exists() {
            return Some(c);
        }
    }
    let logical = m.source.logical_filename.clone().unwrap_or_default();
    let stem = Path::new(&logical)
        .file_stem()
        .map(|s| s.to_string_lossy().trim().to_lowercase())
        .unwrap_or_default();
    if stem.is_empty() {
        return None;
    }
    let mut children: Vec<PathBuf> = fs::read_dir(bundle_dir).ok()?.filter_map(|e| e.ok().map(|e| e.path())).collect();
    children.sort();
    children
        .into_iter()
        .find(|c| c.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains(&stem)))
}

fn bundle_archive_name(m: &Mod) -> String {
    let raw = [&m.source.logical_filename, &m.source.file_expression]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| m.name.clone());
    let stem = Path::new(&raw).file_stem().map(|s| s.to_string_lossy().trim().to_string()).unwrap_or_default();
    format!("Bundled - {}.zip", if stem.is_empty() { "bundled mod".to_string() } else { stem })
}

/// Zip `folder`'s *contents* (no wrapper folder) into `dest`, deflated, in sorted order
/// so the same tree always produces the same archive; via a `.part` file.
pub fn zip_folder(folder: &Path, dest: &Path) -> Result<()> {
    let tmp = part_path(dest);
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    let mut files = crate::util::list_files_rel(folder);
    files.sort_by_key(|p| p.to_lowercase());
    let res = (|| -> Result<()> {
        let mut z = zip::ZipWriter::new(io::BufWriter::new(fs::File::create(&tmp)?));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true);
        for rel in &files {
            z.start_file(rel.as_str(), opts)?;
            io::copy(&mut fs::File::open(folder.join(rel))?, &mut z)?;
        }
        z.finish()?.flush()?;
        replace_file(&tmp, dest)?;
        Ok(())
    })();
    let _ = fs::remove_file(&tmp);
    res
}

fn download_bundle(ctx: &Ctx, m: &Mod) -> DownloadEntry {
    let mut entry = DownloadEntry::for_mod(m);
    entry.source_type = "bundle".into();
    entry.md5 = None;
    let expression = [&m.source.file_expression, &m.source.logical_filename]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| m.name.clone());
    let Some(located) = ctx.bundle_dir.and_then(|d| bundled_source(d, m)) else {
        entry.status = DownloadStatus::Unsupported;
        entry.error = Some(format!("bundled file not found in collection archive: {expression}"));
        return entry;
    };
    let _ = fs::create_dir_all(ctx.out_dir);
    let lname = located.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (dest, already) = if located.is_dir() {
        let dest = ctx.out_dir.join(bundle_archive_name(m));
        let already = dest.exists();
        if !already {
            if let Err(e) = zip_folder(&located, &dest) {
                entry.error = Some(format!("could not pack bundled folder {}: {e}", crate::util::py_repr(&lname)));
                return entry;
            }
        }
        (dest, already)
    } else {
        let dest = ctx.out_dir.join(&lname);
        let src_len = fs::metadata(&located).map(|m| m.len()).ok();
        let already = dest.exists() && fs::metadata(&dest).map(|m| m.len()).ok() == src_len;
        if !already {
            if let Err(e) = fs::copy(&located, &dest) {
                entry.error = Some(format!("could not copy bundled file {}: {e}", crate::util::py_repr(&lname)));
                return entry;
            }
        }
        (dest, already)
    };
    entry.file_name = dest.file_name().map(|n| n.to_string_lossy().into_owned());
    entry.path = Some(dest.to_string_lossy().into_owned());
    match md5_file(&dest) {
        Ok(h) => entry.md5 = Some(h),
        Err(e) => {
            entry.error = Some(format!("could not hash bundled archive: {e}"));
            return entry;
        }
    }
    entry.size = fs::metadata(&dest).ok().map(|m| m.len());
    entry.status = if already { DownloadStatus::Skipped } else { DownloadStatus::Ok };
    let _ = write_meta(
        &meta_path(&dest),
        &MetaFields {
            game_name: ctx.game_name,
            mod_id: 0,
            file_id: 0,
            name: &m.name,
            mod_name: &m.name,
            version: &m.version,
            file_category: "",
            direct_url: None,
            repository: "",
        },
    );
    if !already {
        if let Some(t) = ctx.tracker {
            t.add_bytes(entry.size.unwrap_or(0), entry.file_name.as_deref().unwrap_or(""));
        }
    }
    entry
}

fn unsupported_entry(m: &Mod) -> DownloadEntry {
    let mut entry = DownloadEntry::for_mod(m);
    let instructions = m
        .source
        .instructions
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| m.instructions.clone());
    let instructions = instructions.trim();
    entry.url = m.source.url.clone();
    entry.status = DownloadStatus::Unsupported;
    entry.error = Some(format!(
        "source type {} not supported (instructions: {})",
        crate::util::py_repr(&entry.source_type),
        if instructions.is_empty() { "none" } else { instructions }
    ));
    entry
}

fn download_mod(ctx: &Ctx, m: &Mod) -> DownloadEntry {
    match m.source.kind.as_str() {
        "nexus" => download_nexus(ctx, m),
        "direct" => download_direct(ctx, m),
        "bundle" => download_bundle(ctx, m),
        _ => unsupported_entry(m),
    }
}

/// Options for [`run_download`].
pub struct DownloadOptions<'a> {
    pub manifest_path: &'a Path,
    pub out_dir: &'a Path,
    pub jobs: usize,
    pub limit: Option<usize>,
    pub include_optional: bool,
    pub selected_optional: Option<&'a crate::optional_mods::Selection>,
    pub json_path: Option<&'a Path>,
    /// Only download mods whose `source.tag` (or name) is in this set.
    pub only_tags: Option<&'a std::collections::HashSet<String>>,
    /// Also look here for manual downloads (`--manual-dir`).
    pub manual_dir: Option<&'a Path>,
}

/// One line per archive in the log file, with everything needed to look into a failure.
fn log_entry(e: &DownloadEntry) {
    let url = e.url.as_deref().map(crate::logging::redact_url);
    match e.status {
        DownloadStatus::Ok | DownloadStatus::Skipped => tracing::debug!(
            name = %e.name,
            tag = ?e.tag,
            mod_id = ?e.mod_id,
            file_id = ?e.file_id,
            source = %e.source_type,
            status = ?e.status,
            file = ?e.file_name,
            size = ?e.size,
            md5 = ?e.md5,
            "archive present"
        ),
        _ => tracing::error!(
            name = %e.name,
            tag = ?e.tag,
            mod_id = ?e.mod_id,
            file_id = ?e.file_id,
            source = %e.source_type,
            status = ?e.status,
            file = ?e.file_name,
            url = ?url,
            user_skipped = e.user_skipped,
            unverified = ?e.unverified,
            error = e.error.as_deref().unwrap_or(""),
            "archive not downloaded"
        ),
    }
}

/// Download every mod of the manifest. Returns the run state and whether every
/// download is present (no errors, no md5 mismatches, no missing manual downloads).
pub fn run_download(client: &NexusClient, opts: &DownloadOptions, rep: &dyn Reporter) -> Result<(RunState, bool)> {
    let manifest = load_manifest(opts.manifest_path)?;
    let Some(domain) = manifest.domain() else {
        rep.warn("could not determine game domain from manifest");
        bail!("could not determine game domain from manifest");
    };
    let game_name = mo2_game_name(&domain)?;
    let mut selected: Vec<&Mod> = manifest
        .mods
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let include = opts
                .selected_optional
                .map_or(opts.include_optional || !m.optional, |selected| crate::optional_mods::includes(i, m, selected));
            include.then_some(m)
        })
        .collect();
    if let Some(only) = opts.only_tags {
        selected.retain(|m| only.contains(m.tag_or_name()));
    }
    if let Some(limit) = opts.limit {
        selected.truncate(limit);
    }
    let manifest_abs = std::path::absolute(opts.manifest_path)?;
    let state = RunState {
        manifest: manifest_abs.to_string_lossy().into_owned(),
        domain: domain.clone(),
        game_name: game_name.into(),
        entries: vec![],
        selected_optional: opts.selected_optional.cloned(),
    };
    let downloads_json = opts.json_path.map(Path::to_path_buf).unwrap_or_else(|| opts.out_dir.join("downloads.json"));
    // Files the user chose to use without verification last time: not asked again.
    let accepted: std::collections::HashMap<(String, String), (PathBuf, String)> = crate::util::read_json::<RunState>(&downloads_json)
        .map(|prev| {
            prev.entries
                .into_iter()
                .filter(|e| e.unverified.is_some() && e.status.is_present())
                .filter_map(|e| Some(((e.tag.unwrap_or_default(), e.name), (PathBuf::from(e.path?), e.md5?))))
                .collect()
        })
        .unwrap_or_default();
    let accepted_for = |m: &Mod| accepted.get(&(m.source.tag.clone().unwrap_or_default(), m.name.clone())).cloned();
    let total = selected.len();
    if total == 0 {
        write_json(&downloads_json, &state)?;
        rep.done("download", "no mods to download");
        return Ok((state, true));
    }
    fs::create_dir_all(opts.out_dir)?;
    let jobs = if opts.jobs == 0 { 4 } else { opts.jobs };
    rep.stage("download", Some(total));
    rep.log(&format!("downloading {total} mod(s) for {game_name} ({domain}) with {jobs} worker(s)"));
    let expected_bytes: i64 = selected.iter().map(|m| m.source.file_size.unwrap_or(0).max(0)).sum();
    let tracker = ByteTracker {
        rep,
        total_files: total,
        total_bytes: (expected_bytes > 0).then_some(expected_bytes as u64),
        done_files: AtomicUsize::new(0),
        bytes_done: AtomicU64::new(0),
        last_reported: AtomicU64::new(0),
    };
    let bundle_dir = manifest_abs.parent().map(|p| p.join(BUNDLED_DIR));
    let ctx = Ctx {
        client,
        out_dir: opts.out_dir,
        domain: &domain,
        game_name,
        bundle_dir: bundle_dir.as_deref(),
        tracker: Some(&tracker),
    };
    let start = Instant::now();
    let shared = Mutex::new(state);
    let record = |entry: DownloadEntry, counted_bytes: u64| {
        let size_str = entry.size.filter(|s| *s > 0).map(fmt_bytes).unwrap_or_else(|| "-".into());
        let mut line = format!("{:<8} {}  {size_str}", entry.status.label(), entry.file_name.as_deref().unwrap_or(&entry.name));
        if let (Some(err), false) = (&entry.error, entry.status == DownloadStatus::Skipped) {
            line.push_str(&format!("  ({err})"));
        }
        log_entry(&entry);
        if !entry.status.is_present() {
            // Progress lines are coalesced in the GUI; a failure must not be.
            rep.warn(&format!("{}: {}", entry.name, entry.error.as_deref().unwrap_or(entry.status.label())));
        }
        let done = tracker.file_done(&line, counted_bytes);
        let mut st = shared.lock();
        st.entries.push(entry);
        if done.is_multiple_of(CHECKPOINT_EVERY) {
            let _ = write_json(&downloads_json, &*st);
        }
    };

    // Manual downloads first, one at a time: they may need the user, who can then
    // leave the long unattended part running.
    let (manual, automatic): (Vec<&Mod>, Vec<&Mod>) = selected.into_iter().partition(|m| manual_downloads::is_manual(&m.source.kind));
    let mut stopped = false;
    if !manual.is_empty() {
        let finder = manual_downloads::Finder::new(opts.out_dir, opts.manual_dir);
        rep.log(&format!(
            "{} mod(s) must be downloaded by hand; looking in {}",
            manual.len(),
            finder.dirs().iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
        for (i, m) in manual.iter().enumerate() {
            let mut req = manual_downloads::ManualDownload::for_mod(m, i + 1, manual.len(), finder.dirs().to_vec());
            req.accepted = accepted_for(m);
            match manual_downloads::obtain(m, req, opts.out_dir, game_name, &finder, rep) {
                Ok(entry) => {
                    let bytes = entry.size.filter(|_| entry.status.is_present()).unwrap_or(0);
                    record(entry, bytes);
                }
                Err(manual_downloads::Cancelled) => {
                    stopped = true;
                    break;
                }
            }
        }
    }
    let by_hand: Mutex<Vec<(&Mod, DownloadEntry)>> = Mutex::new(vec![]);
    if !stopped && !rep.cancelled() {
        crate::util::pool(jobs).install(|| {
            // `try_for_each` stops handing out new mods once the user cancels.
            let _ = automatic.par_iter().with_max_len(1).try_for_each(|m| {
                if rep.cancelled() {
                    return Err(());
                }
                let entry = download_mod(&ctx, m);
                if entry.fetch_by_hand {
                    tracing::warn!(name = %entry.name, error = ?entry.error, "Nexus will not serve this file; asking for it after the other downloads");
                    by_hand.lock().push((*m, entry));
                    return Ok(());
                }
                let extra = if entry.status == DownloadStatus::Skipped {
                    entry.size.unwrap_or(0)
                } else {
                    0
                };
                record(entry, extra);
                Ok(())
            });
        });
    }
    // Files Nexus would not serve, one at a time after the unattended part: the user
    // may have them, or can get them from the mod's page.
    let mut by_hand = by_hand.into_inner();
    by_hand.sort_by_key(|(m, _)| manifest.mods.iter().position(|x| std::ptr::eq(x, *m)));
    if !by_hand.is_empty() && !stopped && !rep.cancelled() {
        let finder = manual_downloads::Finder::new(opts.out_dir, opts.manual_dir);
        rep.log(&format!(
            "{} file(s) could not be downloaded from Nexus Mods; looking for them in {}",
            by_hand.len(),
            finder.dirs().iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
        let count = by_hand.len();
        for (i, (m, failed)) in by_hand.into_iter().enumerate() {
            if stopped {
                record(failed, 0);
                continue;
            }
            let domain = mod_domain(m, &domain);
            let nexus = manual_downloads::NexusFile {
                domain: domain.to_string(),
                mod_id: failed.mod_id.unwrap_or_default(),
                file_id: failed.file_id.unwrap_or_default(),
                meta_game: meta_game_name(domain, ctx.domain, game_name),
                error: failed.error.clone().unwrap_or_default(),
            };
            let mut req = manual_downloads::ManualDownload::for_nexus_failure(m, nexus, i + 1, count, finder.dirs().to_vec());
            req.accepted = accepted_for(m);
            match manual_downloads::obtain(m, req, opts.out_dir, game_name, &finder, rep) {
                Ok(entry) => {
                    let bytes = entry.size.filter(|_| entry.status.is_present()).unwrap_or(0);
                    record(entry, bytes);
                }
                Err(manual_downloads::Cancelled) => {
                    stopped = true;
                    record(failed, 0);
                }
            }
        }
    }
    let mut state = shared.into_inner();
    if stopped || rep.cancelled() {
        let _ = write_json(&downloads_json, &state);
        anyhow::bail!("download cancelled");
    }
    // Keep manifest order so the file is stable across runs.
    let order: std::collections::HashMap<(String, String), usize> = manifest
        .mods
        .iter()
        .enumerate()
        .map(|(i, m)| ((m.source.tag.clone().unwrap_or_default(), m.name.clone()), i))
        .collect();
    state
        .entries
        .sort_by_key(|e| order.get(&(e.tag.clone().unwrap_or_default(), e.name.clone())).copied().unwrap_or(usize::MAX));
    write_json(&downloads_json, &state)?;
    let count = |s: DownloadStatus| state.entries.iter().filter(|e| e.status == s).count();
    let total_bytes: u64 = state.entries.iter().filter_map(|e| e.size).sum();
    rep.done(
        "download",
        &format!(
            "done in {:.1}s: ok={} skipped={} md5_mismatch={} error={} unsupported={} manual_missing={}  total={}",
            start.elapsed().as_secs_f64(),
            count(DownloadStatus::Ok),
            count(DownloadStatus::Skipped),
            count(DownloadStatus::Md5Mismatch),
            count(DownloadStatus::Error),
            count(DownloadStatus::Unsupported),
            count(DownloadStatus::Manual),
            fmt_bytes(total_bytes)
        ),
    );
    rep.log(&format!("downloads.json: {}", downloads_json.display()));
    let ok = count(DownloadStatus::Md5Mismatch) == 0 && count(DownloadStatus::Error) == 0 && count(DownloadStatus::Manual) == 0;
    Ok((state, ok))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(v: serde_json::Value) -> Mod {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn direct_names() {
        let x = m(serde_json::json!({"name": "X", "source": {"type": "direct"}}));
        assert_eq!(direct_file_name("https://e.com/a/My%20File.7z?x=1", &x).as_deref(), Some("My File.7z"));
        let y = m(serde_json::json!({"name": "thing.zip", "source": {"type": "direct"}}));
        assert_eq!(direct_file_name("https://e.com/", &y).as_deref(), Some("thing.zip"));
    }

    #[test]
    fn bundle_zip_and_locate() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("bundled/Bundled - foo.7z (v)/textures");
        fs::create_dir_all(&bundled).unwrap();
        fs::write(bundled.join("a.dds"), b"dds").unwrap();
        let mm = m(serde_json::json!({"name": "Foo", "source": {"type": "bundle", "fileExpression": "Bundled - foo.7z (v)", "logicalFilename": "foo.7z"}}));
        let src = bundled_source(&dir.path().join("bundled"), &mm).unwrap();
        assert!(src.is_dir());
        assert_eq!(bundle_archive_name(&mm), "Bundled - foo.zip");
        let dest = dir.path().join("dl/Bundled - foo.zip");
        zip_folder(&src, &dest).unwrap();
        let entries = crate::sevenzip::list_archive(&dest).unwrap();
        assert_eq!(entries[0].path, "textures/a.dds");
    }

    #[test]
    fn selected_optional_mods_are_the_only_optionals_downloaded_and_installed() {
        use crate::archive_inspect::run_inspect;
        use crate::installer::{run_install, InstallOptions};
        use crate::optional_mods::Selection;
        use crate::reporter::NullReporter;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let manifest_path = root.join("collection.json");
        let manifest = serde_json::json!({
            "info": {"domainName": "skyrimspecialedition"},
            "mods": [
                {"name": "Required", "source": {"type": "bundle", "tag": "req", "fileExpression": "required"}},
                {"name": "Add-on", "optional": true, "source": {"type": "bundle", "tag": "addon-a", "fileExpression": "excluded"}},
                {"name": "Add-on", "optional": true, "source": {"type": "bundle", "tag": "addon-b", "fileExpression": "included"}}
            ]
        });
        write_json(&manifest_path, &manifest).unwrap();
        for directory in ["required", "excluded", "included"] {
            let bundled = root.join(BUNDLED_DIR).join(directory).join("textures");
            fs::create_dir_all(&bundled).unwrap();
            fs::write(bundled.join(format!("{directory}.dds")), directory).unwrap();
        }

        let downloads = root.join("downloads");
        let downloads_json = root.join("downloads.json");
        let opts = DownloadOptions {
            manifest_path: &manifest_path,
            out_dir: &downloads,
            jobs: 1,
            limit: None,
            include_optional: true,
            selected_optional: Some(&Selection::from([2])),
            json_path: Some(&downloads_json),
            only_tags: None,
            manual_dir: None,
        };
        let (state, ok) = run_download(&NexusClient::new(None), &opts, &NullReporter).unwrap();
        assert!(ok);
        assert_eq!(
            state.entries.iter().filter_map(|entry| entry.tag.as_deref()).collect::<Vec<_>>(),
            ["req", "addon-b"]
        );
        assert!(!downloads.join("Bundled - excluded.zip").exists());

        let inspect_json = root.join("inspect.json");
        let (_, errors) = run_inspect(&downloads_json, Some(&inspect_json), 1, &NullReporter).unwrap();
        assert_eq!(errors, 0);
        let mods_dir = root.join("mods");
        let (_, installed, errors) = run_install(
            &InstallOptions {
                inspect_json,
                mods_dir: Some(mods_dir.clone()),
                jobs: 1,
                ..Default::default()
            },
            &NullReporter,
        )
        .unwrap();
        assert_eq!(errors, 0);
        assert_eq!(installed.entries.iter().map(|entry| entry.tag.as_str()).collect::<Vec<_>>(), ["req", "addon-b"]);
        assert!(installed
            .entries
            .into_iter()
            .filter(|entry| entry.optional)
            .all(|entry| { mods_dir.join(entry.folder).join("textures/included.dds").exists() }));
    }

    fn zip_with(path: &Path, inner: &str, content: &[u8]) {
        let mut z = zip::ZipWriter::new(fs::File::create(path).unwrap());
        z.start_file(inner, zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(content).unwrap();
        z.finish().unwrap();
    }

    fn manual_manifest(root: &Path, md5: &str) -> PathBuf {
        let manifest_path = root.join("collection.json");
        write_json(
            &manifest_path,
            &serde_json::json!({
                "info": {"domainName": "skyrimspecialedition"},
                "mods": [
                    {"name": "Modern Stagger Lock AE", "version": "1.0.0", "source": {
                        "type": "browse", "tag": "msl", "md5": md5,
                        "url": "https://github.com/example/ModernStaggerLock/releases/tag/v1.07a"
                    }},
                    {"name": "Required", "source": {"type": "bundle", "tag": "req", "fileExpression": "required"}}
                ]
            }),
        )
        .unwrap();
        let bundled = root.join(BUNDLED_DIR).join("required").join("textures");
        fs::create_dir_all(&bundled).unwrap();
        fs::write(bundled.join("required.dds"), b"r").unwrap();
        manifest_path
    }

    #[test]
    fn a_manual_download_found_in_the_manual_dir_is_installed_like_any_other() {
        use crate::archive_inspect::run_inspect;
        use crate::installer::{run_install, InstallOptions};
        use crate::reporter::NullReporter;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let inbox = root.join("inbox");
        fs::create_dir_all(&inbox).unwrap();
        let archive = inbox.join("ModernStaggerLock.zip");
        zip_with(&archive, "SKSE/Plugins/ModernStaggerLock.dll", b"dll");
        let md5 = md5_file(&archive).unwrap();
        let manifest_path = manual_manifest(root, &md5);
        let downloads = root.join("downloads");
        let downloads_json = root.join("downloads.json");
        let opts = DownloadOptions {
            manifest_path: &manifest_path,
            out_dir: &downloads,
            jobs: 1,
            limit: None,
            include_optional: true,
            selected_optional: None,
            json_path: Some(&downloads_json),
            only_tags: None,
            manual_dir: Some(&inbox),
        };
        let (state, ok) = run_download(&NexusClient::new(None), &opts, &NullReporter).unwrap();
        assert!(ok);
        let msl = state.entries.iter().find(|e| e.tag.as_deref() == Some("msl")).unwrap();
        assert_eq!(msl.status, DownloadStatus::Ok);
        assert_eq!(msl.source_type, "browse");
        assert!(downloads.join("ModernStaggerLock.zip").is_file());

        let inspect_json = root.join("inspect.json");
        let (_, errors) = run_inspect(&downloads_json, Some(&inspect_json), 1, &NullReporter).unwrap();
        assert_eq!(errors, 0);
        let mods_dir = root.join("mods");
        let (_, installed, errors) = run_install(
            &InstallOptions {
                inspect_json,
                mods_dir: Some(mods_dir.clone()),
                jobs: 1,
                ..Default::default()
            },
            &NullReporter,
        )
        .unwrap();
        assert_eq!(errors, 0);
        let entry = installed.entries.iter().find(|e| e.tag == "msl").unwrap();
        assert!(mods_dir.join(&entry.folder).join("SKSE/Plugins/ModernStaggerLock.dll").is_file());
    }

    #[test]
    fn a_missing_manual_download_fails_the_stage_without_stopping_the_others() {
        use crate::reporter::NullReporter;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let manifest_path = manual_manifest(root, "0123456789abcdef0123456789abcdef");
        let downloads = root.join("downloads");
        let downloads_json = root.join("downloads.json");
        let opts = DownloadOptions {
            manifest_path: &manifest_path,
            out_dir: &downloads,
            jobs: 1,
            limit: None,
            include_optional: true,
            selected_optional: None,
            json_path: Some(&downloads_json),
            only_tags: None,
            manual_dir: None,
        };
        let (state, ok) = run_download(&NexusClient::new(None), &opts, &NullReporter).unwrap();
        assert!(!ok);
        let status = |tag: &str| state.entries.iter().find(|e| e.tag.as_deref() == Some(tag)).unwrap().status;
        assert_eq!(status("msl"), DownloadStatus::Manual);
        assert_eq!(status("req"), DownloadStatus::Ok);

        let failures = crate::create::download_failures(&downloads_json);
        assert_eq!(failures.unavailable.len(), 1);
        assert!(failures.unavailable[0].1.contains("github.com/example"));
        assert!(!failures.allowed(false, false));
        assert!(failures.allowed(true, false));
    }

    #[test]
    fn a_mod_hosted_under_another_nexus_section_uses_its_own_domain() {
        let tool = m(serde_json::json!({"name": "Bethini Pie", "domainName": "site", "source": {"type": "nexus", "modId": 631, "fileId": 6848}}));
        let plain = m(serde_json::json!({"name": "SkyUI", "source": {"type": "nexus", "modId": 12604, "fileId": 1}}));
        assert_eq!(mod_domain(&tool, "skyrimspecialedition"), "site");
        assert_eq!(mod_domain(&plain, "skyrimspecialedition"), "skyrimspecialedition");
        assert_eq!(meta_game_name("site", "skyrimspecialedition", "SkyrimSE"), "site");
        assert_eq!(meta_game_name("skyrimspecialedition", "skyrimspecialedition", "SkyrimSE"), "SkyrimSE");
        assert_eq!(meta_game_name("skyrim", "skyrimspecialedition", "SkyrimSE"), "Skyrim");
    }

    #[test]
    fn only_not_found_answers_send_a_file_to_the_user() {
        let gone = NexusError::Api("Nexus API: HTTP 404 Not Found from https://x: No Mod Found: 631".into());
        let limited = NexusError::Api("Nexus API: HTTP 429 Too Many Requests from https://x: slow down".into());
        assert!(gone.is_not_found());
        assert!(!limited.is_not_found());
        assert!(!NexusError::AuthRequired("Premium required".into()).is_not_found());
    }

    #[test]
    fn game_names() {
        assert_eq!(mo2_game_name("newvegas").unwrap(), "FalloutNV");
        assert!(mo2_game_name("nope").is_err());
    }
}
