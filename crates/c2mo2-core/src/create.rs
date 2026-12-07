//! `create`: one command from a collection URL to a runnable MO2 instance.
//!
//! The stages (`fetch`, `download`, `inspect`, `install`, `profile`, `build`) stay usable
//! on their own; `create` runs them in order with explicit paths. The result is a
//! self-contained instance:
//!
//! ```text
//! <out>/ModOrganizer.exe, mods/, profiles/, overwrite/, Stock Game/
//! <out>/downloads/                  MO2's download folder and our archive store
//! <out>/c2mo2-instance.json         the ledger: who owns which mod folder
//! <out>/c2mo2/collections/<slug>/<revision>/archive/collection.json
//! <out>/c2mo2/<slug>-<rev>.{downloads,inspect,install,categories}.json
//! <out>/c2mo2/profile-report.json   the profile, rendered from all layers at once
//! ```
//!
//! Every stage is skipped when its output is already there and consistent with the
//! stage before it, so an interrupted run resumes and a repeat run is a no-op.
//! `add` (see [`crate::layers`]) runs the same [`add_layer`] against an existing
//! instance, which is why the stage JSON is named per layer.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde_json::Value;

use crate::archive_inspect::run_inspect;
use crate::auth;
use crate::build::{self, run_build, BuildOptions, BUILD_META};
use crate::categories;
use crate::downloader::{mo2_game_name, run_download, DownloadOptions, SUPPORTED_SOURCE_TYPES};
use crate::game_version::{check_game_version, VersionStatus};
use crate::installer::{run_install, stamp_owner, InstallOptions};
use crate::ledger::{self, Ledger, SkippedMod};
use crate::manifest::{fetch_manifest, load_manifest, Manifest};
use crate::nexus::{CollectionRef, NexusClient, NOT_SIGNED_IN};
use crate::optional_mods::{self, OptionalPolicy, Selection};
use crate::profile::{self, RenderOptions};
use crate::reporter::Reporter;
use crate::util::same_path;

/// Instance path length beyond which Windows' 260-character budget gets tight.
pub const PATH_WARN_LEN: usize = 40;

/// The stage JSON a layer owns, as `(ledger key, pre-layering file name)`.
pub const STAGE_FILES: [(&str, &str); 5] = [
    ("downloads", "downloads.json"),
    ("inspect", "inspect.json"),
    ("install", "install.json"),
    ("categories", "categories.json"),
    ("optional-mods", "optional-mods.json"),
];

pub const LEGACY_STAGE_DIR_NAME: &str = "c2wj";
pub const LEGACY_BUILD_META_NAME: &str = "c2wj-build.json";
pub const MD5_MISMATCH_REASON: &str = "md5 mismatch: the file Nexus served is not the one the collection pinned";

// ------------------------------------------------------------ location warnings

/// Lowercase, forward-slashed, without trailing slash: for prefix comparisons the way
/// Windows compares paths.
fn norm_path(text: &str) -> String {
    text.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// True when `path` is `parent` or lives under it.
pub fn is_within(path: &str, parent: &str) -> bool {
    let (child, root) = (norm_path(path), norm_path(parent));
    !root.is_empty() && (child == root || child.starts_with(&format!("{root}/")))
}

fn has_component(path: &str, names: &[&str]) -> bool {
    norm_path(path).split('/').any(|p| names.contains(&p))
}

/// Advisory warnings about `path` as an instance location; empty when it is fine.
pub fn instance_path_warnings(path: &Path, game_path: Option<&Path>) -> Vec<String> {
    let text = path.to_string_lossy().into_owned();
    let mut w = Vec::new();
    let len = text.chars().count();
    if len > PATH_WARN_LEN {
        w.push(format!(
            "This path is {len} characters long. Windows caps full paths at 260, and mod files nest deeply inside the instance -- {PATH_WARN_LEN} or fewer (e.g. D:\\Skyrim) leaves room for the deepest file."
        ));
    }
    let program_dirs: Vec<String> = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .collect();
    if program_dirs.iter().any(|d| is_within(&text, d)) || has_component(&text, &["program files", "program files (x86)"]) {
        w.push(
            "This path is under Program Files. Windows protects those folders, and MO2, its plugins and the mods themselves write there constantly -- UAC and file virtualisation break that. Pick a folder outside Program Files (e.g. D:\\Skyrim).".into(),
        );
    }
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    if is_within(&text, &system_root) {
        w.push(
            "This path is inside the Windows folder. Do not install a modding instance there: it is Windows' own directory, permission-restricted and serviced by Windows Update. Pick a folder like D:\\Skyrim instead.".into(),
        );
    }
    if text.to_lowercase().contains("onedrive") {
        w.push("This path is inside OneDrive. OneDrive can sync or lock files mid-install; pick a folder outside it.".into());
    }
    let home = dirs::home_dir();
    if let Some(h) = &home {
        if is_within(&text, &h.join("Documents").to_string_lossy()) {
            w.push(
                "This path is under Documents. A dedicated folder (e.g. D:\\Skyrim) is usually faster and avoids backup/antivirus tools scanning tens of thousands of mod files.".into(),
            );
        }
    }
    let mut desktops: Vec<PathBuf> = home.iter().map(|h| h.join("Desktop")).collect();
    if let Ok(od) = std::env::var("OneDrive") {
        desktops.push(Path::new(&od).join("Desktop"));
    }
    if desktops.iter().any(|d| is_within(&text, &d.to_string_lossy())) {
        w.push(
            "This path is on the Desktop. Like Documents it is swept up by backup, sync and antivirus tools scanning tens of thousands of mod files, and it starts the path far from the drive root. A dedicated folder (e.g. D:\\Skyrim) is faster and safer.".into(),
        );
    }
    if has_component(&text, &["steamapps"]) {
        w.push(
            "This path is inside a Steam library (steamapps). Steam verifies and updates the files under its library and can overwrite or delete the instance; keep the instance outside every Steam library folder.".into(),
        );
    }
    if let Some(g) = game_path {
        if is_within(&text, &g.to_string_lossy()) {
            w.push(
                "This path is inside the game folder. Building an instance there would copy the game into itself when the game is copied into the instance (--stock-game); keep the instance in its own folder (e.g. D:\\Skyrim).".into(),
            );
        }
    }
    w
}

/// Warnings about `downloads` as a custom archive store (`--downloads-dir`).
pub fn downloads_path_warnings(downloads: &Path, instance: Option<&Path>, game_path: Option<&Path>) -> Vec<String> {
    let text = downloads.to_string_lossy().into_owned();
    let mut w: Vec<String> = instance_path_warnings(downloads, game_path)
        .into_iter()
        .filter(|x| !x.contains("characters long"))
        .collect();
    if let Some(inst) = instance {
        if downloads == inst {
            w.push(
                "The downloads folder is the instance folder itself. Give the archives their own folder (e.g. E:\\NexusDownloads, or leave this blank to use <instance>\\downloads).".into(),
            );
        } else if ["mods", "overwrite", "profiles"]
            .iter()
            .any(|sub| is_within(&text, &inst.join(sub).to_string_lossy()))
        {
            w.push(
                "The downloads folder is inside the instance's mods/, overwrite/ or profiles/ folder, where MO2 would treat the archives as mod files. Put it next to the instance or on another drive instead.".into(),
            );
        }
    }
    w
}

/// Log how the installed game version compares with the collection's. Advisory only: a
/// mismatch warns on the base layer and is a plain note on an add-on.
pub fn report_game_version(
    manifest: &Manifest,
    game_path: Option<&Path>,
    game_name: Option<&str>,
    rep: &dyn Reporter,
    is_base: bool,
) -> Option<(VersionStatus, String)> {
    let versions = manifest.info.game_versions();
    let (status, mut message) = check_game_version(&versions, game_path, game_name)?;
    if status == VersionStatus::Match || !is_base {
        if status != VersionStatus::Match {
            message = format!(
                "note: this add-on collection lists game version {}; the base collection's version is the one that applies",
                versions.join(", ")
            );
        }
        rep.log(&message);
    } else {
        rep.warn(&message);
    }
    Some((status, message))
}

// --------------------------------------------------------------------- run state

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StageStatus {
    Ok,
    Skipped,
    Failed,
    Warned,
}

impl StageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::Warned => "warned",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StageResult {
    pub name: String,
    pub status: StageStatus,
    pub detail: String,
}

/// Bookkeeping for one `create` / `add` / `update` invocation.
pub struct Run<'a> {
    pub reporter: &'a dyn Reporter,
    pub stages: Vec<StageResult>,
    pub skipped: Vec<SkippedMod>,
    started: Instant,
}

