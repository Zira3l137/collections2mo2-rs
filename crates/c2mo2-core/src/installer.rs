//! Build an MO2 `mods/` tree from the downloaded archives.
//!
//! For every archive in `inspect.json` exactly one strategy is picked and recorded:
//!
//! * `replicate` -- the manifest lists the exact file set (`mod.hashes`), MD5-checked.
//! * `fomod-choices` / `fomod-overrides` / `fomod-defaults` -- replay the curator's
//!   recorded wizard answers, answers from `--choices-overrides`, or the defaults.
//! * `data` / `data_wrapped` / `single_folder` / `root` / `as_is` / `override_json` --
//!   a plain archive normalised by [`crate::layout`].
//! * `existing` -- the folder was already there and `--force` was not given.
//! * `failed` -- kept in `install.json` so `install --only X --force` can retry it.
//!
//! Archives are extracted to a temp folder on the same volume and their files are then
//! *moved* into the mod folder (a rename, not a copy) unless a FOMOD maps one source to
//! several destinations, which halves the disk I/O of the stage. Mods install in
//! parallel. The result is `install.json`, the contract the profile writer consumes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{bail, Context, Result};
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::archive_inspect::{InspectEntry, InspectFile};
use crate::categories::{self, CategoryTable, LayerCategories};
use crate::downloader::RunState;
use crate::fomod;
use crate::layout;
use crate::manifest::{load_manifest, Manifest, Mod, PluginEntry};
use crate::naming::{assign_folder_names, mod_folder_name};
use crate::reporter::Reporter;
use crate::sevenzip;
use crate::sevenzip::ArchiveEntry;
use crate::util::{ext_lower, md5_file, read_json, write_json};

pub const PLUGIN_EXTS: [&str; 3] = [".esp", ".esm", ".esl"];
/// `meta.ini` `comments=` prefix marking who installed a mod folder.
pub const OWNER_COMMENT_PREFIX: &str = "owner: ";
/// What a FOMOD `<fileDependency>` can plausibly name.
const GAME_FILE_EXTS: [&str; 7] = [".esp", ".esm", ".esl", ".bsa", ".ba2", ".dll", ".exe"];
const MAX_WARNINGS_SHOWN: usize = 8;

/// One row of `install.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct InstallEntry {
    pub name: String,
    pub folder: String,
    pub tag: String,
    pub md5: String,
    pub mod_id: Option<i64>,
    pub file_id: Option<i64>,
    pub phase: i64,
    pub optional: bool,
    pub install_mode: String,
    pub mod_type: String,
    pub strategy: String,
    pub file_count: usize,
    pub root_file_count: usize,
    pub plugins: Vec<String>,
    pub fomod_resolved_deps: usize,
    pub fomod_unknown_deps: usize,
    pub warnings: Vec<String>,
    /// Anything else an entry carries (e.g. notes written by `update`).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl InstallEntry {
    pub fn failed(&self) -> bool {
        self.strategy == "failed"
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstallFile {
    pub manifest: String,
    pub mods_dir: String,
    pub game_name: String,
    pub entries: Vec<InstallEntry>,
}

// --------------------------------------------------------------- file dependencies

fn dep_basename(path: &str) -> String {
    path.replace('\\', "/").rsplit('/').next().unwrap_or("").trim().to_lowercase()
}

/// Answers FOMOD `fileDependency` questions from (1) the manifest's load order, (2) the
/// game's `Data` folder and (3) files earlier mods in this run already installed.
pub struct FileStateIndex {
    known: HashMap<String, &'static str>,
    installed: RwLock<HashSet<String>>,
    pub manifest_count: usize,
    pub game_count: usize,
}

impl FileStateIndex {
    pub fn new(plugins: &[PluginEntry], game_path: Option<&Path>) -> Self {
        let mut known = HashMap::new();
        for p in plugins {
            let name = dep_basename(&p.name);
            if !name.is_empty() {
                known.entry(name).or_insert(if p.enabled { "Active" } else { "Inactive" });
            }
        }
        let manifest_count = known.len();
        for name in scan_game_data(game_path) {
            known.entry(name).or_insert("Active");
        }
        let game_count = known.len() - manifest_count;
        Self {
            known,
            installed: RwLock::new(HashSet::new()),
            manifest_count,
            game_count,
        }
    }

    pub fn add_installed<I: IntoIterator<Item = S>, S: AsRef<str>>(&self, names: I) {
        let batch: Vec<String> = names.into_iter().map(|n| dep_basename(n.as_ref())).filter(|n| !n.is_empty()).collect();
        if !batch.is_empty() {
            self.installed.write().extend(batch);
        }
    }

    pub fn state(&self, filename: &str) -> String {
        let name = dep_basename(filename);
        if let Some(s) = self.known.get(&name) {
            return (*s).to_string();
        }
        if self.installed.read().contains(&name) {
            return "Active".into();
        }
        "Missing".into()
    }
}

fn scan_game_data(game_path: Option<&Path>) -> Vec<String> {
    let Some(game) = game_path else { return vec![] };
    let mut data = game.join("Data");
    if !data.is_dir() {
        data = game.to_path_buf();
    }
    let Ok(rd) = fs::read_dir(&data) else { return vec![] };
    rd.filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_lowercase())
        .filter(|n| [".esp", ".esm", ".esl", ".bsa", ".ba2"].contains(&ext_lower(n).as_str()))
        .collect()
}

// ------------------------------------------------------------------ file plumbing

/// Delete a tree, clearing read-only bits and retrying a held-open handle.
pub fn rmtree(path: &Path) {
    for attempt in 0..3 {
        if !path.exists() {
            return;
        }
        if fs::remove_dir_all(path).is_ok() {
            return;
        }
        for entry in walkdir::WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
            if let Ok(meta) = entry.metadata() {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(entry.path(), perms);
                }
            }
        }
        if fs::remove_dir_all(path).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200 * (attempt + 1)));
    }
}

/// Lowercased relative path -> real relative path, for files *and* directories.
fn index_tree(base: &Path) -> HashMap<String, String> {
    let mut index = HashMap::new();
    for e in walkdir::WalkDir::new(base).min_depth(1).into_iter().filter_map(|e| e.ok()) {
        if let Ok(rel) = e.path().strip_prefix(base) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            index.entry(rel.to_lowercase()).or_insert(rel);
        }
    }
    index
}

fn place_file(src: &Path, target: &Path, last_use: bool, made: &mut HashSet<PathBuf>) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        if !made.contains(parent) {
            fs::create_dir_all(parent)?;
            made.insert(parent.to_path_buf());
        }
    }
    if last_use {
        // rename replaces an existing target; only a read-only or held one needs help.
        if fs::rename(src, target).is_ok() {
            return Ok(());
        }
        if target.exists() {
            let _ = fs::remove_file(target);
            if fs::rename(src, target).is_ok() {
                return Ok(());
            }
        }
    }
    fs::copy(src, target)?;
    // fs::copy keeps permissions but not mtime; `update` relies on mod files being
    // older than their install record, as extraction leaves them.
    if let Ok(meta) = fs::metadata(src) {
        crate::util::copy_mtime(target, &meta);
    }
    Ok(())
}

/// Place `(source, destination)` pairs from `base` into `dest_root`. Sources resolve
/// case-insensitively; a directory source places its whole tree; later pairs overwrite
/// earlier ones (FOMOD priority). Files are moved on their last use, copied otherwise.
/// `landed` collects basenames of game files written, for later `fileDependency` checks.
fn place_pairs(base: &Path, pairs: &[(String, String)], dest_root: &Path, warnings: &mut Vec<String>, landed: &mut Vec<String>) -> Result<usize> {
    let index = index_tree(base);
    let mut ops: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (source, destination) in pairs {
        let key = source.trim_matches('/').to_lowercase();
        let Some(actual) = index.get(&key) else {
            warnings.push(format!("source not found in archive: {source}"));
            continue;
        };
        let src = base.join(actual);
        if src.is_dir() {
            let mut children: Vec<PathBuf> = walkdir::WalkDir::new(&src)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect();
            children.sort();
            for child in children {
                let rel = child.strip_prefix(&src).expect("under src").to_path_buf();
                let target = if destination.is_empty() {
                    dest_root.join(&rel)
                } else {
                    dest_root.join(destination).join(&rel)
                };
                ops.push((child, target));
            }
        } else {
            let target = if destination.is_empty() {
                dest_root.join(src.file_name().unwrap_or_default())
            } else {
                dest_root.join(destination)
            };
            ops.push((src, target));
        }
    }
    let mut remaining: HashMap<&Path, usize> = HashMap::new();
    for (src, _) in &ops {
        *remaining.entry(src.as_path()).or_default() += 1;
    }
    let mut placed = 0;
    let mut made = HashSet::new();
    for (src, target) in &ops {
        let left = remaining.get_mut(src.as_path()).expect("counted");
        *left -= 1;
        place_file(src, target, *left == 0, &mut made).with_context(|| format!("placing {}", target.display()))?;
        placed += 1;
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if GAME_FILE_EXTS.contains(&ext_lower(&name).as_str()) {
            landed.push(name);
        }
    }
    Ok(placed)
}

// --------------------------------------------------------------------- strategies

/// Map `m.hashes` onto the extracted tree. `verify` re-hashes every file; it is pointless
/// when the archive itself matched the collection's MD5 and no patches apply, because the
/// curator's per-file hashes were taken from that very archive.
fn plan_replicate(m: &Mod, base: &Path, verify: bool, warnings: &mut Vec<String>) -> Vec<(String, String)> {
    if m.has_patches() {
        warnings.push("patches not implemented".into());
    }
    let index = index_tree(base);
    let checks: Vec<(String, Option<String>, String)> = m
        .hashes
        .iter()
        .filter_map(|item| {
            let rel = item.path.replace('\\', "/").trim_matches('/').to_string();
            if rel.is_empty() {
                return None;
            }
            match index.get(&rel.to_lowercase()) {
                Some(actual) => Some((rel, Some(actual.clone()), item.md5.to_lowercase())),
                None => Some((rel, None, String::new())),
            }
        })
        .collect();
    // Hash the replicate file list in parallel: large texture packs are thousands of files.
    let results: Vec<(String, Option<String>, Option<String>)> = checks
        .par_iter()
        .map(|(rel, actual, expected)| match actual {
            None => (rel.clone(), None, Some(format!("replicate: file listed in manifest is missing: {rel}"))),
            Some(a) => {
                let warn = if expected.is_empty() || !verify {
                    None
                } else {
                    match md5_file(&base.join(a)) {
                        Ok(got) if got == *expected => None,
                        Ok(got) => Some(format!("replicate: MD5 mismatch for {rel} ({got} != {expected})")),
                        Err(e) => Some(format!("replicate: could not hash {rel}: {e}")),
                    }
                };
                (rel.clone(), Some(a.clone()), warn)
            }
        })
        .collect();
    let mut pairs = Vec::new();
    for (rel, actual, warn) in results {
        if let Some(w) = warn {
            warnings.push(w);
        }
        if let Some(a) = actual {
            pairs.push((a, rel));
        }
    }
    pairs
}

fn find_module_config(base: &Path) -> Option<PathBuf> {
    walkdir::WalkDir::new(base)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && e.file_name().to_string_lossy().eq_ignore_ascii_case("moduleconfig.xml"))
        .min_by_key(|e| e.depth())
        .map(|e| e.into_path())
}

fn plan_fomod(base: &Path, choices: Option<&Value>, warnings: &mut Vec<String>, file_state: Option<&FileStateIndex>) -> Option<(PathBuf, fomod::InstallPlan)> {
    let config_path = find_module_config(base)?;
    // The FOMOD root is the directory holding the `fomod` folder.
    let root = config_path.parent()?.parent()?.to_path_buf();
    let listing = crate::util::list_files_rel(&root);
    let config = match fomod::parse_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            warnings.push(format!("FOMOD evaluation failed ({e:#}); falling back to layout rules"));
            return None;
        }
    };
    let resolver = file_state.map(|fs| move |name: &str| fs.state(name));
    let plan = fomod::evaluate(&config, Some(&listing), choices, resolver.as_ref().map(|r| r as fomod::FileState));
    warnings.extend(plan.warnings.iter().cloned());
    Some((root, plan))
}