impl<'a> Run<'a> {
    pub fn new(reporter: &'a dyn Reporter) -> Self {
        Self {
            reporter,
            stages: vec![],
            skipped: vec![],
            started: Instant::now(),
        }
    }

    pub fn skip(&mut self, name: &str, stage: &str, reason: &str) {
        tracing::warn!(mod_name = name, stage, "skipped: {reason}");
        self.skipped.push(SkippedMod {
            name: name.into(),
            stage: stage.into(),
            reason: reason.into(),
        });
    }

    pub fn record(&mut self, name: &str, status: StageStatus, detail: impl Into<String>) {
        let detail = detail.into();
        match status {
            StageStatus::Failed => tracing::error!(stage = name, "stage failed: {detail}"),
            StageStatus::Skipped => tracing::info!(stage = name, "stage up to date: {detail}"),
            _ => tracing::info!(stage = name, status = ?status, "stage finished: {detail}"),
        }
        match status {
            StageStatus::Skipped => self.reporter.done(
                name,
                &if detail.is_empty() {
                    "up to date".into()
                } else {
                    format!("up to date ({detail})")
                },
            ),
            StageStatus::Failed => self.reporter.warn(&format!("{name} failed: {detail}")),
            _ => {}
        }
        self.stages.push(StageResult {
            name: name.into(),
            status,
            detail,
        });
    }

    pub fn failed(&self) -> bool {
        self.stages.iter().any(|s| s.status == StageStatus::Failed)
    }

    /// Whether the reporter asked to stop; records `stage` as failed ("cancelled") if so,
    /// so the summary shows where the run stopped.
    pub fn cancelled_before(&mut self, stage: &str) -> bool {
        if !self.reporter.cancelled() {
            return false;
        }
        self.record(stage, StageStatus::Failed, "cancelled");
        true
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// The final report: stage lines, the skipped mods, and the exit code.
    pub fn finish(&self, out: &Path, label: &str, mod_count: Option<usize>) -> RunReport {
        let rep = self.reporter;
        rep.stage("summary", None);
        for s in &self.stages {
            let mut line = format!("  {:<8} {}", s.status.as_str(), s.name);
            if !s.detail.is_empty() {
                line.push_str(&format!("  ({})", s.detail));
            }
            rep.log(&line);
        }
        rep.log(&format!("  elapsed: {:.1}s", self.elapsed_secs()));
        if !self.skipped.is_empty() {
            rep.warn(&format!(
                "{} mod(s) are NOT in the instance (--skip-errors / --allow-missing); install them by hand or re-run once Nexus serves them:",
                self.skipped.len()
            ));
            for s in &self.skipped {
                rep.warn(&format!("  {}  [{}] {}", s.name, s.stage, s.reason));
            }
        }
        let code = if self.failed() {
            rep.warn(&format!("{label} did not finish: see the failed stage above"));
            1
        } else {
            rep.log("");
            rep.log(&format!("launch MO2:  {}", out.join("ModOrganizer.exe").display()));
            rep.log(&format!("ledger:      {}", out.join(ledger::LEDGER_NAME).display()));
            if let Some(n) = mod_count.filter(|n| *n > 0) {
                rep.log(&format!("note: first start indexes {n} mods and may take a minute"));
            }
            0
        };
        RunReport {
            code,
            stages: self.stages.clone(),
            skipped: self.skipped.clone(),
            elapsed_secs: self.elapsed_secs(),
        }
    }
}

/// What a `create` / `add` / `update` run did.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RunReport {
    pub code: i32,
    pub stages: Vec<StageResult>,
    pub skipped: Vec<SkippedMod>,
    pub elapsed_secs: f64,
}

impl RunReport {
    pub fn early(code: i32) -> Self {
        Self {
            code,
            stages: vec![],
            skipped: vec![],
            elapsed_secs: 0.0,
        }
    }
}

// ------------------------------------------------------------------------- paths

/// The instance-wide folders. `downloads_dir` is set when the archive store is not
/// `<out>/downloads`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub out: PathBuf,
    pub downloads_dir: Option<PathBuf>,
}

impl Paths {
    pub fn new(out: impl Into<PathBuf>) -> Self {
        Self {
            out: out.into(),
            downloads_dir: None,
        }
    }

    /// Paths for an existing instance, honouring the ledger's `downloads_dir`.
    pub fn for_instance(out: &Path) -> Self {
        let out = std::path::absolute(expand_user(out)).unwrap_or_else(|_| out.to_path_buf());
        let downloads = ledger::downloads_dir(&out);
        let default = out.join(ledger::DEFAULT_DOWNLOADS_NAME);
        let downloads_dir = (!same_path(&downloads, &default)).then_some(downloads);
        Self { out, downloads_dir }
    }

    pub fn stage(&self) -> PathBuf {
        self.out.join("c2mo2")
    }

    pub fn collections(&self) -> PathBuf {
        self.stage().join("collections")
    }

    pub fn downloads(&self) -> PathBuf {
        self.downloads_dir.clone().unwrap_or_else(|| self.out.join(ledger::DEFAULT_DOWNLOADS_NAME))
    }

    pub fn mods(&self) -> PathBuf {
        self.out.join("mods")
    }

    pub fn profile_report(&self) -> PathBuf {
        self.stage().join("profile-report.json")
    }

    pub fn build_meta(&self) -> PathBuf {
        self.out.join(BUILD_META)
    }
}

/// `~` expansion for user-typed paths.
pub fn expand_user(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    if s == "~" {
        if let Some(h) = dirs::home_dir() {
            return h;
        }
    }
    p.to_path_buf()
}

/// One layer's stage JSON, namespaced by `<slug>-<revision>`.
#[derive(Debug, Clone)]
pub struct LayerPaths {
    pub paths: Paths,
    pub slug: String,
    pub revision: i64,
}

impl LayerPaths {
    pub fn new(paths: &Paths, slug: &str, revision: i64) -> Self {
        Self {
            paths: paths.clone(),
            slug: slug.into(),
            revision,
        }
    }

    pub fn prefix(&self) -> String {
        format!("{}-{}", self.slug, self.revision)
    }

    fn stage_file(&self, key: &str) -> PathBuf {
        self.paths.stage().join(format!("{}.{key}.json", self.prefix()))
    }

    pub fn downloads_json(&self) -> PathBuf {
        self.stage_file("downloads")
    }