// ------------------------------------------------------------ selective extraction

/// Unpacking more than this many bytes just to read a FOMOD's `ModuleConfig.xml` (it sits
/// late in a solid 7z/RAR stream) costs more than extracting the whole archive saves.
const CONFIG_DECODE_BUDGET: u64 = 32 << 20;

fn norm_rel(p: &str) -> String {
    p.replace('\\', "/").trim_matches('/').to_string()
}

/// Archive file paths (not folders) wanted for `sources`, each a file or a folder relative
/// to `prefix`. Matching is case-insensitive: archives often spell one folder two ways,
/// which Windows merges on disk.
fn members_for(files: &[&ArchiveEntry], prefix: &str, sources: &[String]) -> Vec<String> {
    let lower_prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", prefix.to_lowercase())
    };
    let mut wanted_files: HashSet<String> = HashSet::new();
    let mut wanted_dirs: Vec<String> = Vec::new();
    for s in sources {
        let key = norm_rel(s).to_lowercase();
        if key.is_empty() {
            continue;
        }
        wanted_files.insert(format!("{lower_prefix}{key}"));
        wanted_dirs.push(format!("{lower_prefix}{key}/"));
    }
    let mut out: Vec<String> = files
        .iter()
        .filter(|e| {
            let lower = e.path.to_lowercase();
            wanted_files.contains(&lower) || wanted_dirs.iter().any(|d| lower.starts_with(d.as_str()))
        })
        .map(|e| e.path.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// What the selective path settled for a FOMOD archive.
struct SelectivePlan {
    base: PathBuf,
    pairs: Vec<(String, String)>,
}

/// Replay a FOMOD from the archive listing and extract only the files the plan places.
/// `None` means "do it the old way" (no listing, config missing or too deep in a solid
/// stream, parse error); nothing has been recorded in `r` in that case.
fn select_fomod(ctx: &InstallCtx, job: &ModJob, r: &mut InstallEntry, archive: &Path, tmp: &Path) -> Result<Option<SelectivePlan>> {
    let Ok(entries) = sevenzip::list_archive(archive) else { return Ok(None) };
    let config_idx = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.is_dir && crate::util::basename(&e.path).eq_ignore_ascii_case("moduleconfig.xml"))
        .min_by_key(|(_, e)| e.path.matches('/').count())
        .map(|(i, _)| i);
    let Some(config_idx) = config_idx else { return Ok(None) };
    let config_path = norm_rel(&entries[config_idx].path);
    // `<root>/fomod/ModuleConfig.xml`; a config without a `fomod` parent keeps the old path.
    let mut parts: Vec<&str> = config_path.split('/').collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    parts.truncate(parts.len() - 2);
    let prefix = parts.join("/");
    let total: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    if sevenzip::bytes_before(archive, &entries, config_idx) > CONFIG_DECODE_BUDGET.max(total / 10) {
        return Ok(None);
    }
    let mut warnings = sevenzip::extract(archive, tmp, Some(std::slice::from_ref(&entries[config_idx].path)))?;
    let config = match fomod::parse_config(&tmp.join(&config_path)) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let files: Vec<&ArchiveEntry> = entries.iter().filter(|e| !e.is_dir).collect();
    let lower_prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", prefix.to_lowercase())
    };
    let listing: Vec<String> = files
        .iter()
        .map(|e| norm_rel(&e.path))
        .filter(|p| p.to_lowercase().starts_with(&lower_prefix))
        .map(|p| p[lower_prefix.len()..].to_string())
        .collect();
    let m = job.m;
    let (choices, strategy) = if m.has_choices() {
        (m.choices.as_ref(), "fomod-choices")
    } else if let Some(c) = ctx.overrides.get(&r.tag) {
        (Some(c), "fomod-overrides")
    } else {
        (None, "fomod-defaults")
    };
    let resolver = ctx.file_state.map(|fs| move |name: &str| fs.state(name));
    let plan = fomod::evaluate(&config, Some(&listing), choices, resolver.as_ref().map(|r| r as fomod::FileState));
    let sources: Vec<String> = plan.files.iter().map(|(s, _)| s.clone()).collect();
    let members = members_for(&files, &prefix, &sources);
    if !members.is_empty() {
        warnings.extend(sevenzip::extract(archive, tmp, Some(&members))?);
    }
    r.warnings.extend(warnings);
    r.warnings.extend(plan.warnings.iter().cloned());
    r.strategy = strategy.into();
    r.fomod_resolved_deps = plan.resolved_deps;
    r.fomod_unknown_deps = plan.unknown_deps;
    Ok(Some(SelectivePlan {
        base: if prefix.is_empty() { tmp.to_path_buf() } else { tmp.join(&prefix) },
        pairs: plan.files,
    }))
}

/// Extract only the files a replicate mod lists. `false`: listing failed, extract it all.
fn select_replicate(m: &Mod, r: &mut InstallEntry, archive: &Path, tmp: &Path) -> Result<bool> {
    let Ok(entries) = sevenzip::list_archive(archive) else { return Ok(false) };
    let files: Vec<&ArchiveEntry> = entries.iter().filter(|e| !e.is_dir).collect();
    let wanted: HashSet<String> = m.hashes.iter().map(|h| norm_rel(&h.path).to_lowercase()).filter(|p| !p.is_empty()).collect();
    let members: Vec<String> = files
        .iter()
        .filter(|e| wanted.contains(&norm_rel(&e.path).to_lowercase()))
        .map(|e| e.path.clone())
        .collect();
    if !members.is_empty() {
        r.warnings.extend(sevenzip::extract(archive, tmp, Some(&members))?);
    } else {
        fs::create_dir_all(tmp)?;
    }
    Ok(true)
}

// ------------------------------------------------------------------------ one mod

/// Everything one mod install needs besides the shared context.
pub struct ModJob<'a> {
    pub entry: &'a InspectEntry,
    pub m: &'a Mod,
    pub folder: String,
    pub category: Option<(i64, i64)>,
}

pub struct InstallCtx<'a> {
    pub mods_dir: &'a Path,
    pub tmp_root: &'a Path,
    pub game_name: &'a str,
    pub overrides: &'a HashMap<String, Value>,
    pub force: bool,
    pub file_state: Option<&'a FileStateIndex>,
    pub owner: Option<&'a str>,
}

fn safe_component(s: &str) -> String {
    s.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect()
}

fn count_files(dir: &Path) -> usize {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .count()
}

pub fn install_one(ctx: &InstallCtx, job: &ModJob) -> InstallEntry {
    let e = &job.entry.fields;
    let m = job.m;
    let tag = e.tag_or_name().to_owned();
    let mut r = InstallEntry {
        name: if m.name.is_empty() { e.name.clone() } else { m.name.clone() },
        folder: job.folder.clone(),
        tag: tag.clone(),
        md5: e.md5.clone().unwrap_or_default(),
        mod_id: e.mod_id,
        file_id: e.file_id,
        phase: m.phase,
        optional: e.optional,
        install_mode: e.install_mode.map(|x| x.to_string()).unwrap_or_else(|| "fresh".into()),
        mod_type: e.mod_type.clone(),
        strategy: "?".into(),
        ..Default::default()
    };
    let dest_root = ctx.mods_dir.join(&r.folder);
    if dest_root.exists() && !ctx.force {
        r.strategy = "existing".into();
        if let Some(owner) = ctx.owner {
            stamp_owner(&dest_root, owner);
        }
        r.file_count = count_files(&dest_root);
        r.plugins = root_plugins(&dest_root);
        r.root_file_count = root_folder_count(&dest_root);
        if let Some(fs) = ctx.file_state {
            fs.add_installed(&r.plugins);
        }
        return r;
    }
    let tmp = ctx.tmp_root.join(safe_component(if tag.is_empty() { &r.folder } else { &tag }));
    rmtree(&tmp);
    let started = std::time::Instant::now();
    let res = install_into(ctx, job, &mut r, &tmp, &dest_root);
    rmtree(&tmp);
    let secs = started.elapsed().as_secs_f64();
    if let Err(err) = res {
        tracing::error!(mod_name = %r.name, folder = %r.folder, archive = ?job.entry.fields.path, "install failed: {err:#}");
        r.strategy = "failed".into();
        r.warnings.push(format!("install failed: {err:#}"));
    } else {
        tracing::debug!(mod_name = %r.name, folder = %r.folder, strategy = %r.strategy, files = r.file_count, secs = format_args!("{secs:.2}"), "installed");
        for w in &r.warnings {
            tracing::warn!(mod_name = %r.name, "{w}");
        }
    }
    r
}

fn install_into(ctx: &InstallCtx, job: &ModJob, r: &mut InstallEntry, tmp: &Path, dest_root: &Path) -> Result<()> {
    let archive = Path::new(job.entry.fields.path.as_deref().context("inspect entry has no archive path")?);
    let m = job.m;
    let replicate = r.install_mode == "replicate" || !m.hashes.is_empty();
    // FOMOD and replicate installs use a fraction of their archive (one texture resolution
    // of three, the listed files): plan from the listing and write only what is placed.
    let selective = if replicate {
        select_replicate(m, r, archive, tmp)?.then(|| SelectivePlan {
            base: tmp.to_path_buf(),
            pairs: Vec::new(),
        })
    } else if job.entry.inspection.has_fomod {
        select_fomod(ctx, job, r, archive, tmp)?
    } else {
        None
    };
    if selective.is_none() {
        rmtree(tmp);
        r.warnings.extend(sevenzip::extract(archive, tmp, None)?);
    }
    if dest_root.exists() {
        rmtree(dest_root);
    }
    fs::create_dir_all(dest_root)?;
    let mut base = tmp.to_path_buf();
    let pairs = if replicate {
        r.strategy = "replicate".into();
        let verified = archive_verified(job);
        plan_replicate(m, &base, !verified || m.has_patches(), &mut r.warnings)
    } else if let Some(sel) = selective {
        base = sel.base;
        sel.pairs
    } else {
        let mut fomod_pairs = None;
        if job.entry.inspection.has_fomod {
            let (choices, strategy) = if m.has_choices() {
                (m.choices.as_ref(), "fomod-choices")
            } else if let Some(c) = ctx.overrides.get(&r.tag) {
                (Some(c), "fomod-overrides")
            } else {
                (None, "fomod-defaults")
            };
            if let Some((root, plan)) = plan_fomod(&base, choices, &mut r.warnings, ctx.file_state) {
                r.strategy = strategy.into();
                r.fomod_resolved_deps = plan.resolved_deps;
                r.fomod_unknown_deps = plan.unknown_deps;
                base = root;
                fomod_pairs = Some(plan.files);
            }
        }
        match fomod_pairs {
            Some(p) => p,
            None => {
                let files = crate::util::list_files_rel(&base);
                let b = base.clone();
                let read = move |rel: &str| fs::read(b.join(rel)).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                let plan = layout::plan_layout(&files, &r.mod_type, Some(&read));
                r.strategy = plan.strategy;
                r.warnings.extend(plan.warnings);
                plan.files
            }
        }
    };
    let mut landed = Vec::new();
    r.file_count = place_pairs(&base, &pairs, dest_root, &mut r.warnings, &mut landed)?;
    r.plugins = root_plugins(dest_root);
    r.root_file_count = root_folder_count(dest_root);
    write_meta_ini(dest_root, job, ctx.game_name, ctx.owner, job.category)?;
    if let Some(fs) = ctx.file_state {
        fs.add_installed(&landed);
    }
    Ok(())
}

/// The archive on disk is the one the collection pinned: the downloader only keeps a file
/// whose MD5 matched the manifest's, and `entry.md5` carries the expected value.
fn archive_verified(job: &ModJob) -> bool {
    let expected = job.m.source.md5.as_deref().unwrap_or("").trim();
    let have = job.entry.fields.md5.as_deref().unwrap_or("").trim();
    !expected.is_empty() && expected.eq_ignore_ascii_case(have)
}