    pub fn inspect_json(&self) -> PathBuf {
        self.stage_file("inspect")
    }

    pub fn install_json(&self) -> PathBuf {
        self.stage_file("install")
    }

    pub fn optional_mods_json(&self) -> PathBuf {
        self.stage_file("optional-mods")
    }

    /// The layer's Nexus categories: what install writes into each meta.ini.
    pub fn categories_json(&self) -> PathBuf {
        self.stage_file("categories")
    }

    /// The stage JSON as instance-relative paths, for the ledger.
    pub fn ledger_files(&self) -> BTreeMap<String, String> {
        STAGE_FILES
            .iter()
            .map(|(key, _)| (key.to_string(), relative_posix(&self.stage_file(key), &self.paths.out)))
            .collect()
    }
}

/// `path` relative to `base` with forward slashes, or the absolute path when it is not
/// under `base`.
pub fn relative_posix(path: &Path, base: &Path) -> String {
    let p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let b = std::path::absolute(base).unwrap_or_else(|_| base.to_path_buf());
    let rel = p.strip_prefix(&b).map(Path::to_path_buf).unwrap_or(p);
    rel.to_string_lossy().replace('\\', "/")
}

/// A stage JSON file as a loose object, or `None` when missing or unreadable.
pub fn read_json_obj(path: &Path) -> Option<serde_json::Map<String, Value>> {
    let bytes = fs::read(path).ok()?;
    match serde_json::from_slice(&bytes).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn str_of<'a>(m: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    m.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn same(a: Option<&str>, b: &Path) -> bool {
    a.is_some_and(|a| same_path(Path::new(a), b))
}

fn entries_of(m: &serde_json::Map<String, Value>) -> &[Value] {
    match m.get("entries") {
        Some(Value::Array(a)) => a,
        _ => &[],
    }
}

/// Move a pre-layering instance's stage JSON onto its base layer's names.
pub fn migrate_instance(paths: &Paths, led: &mut Ledger, rep: &dyn Reporter) -> Vec<String> {
    let Some(base) = led.data.layers.first().cloned() else { return vec![] };
    let lp = LayerPaths::new(paths, &base.slug, base.revision);
    let mut moved = Vec::new();
    for (key, legacy_name) in STAGE_FILES {
        let legacy = paths.stage().join(legacy_name);
        let current = lp.stage_file(key);
        if legacy.exists() && !current.exists() && fs::rename(&legacy, &current).is_ok() {
            moved.push(format!("{legacy_name} -> {}", current.file_name().unwrap_or_default().to_string_lossy()));
        }
    }
    if !moved.is_empty() {
        if let Some(mut data) = read_json_obj(&lp.inspect_json()) {
            if str_of(&data, "downloads_json").is_some() {
                let abs = std::path::absolute(lp.downloads_json()).unwrap_or_else(|_| lp.downloads_json());
                data.insert("downloads_json".into(), Value::String(abs.to_string_lossy().into_owned()));
                let _ = crate::util::write_json(&lp.inspect_json(), &Value::Object(data));
            }
        }
        rep.log(&format!("migrated pre-layering stage files: {}", moved.join(", ")));
    }
    if let Some(l) = led.data.layers.first_mut() {
        if l.files.is_empty() {
            l.files = lp.ledger_files();
        }
    }
    moved
}

/// Rename a pre-`collections2mo2` (`c2wj`) instance's files onto their current names.
/// Idempotent and never clobbers a current file; safe to call on every open.
pub fn migrate_legacy_instance(paths: &Paths, rep: &dyn Reporter) -> Vec<String> {
    let mut renamed = Vec::new();
    let mut rename = |legacy: PathBuf, current: PathBuf| {
        if legacy.exists() && !current.exists() && fs::rename(&legacy, &current).is_ok() {
            let (a, b) = (
                legacy.file_name().unwrap_or_default().to_string_lossy(),
                current.file_name().unwrap_or_default().to_string_lossy(),
            );
            rep.log(&format!("migrated legacy name: {a} -> {b}"));
            renamed.push(format!("{a} -> {b}"));
        }
    };
    rename(paths.out.join(ledger::LEGACY_LEDGER_NAME), paths.out.join(ledger::LEDGER_NAME));
    rename(paths.out.join(LEGACY_STAGE_DIR_NAME), paths.stage());
    rename(paths.out.join(LEGACY_BUILD_META_NAME), paths.build_meta());
    renamed.extend(migrate_legacy_display_mod(paths, rep));
    renamed
}

fn migrate_legacy_display_mod(paths: &Paths, rep: &dyn Reporter) -> Vec<String> {
    let (old, new) = (profile::LEGACY_DISPLAY_OVERRIDE_MOD_NAME, profile::DISPLAY_OVERRIDE_MOD_NAME);
    if !paths.out.join(ledger::LEDGER_NAME).exists() {
        return vec![];
    }
    let mut led = Ledger::load(&paths.out);
    let ours = led.data.mods.get(old).and_then(|r| r.extra.get("generated_by")).and_then(Value::as_str) == Some(profile::LEGACY_DISPLAY_OVERRIDE_MARKER);
    if !ours || led.data.mods.contains_key(new) {
        return vec![];
    }
    let (old_dir, new_dir) = (paths.mods().join(old), paths.mods().join(new));
    if old_dir.is_dir() && !new_dir.exists() {
        let _ = fs::rename(&old_dir, &new_dir);
    }
    let meta = new_dir.join("meta.ini");
    if let Ok(text) = fs::read_to_string(&meta) {
        if text.contains(profile::LEGACY_DISPLAY_OVERRIDE_MARKER) {
            let text = text
                .replace("Generated by c2wj (", "Generated by c2mo2 (")
                .replace(profile::LEGACY_DISPLAY_OVERRIDE_MARKER, profile::DISPLAY_OVERRIDE_MARKER);
            let _ = fs::write(&meta, text);
        }
    }
    let mut record = led.data.mods.remove(old).expect("checked");
    record
        .extra
        .insert("generated_by".into(), Value::String(profile::DISPLAY_OVERRIDE_MARKER.into()));
    led.data.mods.insert(new.into(), record);
    let _ = led.save();

    if let Ok(rd) = fs::read_dir(paths.out.join("profiles")) {
        for dir in rd.filter_map(|e| e.ok()) {
            let modlist = dir.path().join("modlist.txt");
            let Ok(text) = fs::read_to_string(&modlist) else { continue };
            let mut changed = false;
            let rewritten: String = text
                .split_inclusive('\n')
                .map(|line| {
                    let body = line.trim_end_matches(['\r', '\n']);
                    let ending = &line[body.len()..];
                    match body.chars().next() {
                        Some(m @ ('+' | '-' | '*')) if &body[1..] == old => {
                            changed = true;
                            format!("{m}{new}{ending}")
                        }
                        _ => line.to_string(),
                    }
                })
                .collect();
            if changed {
                let _ = fs::write(&modlist, rewritten);
            }
        }
    }
    rep.log(&format!("migrated legacy name: mod '{old}' -> '{new}'"));
    vec![format!("{old} -> {new}")]
}

// ------------------------------------------------------------- reuse downloads