pub fn root_plugins(dest_root: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dest_root)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| PLUGIN_EXTS.contains(&ext_lower(n).as_str()))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Files under the mod's `Root/` folder (Root Builder / game-folder content).
pub fn root_folder_count(dest_root: &Path) -> usize {
    fs::read_dir(dest_root)
        .ok()
        .and_then(|rd| {
            rd.filter_map(|e| e.ok())
                .find(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false) && e.file_name().to_string_lossy().eq_ignore_ascii_case("root"))
        })
        .map(|e| count_files(&e.path()))
        .unwrap_or(0)
}

fn ini_value(v: &str) -> String {
    v.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn write_meta_ini(dest_root: &Path, job: &ModJob, game_name: &str, owner: Option<&str>, category: Option<(i64, i64)>) -> Result<()> {
    let e = &job.entry.fields;
    let cat_lines: Vec<String> = match category {
        Some((mo2, nexus)) => categories::meta_ini_lines(mo2, nexus).to_vec(),
        None => vec!["category=0".into()],
    };
    let mut lines = vec![
        "[General]".to_string(),
        format!("modid={}", e.mod_id.unwrap_or(0)),
        format!("version={}", ini_value(&job.m.version)),
        "newestVersion=".into(),
    ];
    lines.extend(cat_lines);
    lines.extend([
        format!("installationFile={}", ini_value(e.file_name.as_deref().unwrap_or(""))),
        "repository=Nexus".into(),
        format!("gameName={game_name}"),
        match owner {
            Some(o) => format!("comments={OWNER_COMMENT_PREFIX}{o}"),
            None => "comments=".into(),
        },
        format!("notes={}", ini_value(&job.m.instructions)),
        "nexusFileStatus=1".into(),
        "hasCustomURL=false".into(),
        "validated=true".into(),
        "converted=false".into(),
        String::new(),
        "[installedFiles]".into(),
        format!("1\\modid={}", e.mod_id.unwrap_or(0)),
        format!("1\\fileid={}", e.file_id.unwrap_or(0)),
        "size=1".into(),
        String::new(),
    ]);
    fs::write(dest_root.join("meta.ini"), lines.join("\n"))?;
    Ok(())
}

/// Set `comments=owner: <owner>` in an existing mod's meta.ini; true if it changed.
pub fn stamp_owner(dest_root: &Path, owner: &str) -> bool {
    let meta = dest_root.join("meta.ini");
    let wanted = format!("comments={OWNER_COMMENT_PREFIX}{owner}");
    let Ok(bytes) = fs::read(&meta) else { return false };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    match lines.iter().position(|l| l.trim().to_lowercase().starts_with("comments=")) {
        Some(i) => {
            if lines[i] == wanted {
                return false;
            }
            lines[i] = wanted;
        }
        None => {
            let anchor = match lines.iter().position(|l| l.trim().eq_ignore_ascii_case("[general]")) {
                Some(a) => a,
                None => {
                    lines.insert(0, "[General]".into());
                    0
                }
            };
            lines.insert(anchor + 1, wanted);
        }
    }
    fs::write(&meta, lines.join("\n") + "\n").is_ok()
}

/// Read the owner stamped into a mod's meta.ini, if any.
pub fn read_owner(dest_root: &Path) -> Option<String> {
    let bytes = fs::read(dest_root.join("meta.ini")).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines().find_map(|l| {
        let l = l.trim();
        let (k, v) = l.split_once('=')?;
        if k.trim().eq_ignore_ascii_case("comments") {
            v.strip_prefix(OWNER_COMMENT_PREFIX).map(|s| s.trim().to_string())
        } else {
            None
        }
    })
}

/// Install one archive as a single mod folder with no manifest behind it (catalogue
/// tools' companion mods). `choices` replays a FOMOD answer set instead of defaults.
#[allow(clippy::too_many_arguments)]
pub fn install_single_mod(
    archive: &Path,
    mods_dir: &Path,
    tmp_root: &Path,
    name: &str,
    folder: &str,
    game_name: &str,
    owner: Option<&str>,
    has_fomod: bool,
    choices: Option<Value>,
    mod_type: &str,
    mod_id: Option<i64>,
    file_id: Option<i64>,
    file_name: &str,
    version: &str,
    force: bool,
) -> InstallEntry {
    let tag = format!("companion__{folder}");
    let entry = InspectEntry {
        fields: crate::archive_inspect::ModFields {
            name: name.into(),
            mod_id,
            file_id,
            tag: Some(tag.clone()),
            install_mode: Some(crate::manifest::InstallMode::Fresh),
            mod_type: mod_type.into(),
            file_name: Some(file_name.into()),
            path: Some(archive.to_string_lossy().into_owned()),
            ..Default::default()
        },
        inspection: crate::archive_inspect::Inspection {
            has_fomod,
            ..Default::default()
        },
    };
    let m = Mod {
        name: name.into(),
        version: version.into(),
        ..Default::default()
    };
    let mut overrides = HashMap::new();
    if let (true, Some(c)) = (has_fomod, choices) {
        overrides.insert(tag, c);
    }
    let ctx = InstallCtx {
        mods_dir,
        tmp_root,
        game_name,
        overrides: &overrides,
        force,
        file_state: None,
        owner,
    };
    install_one(
        &ctx,
        &ModJob {
            entry: &entry,
            m: &m,
            folder: folder.into(),
            category: None,
        },
    )
}

// ------------------------------------------------------------------------ command

/// Options for [`run_install`].
#[derive(Default)]
pub struct InstallOptions {
    pub inspect_json: PathBuf,
    pub manifest: Option<PathBuf>,
    pub mods_dir: Option<PathBuf>,
    /// Install only mods whose name contains this (case-insensitive).
    pub only: Option<String>,
    /// Install only mods with these tags (used by `update`).
    pub only_tags: Option<HashSet<String>>,
    pub game_path: Option<PathBuf>,
    pub jobs: usize,
    pub force: bool,
    pub out: Option<PathBuf>,
    pub owner: Option<String>,
    pub categories_json: Option<PathBuf>,
    pub choices_overrides: Option<PathBuf>,
    /// Folders other layers already own (`folder -> md5`), and this layer's suffix.
    pub taken_folders: Option<HashMap<String, String>>,
    pub folder_suffix: String,
}

fn default_mods_dir(inspect_json: &Path) -> PathBuf {
    inspect_json
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or(Path::new("."))
        .join("mo2")
        .join("mods")
}

/// Run the install stage. Returns the written `install.json` path and the failure count.
pub fn run_install(opts: &InstallOptions, rep: &dyn Reporter) -> Result<(PathBuf, InstallFile, usize)> {
    let inspect_json = std::path::absolute(&opts.inspect_json)?;
    let inspect: InspectFile = read_json(&inspect_json)?;
    let downloads_json = if inspect.downloads_json.is_empty() {
        inspect_json.with_file_name("downloads.json")
    } else {
        PathBuf::from(&inspect.downloads_json)
    };
    let downloads: RunState = read_json(&downloads_json).unwrap_or_default();
    let game_name = downloads.game_name.clone();
    let manifest_path = opts.manifest.clone().unwrap_or_else(|| PathBuf::from(&downloads.manifest));
    if manifest_path.as_os_str().is_empty() || !manifest_path.exists() {
        rep.warn(&format!("manifest not found ({})", manifest_path.display()));
        bail!("manifest not found ({})", manifest_path.display());
    }
    let mut manifest: Manifest = load_manifest(&manifest_path)?;
    // Assign against the complete revision so optional choices cannot rename a mod.
    let folder_names = assign_folder_names(&manifest.mods, opts.taken_folders.as_ref(), &opts.folder_suffix);
    if let Some(selected) = &downloads.selected_optional {
        crate::optional_mods::retain_selected(&mut manifest, selected);
    }
    let by_tag: HashMap<&str, &Mod> = manifest.mods.iter().map(|m| (m.tag_or_name(), m)).collect();
    let order: HashMap<&str, usize> = manifest.mods.iter().enumerate().map(|(i, m)| (m.tag_or_name(), i)).collect();

    let overrides: HashMap<String, Value> = match &opts.choices_overrides {
        Some(p) => read_json(p)?,
        None => HashMap::new(),
    };
    let game_path = match &opts.game_path {
        Some(p) if p.is_dir() => Some(std::path::absolute(p)?),
        Some(p) => {
            rep.warn(&format!("--game-path {} is not a directory, ignored", p.display()));
            None
        }
        None => None,
    };
    let file_state = FileStateIndex::new(&manifest.plugins, game_path.as_deref());
    rep.log(&format!(
        "fileDependency resolver: {} plugins from the manifest, {} more from the game folder",
        file_state.manifest_count, file_state.game_count
    ));
    let mods_dir = match &opts.mods_dir {
        Some(p) => std::path::absolute(p)?,
        None => default_mods_dir(&inspect_json),
    };
    fs::create_dir_all(&mods_dir)?;
    let instance_dir = mods_dir.parent().unwrap_or(Path::new(".")).to_path_buf();
    let tmp_root = instance_dir.join(".tmp");
    fs::create_dir_all(&tmp_root)?;

    // Categories: the instance's own nexuscatmap.dat numbering wins over the layer JSON's.
    let layer_cats: Option<LayerCategories> = opts.categories_json.as_deref().and_then(categories::load_layer);
    let table: Option<CategoryTable> = layer_cats.as_ref().map(|l| l.table_for(&instance_dir));

    let mut todo: Vec<&InspectEntry> = Vec::new();
    for e in &inspect.entries {
        let tag = e.fields.tag_or_name();
        if by_tag.contains_key(tag) {
            todo.push(e);
        } else {
            rep.warn(&format!("{} has no manifest entry (tag {tag}), skipped", e.fields.name));
        }
    }
    if let Some(needle) = opts.only.as_deref().map(str::to_lowercase) {
        todo.retain(|e| e.fields.name.to_lowercase().contains(&needle));
    }
    if let Some(tags) = &opts.only_tags {
        todo.retain(|e| tags.contains(e.fields.tag_or_name()));
    }
    todo.sort_by_key(|e| order.get(e.fields.tag_or_name()).copied().unwrap_or(0));
    let jobs: Vec<ModJob> = todo
        .iter()
        .map(|e| {
            let tag = e.fields.tag_or_name();
            let m = by_tag[tag];
            let category = match (&layer_cats, &table) {
                (Some(l), Some(t)) => l.resolve(m, t),
                _ => None,
            };
            ModJob {
                entry: e,
                m,
                folder: folder_names.get(tag).cloned().unwrap_or_else(|| mod_folder_name(m)),
                category,
            }
        })
        .collect();

    let total = jobs.len();
    rep.stage("install", Some(total));
    let ctx = InstallCtx {
        mods_dir: &mods_dir,
        tmp_root: &tmp_root,
        game_name: &game_name,
        overrides: &overrides,
        force: opts.force,
        file_state: Some(&file_state),
        owner: opts.owner.as_deref(),
    };
    let done = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(total));
    // Largest archive first from one shared queue: a 4 GB texture pack picked up last
    // would otherwise run alone while every other worker sits idle.
    let mut queue: Vec<&ModJob> = jobs.iter().collect();
    queue.sort_by_key(|j| std::cmp::Reverse(j.entry.inspection.total_size));
    let next = AtomicUsize::new(0);
    let pool = crate::util::pool(crate::util::local_jobs(opts.jobs));
    let workers = pool.current_num_threads().min(total.max(1));
    pool.scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|_| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= queue.len() || rep.cancelled() {
                    break;
                }
                let r = install_one(&ctx, queue[i]);
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                let flag = if r.warnings.is_empty() { " " } else { "!" };
                rep.progress(n, Some(total), &format!("{:<16} {flag} {}  ({} files)", r.strategy, r.name, r.file_count), None);
                results.lock().push(r);
            });
        }
    });
    let mut results = results.into_inner();
    results.sort_by_key(|r| order.get(r.tag.as_str()).copied().unwrap_or(0));
    rmtree(&tmp_root);
    if rep.cancelled() {
        anyhow::bail!("install cancelled");
    }

    let out_path = match &opts.out {
        Some(p) => std::path::absolute(p)?,
        None => instance_dir.join("install.json"),
    };
    // A re-run that skips existing folders must not erase what the original install
    // recorded (strategy, warnings); carry those forward.
    let previous: Vec<InstallEntry> = if out_path.exists() {
        read_json::<InstallFile>(&out_path).map(|f| f.entries).unwrap_or_default()
    } else {
        vec![]
    };
    let prev_by_tag: HashMap<&str, &InstallEntry> = previous.iter().filter(|p| p.strategy != "existing").map(|p| (p.tag.as_str(), p)).collect();
    for r in results.iter_mut() {
        if r.strategy == "existing" {
            if let Some(prev) = prev_by_tag.get(r.tag.as_str()).filter(|p| p.folder == r.folder) {
                if !prev.strategy.is_empty() {
                    r.strategy = prev.strategy.clone();
                }
                r.warnings = prev.warnings.clone();
                r.fomod_resolved_deps = prev.fomod_resolved_deps;
                r.fomod_unknown_deps = prev.fomod_unknown_deps;
                r.extra = prev.extra.clone();
            }
        }
    }
    let filtered = opts.only.is_some() || opts.only_tags.is_some();
    let mut entries_out = results.clone();
    if filtered && !previous.is_empty() {
        let done_tags: HashSet<&str> = results.iter().map(|r| r.tag.as_str()).collect();
        entries_out.extend(previous.iter().filter(|p| !done_tags.contains(p.tag.as_str())).cloned());
        entries_out.sort_by_key(|p| order.get(p.tag.as_str()).copied().unwrap_or(usize::MAX));
    }
    let file = InstallFile {
        manifest: std::path::absolute(&manifest_path)?.to_string_lossy().into_owned(),
        mods_dir: mods_dir.to_string_lossy().into_owned(),
        game_name,
        entries: entries_out,
    };
    write_json(&out_path, &file)?;
    report(&results, rep);
    let failed = results.iter().filter(|r| r.failed()).count();
    rep.done("install", &format!("{} mod(s), {failed} failed -> {}", results.len(), out_path.display()));
    Ok((out_path, file, failed))
}