/// Hardlink (same volume) or copy archives and `.meta` sidecars into `dest_dir`, in
/// parallel. Returns `(linked, copied, already_present)`.
pub fn reuse_downloads(src_dir: &Path, dest_dir: &Path, rep: &dyn Reporter) -> Result<(usize, usize, usize)> {
    fs::create_dir_all(dest_dir)?;
    let mut candidates: Vec<PathBuf> = fs::read_dir(src_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            p.is_file() && !n.ends_with(".json") && !n.ends_with(".part") && !n.ends_with(".md5mismatch")
        })
        .collect();
    candidates.sort();
    let total = candidates.len();
    rep.stage("reuse-downloads", Some(total));
    let (linked, copied, present, done) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    candidates.par_iter().try_for_each(|src| -> Result<()> {
        let name = src.file_name().unwrap_or_default();
        let dest = dest_dir.join(name);
        if dest.exists() {
            present.fetch_add(1, Ordering::Relaxed);
        } else if fs::hard_link(src, &dest).is_ok() {
            linked.fetch_add(1, Ordering::Relaxed);
        } else {
            // Different volume, or no hardlinks on this filesystem.
            fs::copy(src, &dest)?;
            copied.fetch_add(1, Ordering::Relaxed);
        }
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        rep.progress(n, Some(total), &name.to_string_lossy(), None);
        Ok(())
    })?;
    let (l, c, p) = (linked.into_inner(), copied.into_inner(), present.into_inner());
    rep.done(
        "reuse-downloads",
        &format!("{l} hardlinked, {c} copied, {p} already present, from {}", src_dir.display()),
    );
    Ok((l, c, p))
}

// --------------------------------------------------------- consistency checks

pub fn downloads_are_current(lp: &LayerPaths, manifest_path: &Path, mod_count: usize) -> bool {
    let Some(data) = read_json_obj(&lp.downloads_json()) else { return false };
    if !same(str_of(&data, "manifest"), manifest_path) {
        return false;
    }
    let entries = entries_of(&data);
    if entries.len() != mod_count {
        return false;
    }
    let downloads = lp.paths.downloads();
    entries.iter().all(|e| {
        let status = e.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "unsupported" {
            // Recorded by a version that could not handle this source; run again.
            let st = e.get("source_type").and_then(Value::as_str).unwrap_or("");
            return !SUPPORTED_SOURCE_TYPES.contains(&st);
        }
        // A manual download still missing: run again, which looks for it and asks.
        if status != "ok" && status != "skipped" {
            return false;
        }
        let Some(path) = e.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return false;
        };
        // Archives fetched into another folder (`--downloads-dir` changed): run again.
        Path::new(path).exists() && is_within(path, &downloads.to_string_lossy())
    })
}

pub fn inspect_is_current(lp: &LayerPaths) -> bool {
    let (Some(downloads), Some(data)) = (read_json_obj(&lp.downloads_json()), read_json_obj(&lp.inspect_json())) else {
        return false;
    };
    if !same(str_of(&data, "downloads_json"), &lp.downloads_json()) {
        return false;
    }
    let expected = entries_of(&downloads)
        .iter()
        .filter(|e| matches!(e.get("status").and_then(Value::as_str), Some("ok" | "skipped")))
        .count();
    expected > 0 && entries_of(&data).len() == expected
}

pub fn install_is_current(lp: &LayerPaths, manifest_path: &Path) -> bool {
    let (Some(inspected), Some(data)) = (read_json_obj(&lp.inspect_json()), read_json_obj(&lp.install_json())) else {
        return false;
    };
    if !same(str_of(&data, "manifest"), manifest_path) || !same(str_of(&data, "mods_dir"), &lp.paths.mods()) {
        return false;
    }
    let entries = entries_of(&data);
    if entries.is_empty() || entries.len() != entries_of(&inspected).len() {
        return false;
    }
    let mods = lp.paths.mods();
    entries
        .iter()
        .all(|e| mods.join(e.get("folder").and_then(Value::as_str).unwrap_or("")).is_dir())
}

/// True when the rendered profile describes exactly the layers the ledger has now.
pub fn profile_is_current(paths: &Paths, led: &Ledger) -> bool {
    let Some(data) = read_json_obj(&paths.profile_report()) else { return false };
    if !same(str_of(&data, "mo2_dir"), &paths.out) {
        return false;
    }
    let rendered: Vec<(String, String)> = match data.get("layers") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|r| {
                let slug = r.get("slug").and_then(Value::as_str).unwrap_or("").to_string();
                let rev = r
                    .get("revision")
                    .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                    .unwrap_or_default();
                (slug, rev)
            })
            .collect(),
        _ => vec![],
    };
    let wanted: Vec<(String, String)> = led.data.layers.iter().map(|l| (l.slug.clone(), l.revision.to_string())).collect();
    if wanted.is_empty() || rendered != wanted {
        return false;
    }
    let profile_dir = paths.out.join("profiles").join(str_of(&data, "profile").unwrap_or(""));
    profile_dir.join("modlist.txt").exists() && paths.out.join("ModOrganizer.ini").exists()
}

pub fn build_is_current(paths: &Paths, opts: &CreateOptions) -> bool {
    let Some(data) = read_json_obj(&paths.build_meta()) else { return false };
    if !paths.out.join("ModOrganizer.exe").exists() || !paths.out.join("portable.txt").exists() {
        return false;
    }
    if str_of(&data, "mo2_version") != Some(opts.mo2_version.as_str()) || str_of(&data, "rootbuilder_version") != Some(opts.rootbuilder_version.as_str()) {
        return false;
    }
    if !same(str_of(&data, "game_path_source"), &opts.game_path) {
        return false;
    }
    match str_of(&data, "stock_game_dir") {
        Some(stock) => opts.stock_game && Path::new(stock).is_dir(),
        None => !opts.stock_game,
    }
}

fn name_of(e: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| e.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or("?")
        .to_string()
}

/// `(unavailable, mismatched)` from a downloads.json.
/// Archives a download run ended without, by kind.
#[derive(Debug, Default)]
pub struct DownloadFailures {
    /// `(name, reason)`: could not be fetched (deleted on Nexus, network), or a manual
    /// download nobody could be asked for.
    pub unavailable: Vec<(String, String)>,
    pub mismatched: Vec<String>,
    /// `(name, reason)`: manual downloads the user chose to skip when asked.
    pub declined: Vec<(String, String)>,
}

impl DownloadFailures {
    pub fn count(&self) -> usize {
        self.unavailable.len() + self.mismatched.len() + self.declined.len()
    }

    /// Whether the run may go on without these archives. A deleted file can never be
    /// downloaded, so `--allow-missing` goes on without it; an md5 mismatch needs
    /// `--skip-errors`; a manual download the user skipped was their own choice. A failed
    /// run with nothing recognisable to blame never goes on.
    pub fn allowed(&self, allow_missing: bool, skip_errors: bool) -> bool {
        self.count() > 0 && (self.unavailable.is_empty() || allow_missing || skip_errors) && (self.mismatched.is_empty() || skip_errors)
    }

    /// Every failure as `(name, reason)`.
    pub fn all(&self) -> Vec<(String, String)> {
        let mut out = self.unavailable.clone();
        out.extend(self.mismatched.iter().map(|n| (n.clone(), MD5_MISMATCH_REASON.to_string())));
        out.extend(self.declined.iter().cloned());
        out
    }
}

pub fn download_failures(downloads_json: &Path) -> DownloadFailures {
    let data = read_json_obj(downloads_json).unwrap_or_default();
    let mut f = DownloadFailures::default();
    for e in entries_of(&data) {
        let name = name_of(e, &["name", "file_name", "tag"]);
        let reason = |fallback: &str| e.get("error").and_then(Value::as_str).unwrap_or(fallback).to_string();
        match e.get("status").and_then(Value::as_str) {
            Some("error") => f.unavailable.push((name, reason("download failed"))),
            Some("md5_mismatch") => f.mismatched.push(name),
            Some("manual") if e.get("user_skipped").and_then(Value::as_bool).unwrap_or(false) => {
                f.declined.push((name, reason("manual download skipped")));
            }
            Some("manual") => f.unavailable.push((name, reason("manual download not provided"))),
            _ => {}
        }
    }
    f
}

/// `(mod name, error)` for archives inspect could not list.
pub fn inspect_failures(inspect_json: &Path) -> Vec<(String, String)> {
    let data = read_json_obj(inspect_json).unwrap_or_default();
    match data.get("failures") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|f| {
                (
                    name_of(f, &["name", "file_name"]),
                    f.get("error").and_then(Value::as_str).unwrap_or("could not be listed").to_string(),
                )
            })
            .collect(),
        _ => vec![],
    }
}

/// `(mod name, error)` for install.json entries whose install failed.
pub fn install_failures(install_json: &Path) -> Vec<(String, String)> {
    let data = read_json_obj(install_json).unwrap_or_default();
    entries_of(&data)
        .iter()
        .filter(|e| e.get("strategy").and_then(Value::as_str) == Some("failed"))
        .map(|e| {
            let errors: Vec<String> = match e.get("warnings") {
                Some(Value::Array(w)) => w
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| s.starts_with("install failed"))
                    .map(str::to_string)
                    .collect(),
                _ => vec![],
            };
            let reason = if errors.is_empty() { "install failed".to_string() } else { errors.join("; ") };
            (name_of(e, &["name", "folder", "tag"]), reason)
        })
        .collect()
}

fn report_skipped(run: &Run, stage: &str, flag: &str) {
    let items: Vec<&SkippedMod> = run.skipped.iter().filter(|s| s.stage == stage).collect();
    let verb = match stage {
        "download" => "downloaded",
        "inspect" => "listed",
        _ => "installed",
    };
    run.reporter
        .warn(&format!("{} mod(s) could not be {verb}; continuing without them ({flag}):", items.len()));
    for i in items {
        run.reporter.warn(&format!("  {}: {}", i.name, i.reason));
    }
}

// --------------------------------------------------------------------- one layer

/// The per-collection inputs shared by `create` and `add`.
#[derive(Debug, Clone)]
pub struct LayerOptions {
    pub url: String,
    pub revision: Option<i64>,
    pub jobs: usize,
    pub reuse_downloads: Option<PathBuf>,
    pub choices_overrides: Option<PathBuf>,
    pub allow_missing: bool,
    pub skip_errors: bool,
    pub optional: OptionalPolicy,
    /// Also look here for files the user downloaded by hand (`--manual-dir`).
    pub manual_dir: Option<PathBuf>,
}

impl LayerOptions {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            revision: None,
            jobs: 4,
            reuse_downloads: None,
            choices_overrides: None,
            allow_missing: false,
            skip_errors: false,
            optional: OptionalPolicy::Ask,
            manual_dir: None,
        }
    }
}

/// Save the choice before downloading so a retry of this revision uses the same set.
fn layer_selection(lp: &LayerPaths, manifest: &Manifest, policy: OptionalPolicy, installed: bool, rep: &dyn Reporter) -> Result<Selection> {
    let path = lp.optional_mods_json();
    if path.exists() {
        let selection = crate::util::read_json(&path)?;
        if !matches!(policy, OptionalPolicy::Ask) {
            rep.log("Using the optional mod choices already recorded for this layer and revision.");
        }
        return Ok(selection);
    }

    // Legacy installs (including partial runs that already wrote mod folders) used all.
    let selection = if installed || lp.install_json().exists() {
        optional_mods::all(&manifest.mods)
    } else {
        optional_mods::select(&manifest.mods, &Selection::new(), policy, rep)?
    };
    crate::util::write_json(&path, &selection).context("saving optional mod choices")?;
    Ok(selection)
}

/// What [`add_layer`] produced.
#[derive(Debug, Clone)]
pub struct LayerContext {
    pub slug: String,
    pub revision: i64,
    pub owner: String,
    pub name: String,
    pub author: String,
    pub domain: String,
    pub game_name: String,
    pub manifest_path: PathBuf,
    pub layer_paths: LayerPaths,
    pub installed: usize,
    pub shared: Vec<String>,
    pub skipped: Vec<SkippedMod>,
    pub missing: Vec<String>,
    pub is_base: bool,
}