fn report(results: &[InstallEntry], rep: &dyn Reporter) {
    let mut strategies: BTreeMap<&str, usize> = BTreeMap::new();
    for r in results {
        *strategies.entry(&r.strategy).or_default() += 1;
    }
    let mut sorted: Vec<_> = strategies.into_iter().collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    rep.log("\n== strategies");
    for (name, count) in sorted {
        rep.log(&format!("  {name}: {count}"));
    }
    let total_files: usize = results.iter().map(|r| r.file_count).sum();
    let warned: Vec<&InstallEntry> = results.iter().filter(|r| !r.warnings.is_empty()).collect();
    rep.log(&format!(
        "\n{} mods, {total_files} files installed, {} with warnings",
        results.len(),
        warned.len()
    ));
    if !warned.is_empty() {
        rep.log(&format!("\n== warnings ({} mods)", warned.len()));
        for r in &warned {
            rep.log(&format!("  - {} [{}]", r.name, r.strategy));
            for w in r.warnings.iter().take(MAX_WARNINGS_SHOWN) {
                rep.log(&format!("      {w}"));
            }
            if r.warnings.len() > MAX_WARNINGS_SHOWN {
                rep.log(&format!("      ... +{} more", r.warnings.len() - MAX_WARNINGS_SHOWN));
            }
        }
    }
    let failed: Vec<&InstallEntry> = results.iter().filter(|r| r.failed()).collect();
    if !failed.is_empty() {
        rep.log(&format!("\n== FAILED ({})", failed.len()));
        for r in failed {
            rep.log(&format!("  - {}: {}", r.name, r.warnings.last().map(String::as_str).unwrap_or("unknown error")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(path: &Path, files: &[(&str, &[u8])]) {
        let mut z = zip::ZipWriter::new(fs::File::create(path).unwrap());
        for (n, b) in files {
            z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(b).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn single_mod_layout_install_moves_files() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.zip");
        make_zip(&archive, &[("Wrapper/textures/a.dds", b"x"), ("Wrapper/My.esp", b"p")]);
        let mods = dir.path().join("mods");
        let r = install_single_mod(
            &archive,
            &mods,
            &dir.path().join(".tmp"),
            "My Mod",
            "My Mod",
            "SkyrimSE",
            Some("tool:x"),
            false,
            None,
            "",
            Some(5),
            Some(6),
            "a.zip",
            "1.0",
            false,
        );
        assert_eq!(r.strategy, "single_folder", "{:?}", r.warnings);
        assert_eq!(r.file_count, 2);
        assert_eq!(r.plugins, vec!["My.esp"]);
        assert!(mods.join("My Mod/textures/a.dds").is_file());
        let meta = fs::read_to_string(mods.join("My Mod/meta.ini")).unwrap();
        assert!(meta.contains("modid=5\n") && meta.contains("comments=owner: tool:x\n"));
        assert_eq!(read_owner(&mods.join("My Mod")).as_deref(), Some("tool:x"));
        // Re-run without force: existing.
        let r2 = install_single_mod(
            &archive,
            &mods,
            &dir.path().join(".tmp"),
            "My Mod",
            "My Mod",
            "SkyrimSE",
            Some("tool:y"),
            false,
            None,
            "",
            None,
            None,
            "a.zip",
            "",
            false,
        );
        assert_eq!(r2.strategy, "existing");
        assert_eq!(read_owner(&mods.join("My Mod")).as_deref(), Some("tool:y"));
    }

    #[test]
    fn duplicate_sources_are_copied_then_moved() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        fs::create_dir_all(base.join("opt")).unwrap();
        fs::write(base.join("opt/a.esp"), b"a").unwrap();
        let dest = dir.path().join("dest");
        let mut w = vec![];
        let mut landed = vec![];
        let n = place_pairs(
            &base,
            &[("OPT/a.esp".into(), "one.esp".into()), ("opt".into(), "".into())],
            &dest,
            &mut w,
            &mut landed,
        )
        .unwrap();
        assert_eq!(n, 2);
        assert!(dest.join("one.esp").is_file() && dest.join("a.esp").is_file());
        assert!(!base.join("opt/a.esp").exists());
        assert_eq!(landed, vec!["one.esp", "a.esp"]);
    }

    const FOMOD_XML: &str = r#"<config>
  <moduleName>T</moduleName>
  <requiredInstallFiles><file source="core.esp"/></requiredInstallFiles>
  <installSteps order="Explicit"><installStep name="Main"><optionalFileGroups order="Explicit">
    <group name="Res" type="SelectExactlyOne"><plugins order="Explicit">
      <plugin name="2K"><files><folder source="2K" destination=""/></files>
        <typeDescriptor><type name="Recommended"/></typeDescriptor></plugin>
      <plugin name="4K"><files><folder source="4K" destination=""/></files>
        <typeDescriptor><type name="Optional"/></typeDescriptor></plugin>
    </plugins></group>
  </optionalFileGroups></installStep></installSteps>
</config>"#;

    fn fomod_tree(root: &Path) {
        for (rel, body) in [
            ("Wrap/fomod/ModuleConfig.xml", FOMOD_XML.as_bytes()),
            ("Wrap/Core.esp", b"core".as_slice()),
            ("Wrap/2K/textures/a.dds", b"2k-a"),
            ("Wrap/2K/textures/b.dds", b"2k-b"),
            ("Wrap/4K/textures/a.dds", b"4k-a"),
            ("Wrap/4K/textures/b.dds", b"4k-b"),
        ] {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
    }

    fn tree_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(String, Vec<u8>)> = crate::util::list_files_rel(dir)
            .into_iter()
            .filter(|r| r != "meta.ini")
            .map(|r| {
                let body = fs::read(dir.join(&r)).unwrap();
                (r.to_lowercase(), body)
            })
            .collect();
        out.sort();
        out
    }

    fn install_fomod(archive: &Path, root: &Path) -> (InstallEntry, Vec<(String, Vec<u8>)>) {
        let mods = root.join("mods");
        let r = install_single_mod(
            archive,
            &mods,
            &root.join(".tmp"),
            "F",
            "F",
            "SkyrimSE",
            None,
            true,
            None,
            "",
            None,
            None,
            "f",
            "1",
            false,
        );
        let tree = tree_of(&mods.join("F"));
        (r, tree)
    }

    #[test]
    fn selective_fomod_installs_only_the_chosen_option() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fomod_tree(&src);
        let zp = dir.path().join("f.zip");
        {
            let mut z = zip::ZipWriter::new(fs::File::create(&zp).unwrap());
            for rel in crate::util::list_files_rel(&src) {
                z.start_file(rel.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
                z.write_all(&fs::read(src.join(&rel)).unwrap()).unwrap();
            }
            z.finish().unwrap();
        }
        let (r, tree) = install_fomod(&zp, &dir.path().join("z"));
        assert_eq!(r.strategy, "fomod-defaults", "{:?}", r.warnings);
        let want: Vec<(String, Vec<u8>)> = vec![
            ("core.esp".into(), b"core".to_vec()),
            ("textures/a.dds".into(), b"2k-a".to_vec()),
            ("textures/b.dds".into(), b"2k-b".to_vec()),
        ];
        assert_eq!(tree, want);

        // Same result through 7-Zip (solid .7z), when a binary is available.
        if sevenzip::ensure_7za().is_ok() {
            let sz = dir.path().join("f.7z");
            let st = crate::util::command(sevenzip::ensure_7za().unwrap())
                .current_dir(&src)
                .args(["a", "-bd", "-ms=on", sz.to_str().unwrap(), "Wrap"])
                .status()
                .unwrap();
            assert!(st.success());
            let (r7, tree7) = install_fomod(&sz, &dir.path().join("s"));
            assert_eq!(r7.strategy, "fomod-defaults", "{:?}", r7.warnings);
            assert_eq!(tree7, want);
        }
    }

    #[test]
    fn members_for_matches_folders_case_insensitively() {
        let e = |p: &str| ArchiveEntry {
            path: p.into(),
            size: 1,
            ..Default::default()
        };
        let all = [e("W/2K/a.dds"), e("W/2k/b.dds"), e("W/4K/a.dds"), e("W/core.esp"), e("W/2Kx/c.dds")];
        let files: Vec<&ArchiveEntry> = all.iter().collect();
        let got = members_for(&files, "W", &["2K".into(), "Core.esp".into()]);
        assert_eq!(got, vec!["W/2K/a.dds", "W/2k/b.dds", "W/core.esp"]);
    }

    #[test]
    fn replicate_extracts_listed_files_and_trusts_a_verified_archive() {
        use crate::manifest::HashEntry;
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("r.zip");
        make_zip(&archive, &[("Textures/a.dds", b"a"), ("textures/b.dds", b"b"), ("extra/unused.dds", b"u")]);
        let archive_md5 = crate::util::md5_file(&archive).unwrap();
        let hash = |p: &str, m: &str| HashEntry { path: p.into(), md5: m.into() };
        let mut m = Mod {
            name: "R".into(),
            hashes: vec![hash("textures\\A.dds", "0cc175b9c0f1b6a831c399e269772661"), hash("textures/b.dds", "deadbeef")],
            ..Default::default()
        };
        m.source.md5 = Some(archive_md5.clone());
        let run = |entry_md5: Option<String>, out: &str| {
            let entry = InspectEntry {
                fields: crate::archive_inspect::ModFields {
                    name: "R".into(),
                    md5: entry_md5,
                    path: Some(archive.to_string_lossy().into_owned()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let overrides = HashMap::new();
            let mods = dir.path().join(out);
            let ctx = InstallCtx {
                mods_dir: &mods,
                tmp_root: &dir.path().join(".tmp"),
                game_name: "SkyrimSE",
                overrides: &overrides,
                force: false,
                file_state: None,
                owner: None,
            };
            let r = install_one(
                &ctx,
                &ModJob {
                    entry: &entry,
                    m: &m,
                    folder: "R".into(),
                    category: None,
                },
            );
            (r, tree_of(&mods.join("R")))
        };
        // Verified archive: listed files only, no per-file re-hash.
        let (r, tree) = run(Some(archive_md5.clone()), "v");
        assert_eq!(r.strategy, "replicate");
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(
            tree.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            vec!["textures/a.dds", "textures/b.dds"]
        );
        // Unverified archive: per-file MD5s are still checked.
        let (r, _) = run(None, "u");
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        assert!(r.warnings[0].contains("MD5 mismatch for textures/b.dds"));
    }
}