/// Fetch, download, inspect and install one collection into an instance. On return
/// the ledger knows which `mods/` folders the layer owns and shares; it is not saved.
/// Returns `None` when a stage failed, with the detail in `run`.
pub fn add_layer(paths: &Paths, opts: &LayerOptions, led: &mut Ledger, client: &NexusClient, game_path: &Path, run: &mut Run) -> Option<LayerContext> {
    let rep = run.reporter;
    // The first layer, or a re-run of it.
    let is_base = match (led.data.layers.first(), CollectionRef::parse(&opts.url)) {
        (None, _) => true,
        (Some(first), Ok(cref)) => first.slug == cref.slug,
        (Some(_), Err(_)) => false,
    };

    // -- fetch
    rep.stage("fetch", None);
    let fetched = (|| -> Result<_> {
        let cref = CollectionRef::parse(&opts.url)?;
        let info = client.revision_info(&cref, opts.revision)?;
        let rev_dir = paths.collections().join(&cref.slug).join(info.revision_number.to_string());
        let had = rev_dir.join("archive").exists()
            && walkdir::WalkDir::new(rev_dir.join("archive"))
                .into_iter()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name() == "collection.json");
        let (info, manifest_path) = fetch_manifest(client, &cref, opts.revision, &paths.collections(), Some(info))?;
        let manifest = load_manifest(&manifest_path)?;
        Ok((cref, info, manifest_path, manifest, had))
    })();
    let (cref, info, manifest_path, manifest, had_manifest) = match fetched {
        Ok(v) => v,
        Err(e) => {
            run.record("fetch", StageStatus::Failed, format!("{e:#}"));
            return None;
        }
    };
    let revision = info.revision_number;
    let owner = ledger::collection_owner(&cref.slug, revision);
    let lp = LayerPaths::new(paths, &cref.slug, revision);
    let domain = manifest.domain().unwrap_or_else(|| info.game.clone());
    let game_name = match mo2_game_name(&domain) {
        Ok(g) => g.to_string(),
        Err(e) => {
            run.record("fetch", StageStatus::Failed, e.to_string());
            return None;
        }
    };
    let mod_count = manifest.mods.len();
    if had_manifest {
        run.record("fetch", StageStatus::Skipped, format!("{} revision {revision} already fetched", cref.slug));
    } else {
        run.record("fetch", StageStatus::Ok, format!("{} revision {revision}, {mod_count} mods", info.name));
        rep.done("fetch", &format!("{} [{domain}] revision {revision} -> {}", info.name, manifest_path.display()));
    }
    report_game_version(&manifest, Some(game_path), Some(&game_name), rep, is_base);

    let selected = match layer_selection(&lp, &manifest, opts.optional, led.layer(&cref.slug, revision).is_some(), rep) {
        Ok(selection) => selection,
        Err(e) => {
            run.record("fetch", StageStatus::Failed, format!("{e:#}"));
            return None;
        }
    };
    let mod_count = manifest
        .mods
        .iter()
        .enumerate()
        .filter(|(i, m)| optional_mods::includes(*i, m, &selected))
        .count();
    rep.log(&format!("{mod_count} mods selected ({} optional)", selected.len()));

    // -- categories (cosmetic, never fatal)
    if !lp.categories_json().exists() {
        categories::prepare_layer(
            client,
            &domain,
            &cref.slug,
            revision,
            Some(&manifest),
            &lp.categories_json(),
            Some(&paths.out),
            rep,
        );
    }

    let mut ctx = LayerContext {
        slug: cref.slug.clone(),
        revision,
        owner: owner.clone(),
        name: if manifest.info.name.is_empty() {
            info.name.clone()
        } else {
            manifest.info.name.clone()
        },
        author: manifest.info.author.clone(),
        domain: domain.clone(),
        game_name: game_name.clone(),
        manifest_path: manifest_path.clone(),
        layer_paths: lp.clone(),
        installed: 0,
        shared: vec![],
        skipped: vec![],
        missing: vec![],
        is_base,
    };

    // -- reuse an existing archive store
    if let Some(reuse) = &opts.reuse_downloads {
        let src = std::path::absolute(expand_user(reuse)).unwrap_or_else(|_| reuse.clone());
        if !src.is_dir() {
            rep.warn(&format!("--reuse-downloads {} is not a directory, ignored", src.display()));
        } else if same_path(&src, &paths.downloads()) {
            rep.warn("--reuse-downloads points at the instance's own downloads folder, ignored");
        } else {
            match reuse_downloads(&src, &paths.downloads(), rep) {
                Ok((l, c, p)) => run.record("reuse-downloads", StageStatus::Ok, format!("{l} linked, {c} copied, {p} kept")),
                Err(e) => rep.warn(&format!("--reuse-downloads: {e:#}")),
            }
        }
    }

    // -- download
    let mut missing = Vec::new();
    if downloads_are_current(&lp, &manifest_path, mod_count) {
        run.record(
            "download",
            StageStatus::Skipped,
            format!("{mod_count} archives present in {}", paths.downloads().display()),
        );
    } else {
        let downloads = paths.downloads();
        let json_path = lp.downloads_json();
        let dopts = DownloadOptions {
            manifest_path: &manifest_path,
            out_dir: &downloads,
            jobs: opts.jobs,
            limit: None,
            include_optional: true,
            selected_optional: Some(&selected),
            json_path: Some(&json_path),
            only_tags: None,
            manual_dir: opts.manual_dir.as_deref(),
        };
        match run_download(client, &dopts, rep) {
            Err(e) => {
                run.record("download", StageStatus::Failed, format!("{e:#}"));
                return None;
            }
            Ok((_, true)) => run.record("download", StageStatus::Ok, ""),
            Ok((_, false)) => {
                let failures = download_failures(&json_path);
                let skip = opts.skip_errors;
                if !failures.allowed(opts.allow_missing, skip) {
                    for (name, reason) in failures.unavailable.iter().filter(|(_, r)| r.starts_with("manual download")) {
                        rep.warn(&format!("{name}: {reason}"));
                    }
                    run.record(
                        "download",
                        StageStatus::Failed,
                        "one or more archives failed, mismatched or need a manual download",
                    );
                    return None;
                }
                for (name, reason) in failures.all() {
                    run.skip(&name, "download", &reason);
                }
                let flag = if failures.unavailable.is_empty() && failures.mismatched.is_empty() {
                    "skipped when asked"
                } else if skip {
                    "--skip-errors"
                } else {
                    "--allow-missing"
                };
                report_skipped(run, "download", flag);
                run.record("download", StageStatus::Warned, format!("{} archive(s) skipped", failures.count()));
                missing = failures.all().into_iter().map(|(n, _)| n).collect();
            }
        }
    }

    // -- inspect
    if inspect_is_current(&lp) {
        run.record("inspect", StageStatus::Skipped, lp.inspect_json().to_string_lossy());
    } else {
        match run_inspect(&lp.downloads_json(), Some(&lp.inspect_json()), opts.jobs, rep) {
            Err(e) => {
                run.record("inspect", StageStatus::Failed, format!("{e:#}"));
                return None;
            }
            Ok((_, 0)) => run.record("inspect", StageStatus::Ok, ""),
            Ok(_) => {
                let failures = inspect_failures(&lp.inspect_json());
                if !opts.skip_errors || failures.is_empty() {
                    run.record("inspect", StageStatus::Failed, "one or more archives could not be listed");
                    return None;
                }
                for (name, error) in &failures {
                    run.skip(name, "inspect", error);
                }
                report_skipped(run, "inspect", "--skip-errors");
                run.record("inspect", StageStatus::Warned, format!("{} archive(s) skipped", failures.len()));
            }
        }
    }

    // -- install. A folder name another layer already holds is shared when it is the
    // same archive and gets a ` ~<slug>` folder of its own when it is not.
    let taken: HashMap<String, String> = led.data.mods.iter().map(|(f, r)| (f.clone(), r.md5.clone())).collect();
    if install_is_current(&lp, &manifest_path) {
        run.record(
            "install",
            StageStatus::Skipped,
            format!("mods/ matches {}", lp.install_json().file_name().unwrap_or_default().to_string_lossy()),
        );
    } else {
        let iopts = InstallOptions {
            inspect_json: lp.inspect_json(),
            manifest: Some(manifest_path.clone()),
            mods_dir: Some(paths.mods()),
            only: None,
            only_tags: None,
            game_path: Some(game_path.to_path_buf()),
            jobs: opts.jobs,
            force: false,
            out: Some(lp.install_json()),
            owner: Some(owner.clone()),
            categories_json: Some(lp.categories_json()),
            choices_overrides: opts.choices_overrides.clone(),
            taken_folders: Some(taken),
            folder_suffix: if is_base { String::new() } else { cref.slug.clone() },
        };
        match run_install(&iopts, rep) {
            Err(e) => {
                run.record("install", StageStatus::Failed, format!("{e:#}"));
                return None;
            }
            Ok((_, _, 0)) => run.record("install", StageStatus::Ok, ""),
            Ok(_) => {
                let failures = install_failures(&lp.install_json());
                if !opts.skip_errors || failures.is_empty() {
                    run.record("install", StageStatus::Failed, "one or more mods failed to install");
                    return None;
                }
                // The entry stays in install.json as `failed` so `install --only X
                // --force` can retry it; ledger and profile leave it out.
                for (name, error) in &failures {
                    run.skip(name, "install", error);
                }
                report_skipped(run, "install", "--skip-errors");
                run.record("install", StageStatus::Warned, format!("{} mod(s) skipped", failures.len()));
            }
        }
    }

    // -- ownership
    ctx.missing = missing;
    ctx.skipped = run.skipped.clone();
    let install: crate::installer::InstallFile = crate::util::read_json(&lp.install_json()).unwrap_or_default();
    for entry in install.entries.iter().filter(|e| !e.folder.is_empty() && !e.failed()) {
        let folder = &entry.folder;
        let record = led.data.mods.get(folder).cloned();
        let owners = if record.is_some() { led.owners_of(folder) } else { vec![] };
        if record.is_some() && owners.contains(&owner) && owners.len() > 1 {
            // Already shared and this is a re-run: leave the record as it is.
            ctx.shared.push(folder.clone());
            ctx.installed += 1;
            continue;
        }
        if let Some(rec) = &record {
            if !owners.contains(&owner) {
                if rec.md5 == entry.md5 {
                    // Same archive, same name: one folder, two owners.
                    led.add_mod_owner(folder, &owner);
                    ctx.shared.push(folder.clone());
                    ctx.installed += 1;
                    continue;
                }
                rep.warn(&format!(
                    "mods/{folder} already belongs to {} with a different archive; {owner} is taking it over",
                    owners.join(", ")
                ));
            }
        }
        led.set_mod_owner(folder, &owner, &entry.tag, &entry.md5, &entry.install_mode, &entry.strategy, &entry.plugins);
        ctx.installed += 1;
    }
    // A shared folder belongs to every layer that pinned it; say so in MO2's view.
    for folder in &ctx.shared {
        stamp_owner(&paths.mods().join(folder), &led.owners_of(folder).join(", "));
    }
    led.normalise_owner_order();
    let (profile, separators) = led
        .layer(&cref.slug, revision)
        .map(|l| (l.profile.clone(), l.separators.clone()))
        .unwrap_or_default();
    led.register_layer(
        &cref.slug,
        revision,
        &ctx.name,
        &ctx.author,
        &profile,
        &separators,
        &relative_posix(&manifest_path, &paths.out),
        lp.ledger_files(),
    );
    led.set_layer_skipped(&cref.slug, revision, ctx.skipped.clone());
    Some(ctx)
}

/// Render the instance profile from every layer in `led`.
#[allow(clippy::too_many_arguments)]
pub fn render_profile(
    paths: &Paths,
    led: &mut Ledger,
    rep: &dyn Reporter,
    game_path: Option<&str>,
    mo2_version: &str,
    resolution: &str,
    vsync: &str,
    window: &str,
) -> Result<Value> {
    let opts = RenderOptions {
        game_path: game_path.map(str::to_string),
        mo2_version: mo2_version.into(),
        resolution: resolution.into(),
        vsync: vsync.into(),
        window: window.into(),
        report_out: Some(paths.profile_report()),
        ..Default::default()
    };
    profile::render_instance(&paths.out, led, &opts, rep)
}

// ------------------------------------------------------------------- the command

/// Options for [`run_create`].
#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub layer: LayerOptions,
    pub out: PathBuf,
    pub game_path: PathBuf,
    pub stock_game: bool,
    pub downloads_dir: Option<PathBuf>,
    pub resolution: String,
    pub vsync: String,
    pub window: String,
    pub mo2_version: String,
    pub rootbuilder_version: String,
    pub tools: Vec<String>,
}

impl CreateOptions {
    pub fn new(url: impl Into<String>, out: impl Into<PathBuf>, game_path: impl Into<PathBuf>) -> Self {
        Self {
            layer: LayerOptions::new(url),
            out: out.into(),
            game_path: game_path.into(),
            stock_game: false,
            downloads_dir: None,
            resolution: "keep".into(),
            vsync: "keep".into(),
            window: "keep".into(),
            mo2_version: build::DEFAULT_MO2_VERSION.into(),
            rootbuilder_version: build::DEFAULT_ROOTBUILDER_VERSION.into(),
            tools: vec![],
        }
    }
}

/// Collection URL to runnable instance. Returns the run report (code 0 on success,
/// 1 when a stage failed, 2 for bad input or no sign-in).
pub fn run_create(opts: &CreateOptions, rep: &dyn Reporter) -> RunReport {
    let mut run = Run::new(rep);
    let mut paths = Paths::for_instance(&opts.out);
    let game_path = std::path::absolute(expand_user(&opts.game_path)).unwrap_or_else(|_| opts.game_path.clone());
    if !game_path.is_dir() {
        rep.warn(&format!("--game-path {} is not a directory", game_path.display()));
        return RunReport::early(2);
    }
    if let Some(requested) = &opts.downloads_dir {
        let wanted = std::path::absolute(expand_user(requested)).unwrap_or_else(|_| requested.clone());
        if !same_path(&wanted, &paths.downloads()) && paths.collections().is_dir() {
            rep.warn(&format!(
                "{} kept its downloads in {}; switching to {}. Archives still in the old folder are downloaded again unless you also pass --reuse-downloads {}",
                paths.out.display(),
                paths.downloads().display(),
                wanted.display(),
                paths.downloads().display()
            ));
        }
        let default = paths.out.join(ledger::DEFAULT_DOWNLOADS_NAME);
        paths.downloads_dir = (!same_path(&wanted, &default)).then_some(wanted);
    } else if paths.downloads_dir.is_some() {
        rep.log(&format!("downloads: {} (recorded in the instance ledger)", paths.downloads().display()));
    }
    for w in instance_path_warnings(&paths.out, Some(&game_path)) {
        rep.warn(&format!("{}: {w}", paths.out.display()));
    }
    if paths.downloads_dir.is_some() {
        for w in downloads_path_warnings(&paths.downloads(), Some(&paths.out), Some(&game_path)) {
            rep.warn(&format!("{}: {w}", paths.downloads().display()));
        }
    }
    let Some(auth) = auth::default_api_key() else {
        rep.warn(NOT_SIGNED_IN);
        return RunReport::early(2);
    };
    let client = NexusClient::new(Some(auth));

    // Before any of our own folders exist, or the legacy `c2wj/` rename would skip.
    migrate_legacy_instance(&paths, rep);
    for dir in [paths.stage(), paths.downloads(), paths.mods()] {
        if let Err(e) = fs::create_dir_all(&dir) {
            rep.warn(&format!("cannot create {}: {e}", dir.display()));
            return RunReport::early(2);
        }
    }

    let mut led = Ledger::load(&paths.out);
    if paths.downloads_dir.is_some() || led.data.downloads_dir.is_some() {
        // Record the archive store before the first download lands in it.
        led.set_downloads_dir(Some(&paths.downloads()));
        let _ = led.save();
    }
    migrate_instance(&paths, &mut led, rep);
    if let (Some(base), Ok(cref)) = (led.data.layers.first(), CollectionRef::parse(&opts.layer.url)) {
        if base.slug != cref.slug {
            rep.warn(&format!(
                "{} was created from {}; `c2mo2 add` is the command for layering another collection on top of it",
                paths.out.display(),
                base.slug
            ));
        }
    }

    let Some(ctx) = add_layer(&paths, &opts.layer, &mut led, &client, &game_path, &mut run) else {
        return run.finish(&paths.out, "create", None);
    };
    let stock_dir = || read_json_obj(&paths.build_meta()).and_then(|m| str_of(&m, "stock_game_dir").map(str::to_string));
    led.set_game(
        Some(&ctx.domain),
        Some(&ctx.game_name),
        Some(&game_path.to_string_lossy()),
        stock_dir().as_deref(),
    );
    led.set_mo2(Some(&opts.mo2_version), Some(&opts.rootbuilder_version));
    if let Err(e) = led.save() {
        run.record("ledger", StageStatus::Failed, format!("{e:#}"));
        return run.finish(&paths.out, "create", None);
    }

    // -- profile
    if run.cancelled_before("profile") {
        return run.finish(&paths.out, "create", None);
    }
    let profile_skipped = profile_is_current(&paths, &led);
    if profile_skipped {
        run.record("profile", StageStatus::Skipped, paths.profile_report().to_string_lossy());
    } else {
        let gp = game_path.to_string_lossy().into_owned();
        match render_profile(&paths, &mut led, rep, Some(&gp), &opts.mo2_version, &opts.resolution, &opts.vsync, &opts.window) {
            Ok(_) => run.record("profile", StageStatus::Ok, ""),
            Err(e) => {
                run.record("profile", StageStatus::Failed, format!("{e:#}"));
                return run.finish(&paths.out, "create", None);
            }
        }
    }

    // -- build. A new profile writes the source game folder as gamePath, so build
    // has to run to re-point it at the Stock Game copy.
    if profile_skipped
        && build_is_current(
            &paths,
            &CreateOptions {
                game_path: game_path.clone(),
                ..opts.clone()
            },
        )
    {
        run.record("build", StageStatus::Skipped, "MO2, Root Builder and ModOrganizer.ini in place");
    } else {
        if run.cancelled_before("build") {
            return run.finish(&paths.out, "create", None);
        }
        let mut b = BuildOptions::new(paths.out.clone());
        b.game_path = Some(game_path.clone());
        b.mo2_version = opts.mo2_version.clone();
        b.rootbuilder_version = opts.rootbuilder_version.clone();
        b.stock_game = opts.stock_game;
        if let Err(e) = run_build(&b, rep) {
            run.record("build", StageStatus::Failed, format!("MO2 / Root Builder installation failed: {e:#}"));
            return run.finish(&paths.out, "create", None);
        }
        run.record("build", StageStatus::Ok, "");
    }

    // -- ledger
    rep.stage("ledger", None);
    let stock = stock_dir();
    led.set_game(None, None, None, stock.as_deref());
    let _ = led.save();
    let on_disk = led.scan_mods_dir(Some(&paths.mods()));
    let owned = led.mods_owned_by(&ctx.owner, false).len();
    let user_mods: Vec<&String> = on_disk.iter().filter(|(_, o)| o.as_slice() == [ledger::USER_OWNER]).map(|(f, _)| f).collect();
    let mut detail = format!("{owned} mods owned by {}", ctx.owner);
    if !user_mods.is_empty() {
        detail.push_str(&format!(", {} user mod(s)", user_mods.len()));
    }
    rep.done("ledger", &format!("{detail} -> {}", led.path.display()));
    run.record("ledger", StageStatus::Ok, detail);
    if !user_mods.is_empty() {
        rep.log("mods not owned by any layer (treated as user mods):");
        for f in user_mods.iter().take(20) {
            rep.log(&format!("  {f}"));
        }
        if user_mods.len() > 20 {
            rep.log(&format!("  ... +{} more", user_mods.len() - 20));
        }
    }

    // -- tools (after the ledger save: tools install writes the ledger itself)
    let mut ids: Vec<String> = Vec::new();
    for id in &opts.tools {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    if !ids.is_empty() && !run.cancelled_before("tools") {
        install_tools_stage(&paths, &ids, &mut run);
    }
    run.finish(&paths.out, "create", Some(on_disk.len()))
}

/// Install catalogue tools as the pipeline's last stage. A failed tool fails the stage,
/// but the instance itself is complete and launchable.
pub fn install_tools_stage(paths: &Paths, tool_ids: &[String], run: &mut Run) -> bool {
    let rep = run.reporter;
    rep.stage("tools", Some(tool_ids.len()));
    match crate::tools::install_tools(&paths.out, tool_ids, false, rep) {
        Ok(true) => {
            run.record("tools", StageStatus::Ok, tool_ids.join(", "));
            rep.done("tools", &format!("installed {}", tool_ids.join(", ")));
            true
        }
        Ok(false) => {
            run.record("tools", StageStatus::Failed, "one or more tools did not install; see the log above");
            false
        }
        Err(e) => {
            run.record("tools", StageStatus::Failed, format!("{e:#}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporter::{Bytes, NullReporter};

    #[test]
    fn a_manual_download_the_user_skipped_does_not_need_a_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let json = tmp.path().join("downloads.json");
        crate::util::write_json(
            &json,
            &serde_json::json!({"entries": [
                {"name": "A", "status": "manual", "user_skipped": true, "error": "manual download skipped; get it from x"},
                {"name": "B", "status": "ok"}
            ]}),
        )
        .unwrap();
        let f = download_failures(&json);
        assert_eq!(f.declined.len(), 1);
        assert!(f.allowed(false, false));
        crate::util::write_json(
            &json,
            &serde_json::json!({"entries": [
                {"name": "A", "status": "manual", "user_skipped": true},
                {"name": "C", "status": "md5_mismatch"}
            ]}),
        )
        .unwrap();
        let f = download_failures(&json);
        assert!(!f.allowed(true, false));
        assert!(f.allowed(true, true));
        assert_eq!(f.all().len(), 2);
        // Nothing recognisable to blame: never go on.
        assert!(!DownloadFailures::default().allowed(true, true));
    }

    struct Cancelled;
    impl Reporter for Cancelled {
        fn stage(&self, _: &str, _: Option<usize>) {}
        fn progress(&self, _: usize, _: Option<usize>, _: &str, _: Option<Bytes>) {}
        fn log(&self, _: &str) {}
        fn warn(&self, _: &str) {}
        fn done(&self, _: &str, _: &str) {}
        fn cancelled(&self) -> bool {
            true
        }
    }

    #[test]
    fn cancel_is_recorded_as_a_failed_stage() {
        let mut run = Run::new(&NullReporter);
        assert!(!run.cancelled_before("profile"));
        assert!(!run.failed());
        let mut run = Run::new(&Cancelled);
        assert!(run.cancelled_before("profile"));
        assert!(run.failed());
        assert_eq!(run.stages[0].detail, "cancelled");
    }

    #[test]
    fn within() {
        assert!(is_within("D:\\Games\\Skyrim\\x", "d:/games/skyrim"));
        assert!(is_within("D:/Games/Skyrim", "D:\\Games\\Skyrim\\"));
        assert!(!is_within("D:/Games/SkyrimX", "D:/Games/Skyrim"));
        assert!(!is_within("D:/x", ""));
    }

    #[test]
    fn path_warnings() {
        let w = instance_path_warnings(Path::new("C:\\Program Files\\Steam\\steamapps\\common\\x"), None);
        assert!(w.iter().any(|s| s.contains("Program Files")));
        assert!(w.iter().any(|s| s.contains("steamapps")));
        assert!(instance_path_warnings(Path::new("D:\\Skyrim"), None).is_empty());
        let d = downloads_path_warnings(Path::new("D:/S/mods/dl"), Some(Path::new("D:/S")), None);
        assert!(d.iter().any(|s| s.contains("mods/")));
    }

    #[test]
    fn retry_keeps_the_revision_selection() {
        use crate::manifest::Mod;

        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::new(temp.path());
        let manifest = Manifest {
            mods: vec![Mod {
                optional: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let layer = LayerPaths::new(&paths, "abc", 1);
        let selected = layer_selection(&layer, &manifest, OptionalPolicy::Ask, false, &NullReporter).unwrap();
        assert!(selected.is_empty());
        assert_eq!(layer_selection(&layer, &manifest, OptionalPolicy::All, false, &NullReporter).unwrap(), selected);

        let legacy_layer = LayerPaths::new(&paths, "legacy", 1);
        assert_eq!(
            layer_selection(&legacy_layer, &manifest, OptionalPolicy::Ask, true, &NullReporter).unwrap(),
            Selection::from([0])
        );
    }

    #[test]
    fn layer_files_relative() {
        let paths = Paths::new("/inst");
        let lp = LayerPaths::new(&paths, "abc", 3);
        let files = lp.ledger_files();
        assert_eq!(files["install"], "c2mo2/abc-3.install.json");
        assert_eq!(files["optional-mods"], "c2mo2/abc-3.optional-mods.json");
        assert_eq!(files.len(), 5);
    }
}
