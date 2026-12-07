//! `update` / `status`: move a collection layer to another revision, applying only the
//! delta between the installed manifest and the target one.
//!
//! - **unchanged**: same archive, same FOMOD answers, same folder. Only the ledger owner
//!   changes to the new revision.
//! - **changed**: same mod, different file / `choices` / `hashes` (reinstall), or only a
//!   different phase / optional flag (a profile matter) or folder name (a rename).
//! - **added**: download and install.
//! - **removed**: delete the folder when this layer solely owns it and it still looks
//!   like what was installed; otherwise keep it as a user mod.
//!
//! Old and new mods are paired by `source.tag`, then `(modId, fileId)`, then `md5`,
//! then `modId` alone (Vortex re-issues tags on every revision). Nothing is written
//! before the plan is confirmed, and folder deletes and renames run only after every
//! download and install has succeeded.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use serde_json::{json, Value};

use crate::archive_inspect::run_inspect;
use crate::auth;
use crate::build::DEFAULT_MO2_VERSION;
use crate::categories;
use crate::create::{
    download_failures, inspect_failures, install_failures, migrate_instance, migrate_legacy_instance, profile_is_current, read_json_obj, relative_posix,
    render_profile, LayerPaths, Paths, STAGE_FILES,
};
use crate::downloader::{run_download, DownloadOptions};
use crate::installer::{rmtree, run_install, stamp_owner, InstallEntry, InstallFile, InstallOptions};
use crate::ledger::{self, Layer, Ledger, SkippedMod};
use crate::manifest::{fetch_manifest, load_manifest, Manifest, Mod};
use crate::naming::assign_folder_names;
use crate::nexus::{CollectionRef, NexusClient, NOT_SIGNED_IN};
use crate::optional_mods::{self, OptionalPolicy, Selection};
use crate::profile::{instance_path, revert_ini_keys};
use crate::reporter::Reporter;
use crate::util::{read_json, write_json};

/// `meta.ini` is rewritten by every install and owner stamp, so it says nothing about
/// whether the user touched a folder.
const IGNORED_IN_MOD_DIR: &str = "meta.ini";
pub const MAX_LISTED: usize = 30;
pub const CHANGELOG_LINES: usize = 40;

// ---------------------------------------------------------------------- the delta

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeltaKind {
    Unchanged,
    Changed,
    Added,
    Removed,
}

/// What to do with a renamed mod's old folder, decided before anything is fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FolderAction {
    None,
    /// Move it to the new name; the archive did not change.
    Rename,
    /// Delete it; the mod was reinstalled under the new name.
    DropOld,
    /// Leave it for the layer that also owns it; drop our claim.
    ReleaseOld,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ModDelta {
    pub kind: DeltaKind,
    pub name: String,
    pub old_tag: String,
    pub new_tag: String,
    pub old_folder: String,
    pub new_folder: String,
    pub reasons: Vec<String>,
    pub size: u64,
    pub md5: String,
    pub needs_install: bool,
    pub folder_action: FolderAction,
}

impl ModDelta {
    fn new(kind: DeltaKind, name: String) -> Self {
        Self {
            kind,
            name,
            old_tag: String::new(),
            new_tag: String::new(),
            old_folder: String::new(),
            new_folder: String::new(),
            reasons: vec![],
            size: 0,
            md5: String::new(),
            needs_install: false,
            folder_action: FolderAction::None,
        }
    }

    pub fn renamed(&self) -> bool {
        !self.old_folder.is_empty() && !self.new_folder.is_empty() && self.old_folder != self.new_folder
    }

    pub fn label(&self) -> String {
        if self.kind == DeltaKind::Changed && self.renamed() {
            format!("{} -> {}", self.old_folder, self.new_folder)
        } else {
            self.name.clone()
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ManifestDiff {
    pub unchanged: Vec<ModDelta>,
    pub changed: Vec<ModDelta>,
    pub added: Vec<ModDelta>,
    pub removed: Vec<ModDelta>,
}

impl ManifestDiff {
    fn installing(&self) -> impl Iterator<Item = &ModDelta> {
        self.changed.iter().chain(&self.added).filter(|d| d.needs_install)
    }

    /// New-manifest tags that have to be downloaded, inspected and installed.
    pub fn install_tags(&self) -> HashSet<String> {
        self.installing().filter(|d| !d.new_tag.is_empty()).map(|d| d.new_tag.clone()).collect()
    }

    pub fn download_bytes(&self) -> u64 {
        self.installing().map(|d| d.size).sum()
    }

    pub fn counts(&self) -> [(&'static str, usize); 4] {
        [
            ("unchanged", self.unchanged.len()),
            ("changed", self.changed.len()),
            ("added", self.added.len()),
            ("removed", self.removed.len()),
        ]
    }
}

fn tag_of(m: &Mod) -> String {
    m.tag_or_name().to_owned()
}

fn md5_of(m: &Mod) -> String {
    m.source.md5.clone().unwrap_or_default().to_lowercase()
}

/// Pair the two manifests' mods: tag, `(modId, fileId)`, md5, then modId. Each old mod
/// is claimed once. Returns `(pairs, added, removed)`.
pub fn match_old_mods(old: &[Mod], new: &[Mod]) -> (Vec<(usize, usize)>, Vec<usize>, Vec<usize>) {
    let mut by_tag: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_modfile: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    let mut by_md5: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_modid: HashMap<i64, Vec<usize>> = HashMap::new();
    for (i, m) in old.iter().enumerate() {
        if let Some(tag) = m.source.tag.as_deref().filter(|tag| !tag.is_empty()) {
            by_tag.entry(tag.to_owned()).or_default().push(i);
        }
        if let (Some(a), Some(b)) = (m.source.mod_id, m.source.file_id) {
            by_modfile.entry((a, b)).or_default().push(i);
        }
        let h = md5_of(m);
        if !h.is_empty() {
            by_md5.entry(h).or_default().push(i);
        }
        if let Some(a) = m.source.mod_id {
            by_modid.entry(a).or_default().push(i);
        }
    }
    let empty = Vec::new();
    let mut used = vec![false; old.len()];
    let mut pairs = Vec::new();
    let mut added = Vec::new();
    for (j, m) in new.iter().enumerate() {
        let buckets = [
            m.source.tag.as_ref().and_then(|tag| by_tag.get(tag)).unwrap_or(&empty),
            match (m.source.mod_id, m.source.file_id) {
                (Some(a), Some(b)) => by_modfile.get(&(a, b)).unwrap_or(&empty),
                _ => &empty,
            },
            by_md5.get(&md5_of(m)).unwrap_or(&empty),
            m.source.mod_id.and_then(|a| by_modid.get(&a)).unwrap_or(&empty),
        ];
        match buckets.iter().flat_map(|b| b.iter()).find(|&&i| !used[i]) {
            Some(&i) => {
                used[i] = true;
                pairs.push((i, j));
            }
            None => added.push(j),
        }
    }
    let removed = (0..old.len()).filter(|&i| !used[i]).collect();
    (pairs, added, removed)
}

/// Python-style truthiness: `None`, null, `{}`, `[]`, `""`, `0` and `false` are empty.
fn non_empty(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    })
}

fn fmt_opt(v: Option<i64>) -> String {
    v.map_or("None".into(), |v| v.to_string())
}

/// Why `old` and `new` differ, and whether that costs a reinstall.
fn reasons(old: &Mod, new: &Mod) -> (Vec<String>, bool) {
    let mut r = Vec::new();
    let mut reinstall = false;
    if old.source.file_id != new.source.file_id {
        r.push(format!("file {} -> {}", fmt_opt(old.source.file_id), fmt_opt(new.source.file_id)));
        reinstall = true;
    }
    if md5_of(old) != md5_of(new) {
        if !reinstall {
            r.push("archive changed".into());
        }
        reinstall = true;
    }
    if non_empty(old.choices.as_ref()) != non_empty(new.choices.as_ref()) {
        r.push("FOMOD choices changed".into());
        reinstall = true;
    }
    let hashes = |m: &Mod| serde_json::to_value(&m.hashes).unwrap_or(Value::Null);
    if non_empty(Some(&hashes(old))) != non_empty(Some(&hashes(new))) {
        r.push("file list changed".into());
        reinstall = true;
    }
    if old.phase != new.phase {
        r.push(format!("phase {} -> {}", old.phase, new.phase));
    }
    if old.optional != new.optional {
        let py = |b: bool| if b { "True" } else { "False" };
        r.push(format!("optional {} -> {}", py(old.optional), py(new.optional)));
    }
    if old.version != new.version {
        let v = |s: &str| if s.is_empty() { "?".to_string() } else { s.to_string() };
        r.push(format!("version {} -> {}", v(&old.version), v(&new.version)));
    }
    (r, reinstall)
}

/// Decide each renamed mod's old-folder fate. `exclusive` is the set of folders this
/// layer solely owns: only those may be moved or deleted.
pub fn plan_folder_actions(diff: &mut ManifestDiff, mods_dir: &Path, exclusive: &HashSet<String>) {
    for d in diff.changed.iter_mut().filter(|d| d.renamed()) {
        let ours = exclusive.contains(&d.old_folder) && mods_dir.join(&d.old_folder).is_dir();
        if !ours {
            d.needs_install = true;
            d.folder_action = FolderAction::ReleaseOld;
            d.reasons.push(format!("installed fresh (mods/{} is not ours to move)", d.old_folder));
        } else if d.needs_install {
            d.folder_action = FolderAction::DropOld;
        } else {
            d.folder_action = FolderAction::Rename;
        }
    }
}

/// Classify every mod of two revisions. `old_folders` maps old tags to their installed
/// folder; `taken` and `suffix` name the new folders exactly as the installer would.
pub fn diff_manifests(
    old_manifest: &Manifest,
    new_manifest: &Manifest,
    old_folders: &HashMap<String, String>,
    taken: Option<&HashMap<String, String>>,
    suffix: &str,
) -> ManifestDiff {
    let new_folders = assign_folder_names(&new_manifest.mods, taken, suffix);
    let fallback_old = assign_folder_names(&old_manifest.mods, None, "");
    diff_mods(&old_manifest.mods, &new_manifest.mods, old_folders, &fallback_old, &new_folders)
}

fn diff_mods(
    old_mods: &[Mod],
    new_mods: &[Mod],
    old_folders: &HashMap<String, String>,
    fallback_old: &HashMap<String, String>,
    new_folders: &HashMap<String, String>,
) -> ManifestDiff {
    let old_folder_of = |m: &Mod| {
        let t = tag_of(m);
        old_folders
            .get(&t)
            .filter(|f| !f.is_empty())
            .or_else(|| fallback_old.get(&t))
            .cloned()
            .unwrap_or_default()
    };
    let (mut pairs, added, removed) = match_old_mods(old_mods, new_mods);
    pairs.sort_by_key(|p| p.1);
    let mut diff = ManifestDiff::default();
    for (i, j) in pairs {
        let (old, new) = (&old_mods[i], &new_mods[j]);
        let new_tag = tag_of(new);
        let (of, nf) = (old_folder_of(old), new_folders.get(&new_tag).cloned().unwrap_or_default());
        let (mut r, reinstall) = reasons(old, new);
        if !of.is_empty() && !nf.is_empty() && of != nf {
            r.push(format!("renamed: {of} -> {nf}"));
        }
        let kind = if r.is_empty() { DeltaKind::Unchanged } else { DeltaKind::Changed };
        let mut d = ModDelta::new(kind, if new.name.is_empty() { old.name.clone() } else { new.name.clone() });
        d.old_tag = tag_of(old);
        d.new_tag = new_tag;
        d.old_folder = of;
        d.new_folder = nf;
        d.reasons = r;
        d.size = new.source.file_size.unwrap_or(0).max(0) as u64;
        d.md5 = md5_of(new);
        d.needs_install = reinstall;
        if kind == DeltaKind::Changed {
            diff.changed.push(d)
        } else {
            diff.unchanged.push(d)
        }
    }
    for j in added {
        let new = &new_mods[j];
        let mut d = ModDelta::new(DeltaKind::Added, new.name.clone());
        d.new_tag = tag_of(new);
        d.new_folder = new_folders.get(&d.new_tag).cloned().unwrap_or_default();
        d.reasons = vec!["new in this revision".into()];
        d.size = new.source.file_size.unwrap_or(0).max(0) as u64;
        d.md5 = md5_of(new);
        d.needs_install = true;
        diff.added.push(d);
    }
    for i in removed {
        let old = &old_mods[i];
        let mut d = ModDelta::new(DeltaKind::Removed, old.name.clone());
        d.old_tag = tag_of(old);
        d.old_folder = old_folder_of(old);
        d.reasons = vec!["gone from this revision".into()];
        d.md5 = md5_of(old);
        diff.removed.push(d);
    }
    diff
}

// --------------------------------------------------- "has the user been in here?"

fn mod_files(dir: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && !e.file_name().to_string_lossy().eq_ignore_ascii_case(IGNORED_IN_MOD_DIR))
}

fn as_epoch(stamp: &str) -> Option<f64> {
    if stamp.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(stamp) {
        return Some(dt.timestamp_micros() as f64 / 1e6);
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"]
        .iter()
        .find_map(|f| chrono::NaiveDateTime::parse_from_str(stamp, f).ok())
        .map(|n| n.and_utc().timestamp_micros() as f64 / 1e6)
}

/// Why `mod_dir` no longer looks like what was installed, or `""` if it still does:
/// more files than install.json recorded, or a file newer than the layer's install
/// (extraction restores archive timestamps, so untouched folders hold old files).
pub fn looks_user_modified(mod_dir: &Path, recorded_files: Option<usize>, since: &str) -> String {
    if !mod_dir.is_dir() {
        return String::new();
    }
    let actual = mod_files(mod_dir).count();
    if let Some(rec) = recorded_files.filter(|r| *r > 0) {
        if actual > rec {
            return format!("{} file(s) more than the install recorded ({actual} vs {rec})", actual - rec);
        }
    }
    if let Some(epoch) = as_epoch(since) {
        let newest = mod_files(mod_dir)
            .filter_map(|e| e.metadata().ok()?.modified().ok())
            .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .fold(0.0, f64::max);
        if newest > epoch {
            return format!("contains file(s) modified after the layer was installed ({since})");
        }
    }
    String::new()
}

// ------------------------------------------------------------------- the plan

fn mb(size: u64) -> String {
    if (size as f64) < 1e9 {
        format!("{:.1} MB", size as f64 / 1e6)
    } else {
        format!("{:.2} GB", size as f64 / 1e9)
    }
}

/// Unified diff (one line of context) between two texts, like Python's difflib.
pub fn unified_diff(a: &[&str], b: &[&str], from: &str, to: &str, context: usize) -> Vec<String> {
    let (n, m) = (a.len(), b.len());
    // LCS table, filled from the end so matching walks forward.
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    // Edit script: (op, a_index, b_index) with op ' ', '-', '+'.
    let mut ops: Vec<(char, usize, usize)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            ops.push((' ', i, j));
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[i + 1][j] >= lcs[i][j + 1]) {
            // Deletions before insertions, as difflib prints them.
            ops.push(('-', i, j));
            i += 1;
        } else {
            ops.push(('+', i, j));
            j += 1;
        }
    }
    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, o)| o.0 != ' ').map(|(k, _)| k).collect();
    if changed.is_empty() {
        return vec![];
    }
    // Group changes whose context windows touch.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for &k in &changed {
        let (lo, hi) = (k.saturating_sub(context), (k + context).min(ops.len() - 1));
        match groups.last_mut() {
            Some(g) if lo <= g.1 + 1 => g.1 = g.1.max(hi),
            _ => groups.push((lo, hi)),
        }
    }
    let range = |start: usize, len: usize| match len {
        1 => format!("{}", start + 1),
        0 => format!("{start},0"),
        _ => format!("{},{len}", start + 1),
    };
    let mut out = vec![format!("--- {from}"), format!("+++ {to}")];
    for (lo, hi) in groups {
        let slice = &ops[lo..=hi];
        let a_start = slice[0].1;
        let b_start = slice[0].2;
        let a_len = slice.iter().filter(|o| o.0 != '+').count();
        let b_len = slice.iter().filter(|o| o.0 != '-').count();
        out.push(format!("@@ -{} +{} @@", range(a_start, a_len), range(b_start, b_len)));
        for &(op, ai, bj) in slice {
            out.push(match op {
                '+' => format!("+{}", b[bj]),
                '-' => format!("-{}", a[ai]),
                _ => format!(" {}", a[ai]),
            });
        }
    }
    out
}

fn install_instructions(m: &Manifest) -> String {
    m.info.extra.get("installInstructions").and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn instructions_diff(old: &Manifest, new: &Manifest, old_rev: i64, new_rev: i64) -> Vec<String> {
    let (o, n) = (install_instructions(old), install_instructions(new));
    let (ol, nl): (Vec<&str>, Vec<&str>) = (o.lines().collect(), n.lines().collect());
    if ol == nl {
        return vec![];
    }
    unified_diff(&ol, &nl, &format!("revision {old_rev}"), &format!("revision {new_rev}"), 1)
}

/// Inputs for [`render_plan`].
pub struct PlanContext<'a> {
    pub slug: &'a str,
    pub name: &'a str,
    pub old_revision: i64,
    pub new_revision: i64,
    pub latest_revision: Option<i64>,
    pub changelog: Option<&'a Value>,
    pub instructions_diff: &'a [String],
    pub already_downloaded: usize,
    pub keep_notes: &'a HashMap<String, String>,
}

/// The plan shown before an update is applied. Pure: touches nothing on disk.
pub fn render_plan(diff: &ManifestDiff, c: &PlanContext) -> Vec<String> {
    let mut target = c.new_revision.to_string();
    if c.latest_revision == Some(c.new_revision) {
        target.push_str(" (latest published)");
    }
    let mut lines = vec![
        format!("collection:  {} ({})", c.name, c.slug),
        format!("installed:   revision {}", c.old_revision),
        format!("target:      revision {target}"),
        String::new(),
        format!("mods: {}", diff.counts().iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", ")),
    ];
    if let Some(cl) = c.changelog {
        let desc = cl.get("description").and_then(Value::as_str).unwrap_or("").trim();
        if !desc.is_empty() {
            let rev = cl.get("revisionNumber").map(|v| v.to_string()).unwrap_or_else(|| c.new_revision.to_string());
            let at = cl
                .get("createdAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            lines.push(String::new());
            lines.push(format!("changelog for revision {rev}{at}:"));
            let body: Vec<&str> = desc.lines().collect();
            lines.extend(body.iter().take(CHANGELOG_LINES).map(|l| format!("  {l}")));
            if body.len() > CHANGELOG_LINES {
                lines.push(format!("  ... +{} more line(s)", body.len() - CHANGELOG_LINES));
            }
        }
    }
    if !c.instructions_diff.is_empty() {
        lines.push(String::new());
        lines.push("install instructions changed:".into());
        lines.extend(c.instructions_diff.iter().take(CHANGELOG_LINES).map(|l| format!("  {}", l.trim_end())));
        if c.instructions_diff.len() > CHANGELOG_LINES {
            lines.push(format!("  ... +{} more line(s)", c.instructions_diff.len() - CHANGELOG_LINES));
        }
    }
    let mut block = |title: &str, deltas: &[ModDelta], marker: char| {
        if deltas.is_empty() {
            return;
        }
        lines.push(String::new());
        lines.push(format!("{title} ({}):", deltas.len()));
        for d in deltas.iter().take(MAX_LISTED) {
            let note = if d.reasons.is_empty() {
                String::new()
            } else {
                format!("  [{}]", d.reasons.join("; "))
            };
            let key = if d.old_folder.is_empty() { &d.new_folder } else { &d.old_folder };
            let extra = c.keep_notes.get(key).map(|e| format!("  {e}")).unwrap_or_default();
            lines.push(format!("  {marker} {}{note}{extra}", d.label()));
        }
        if deltas.len() > MAX_LISTED {
            lines.push(format!("  ... +{} more", deltas.len() - MAX_LISTED));
        }
    };
    block("added", &diff.added, '+');
    block("changed", &diff.changed, '~');
    block("removed", &diff.removed, '-');
    let to_fetch = diff.install_tags().len();
    lines.push(String::new());
    let already = if c.already_downloaded > 0 {
        format!(" ({} already in downloads/)", c.already_downloaded)
    } else {
        String::new()
    };
    lines.push(format!("download:    {to_fetch} archive(s), up to {}{already}", mb(diff.download_bytes())));
    lines.push(format!("reinstall:   {to_fetch} mod folder(s)"));
    let renames = diff.changed.iter().filter(|d| d.renamed()).count();
    if renames > 0 {
        lines.push(format!("rename:      {renames} mod folder(s)"));
    }
    let delete = diff.removed.iter().filter(|d| !c.keep_notes.contains_key(&d.old_folder)).count();
    lines.push(format!("delete:      {delete} mod folder(s)"));
    lines
}

// ---------------------------------------------------------------- stage JSON rows

fn rows_by_tag(path: &Path) -> (serde_json::Map<String, Value>, Vec<(String, Value)>) {
    let data = read_json_obj(path).unwrap_or_default();
    let rows = data
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let t = match e.get("tag") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            let key = if t.is_empty() { e.get("name")?.as_str()?.to_owned() } else { t };
            (!key.is_empty()).then(|| (key, e.clone()))
        })
        .collect();
    (data, rows)
}

fn retag(mut row: Value, tag: &str) -> Value {
    if let Value::Object(m) = &mut row {
        m.insert("tag".into(), Value::String(tag.into()));
    }
    row
}

/// Carry an install.json row onto the new revision without reinstalling. With
/// `file_identity` off the row keeps the md5/ids of the archive actually unpacked.
fn refresh_entry(entry: &InstallEntry, m: &Mod, folder: &str, file_identity: bool) -> InstallEntry {
    let mut out = entry.clone();
    if !m.name.is_empty() {
        out.name = m.name.clone();
    }
    if !folder.is_empty() {
        out.folder = folder.into();
    }
    out.tag = tag_of(m);
    if file_identity {
        if let Some(h) = m.source.md5.as_deref().filter(|h| !h.is_empty()) {
            out.md5 = h.into();
        }
        out.mod_id = m.source.mod_id.or(entry.mod_id);
        out.file_id = m.source.file_id.or(entry.file_id);
    }
    out.phase = m.phase;
    out.optional = m.optional;
    out
}

// --------------------------------------------------------------------- the update

/// The user's answer to "apply this update?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Yes,
    No,
    /// Nobody there to ask.
    NoTty,
}

/// Options for [`run_update`].
pub struct UpdateOptions<'a> {
    pub instance: PathBuf,
    pub layer: Option<String>,
    /// Target revision; `None` is the latest published.
    pub to: Option<i64>,
    pub dry_run: bool,
    pub yes: bool,
    pub jobs: usize,
    pub allow_missing: bool,
    pub skip_errors: bool,
    pub purge_old: bool,
    pub choices_overrides: Option<PathBuf>,
    pub optional: OptionalPolicy,
    /// Also look here for files the user downloaded by hand (`--manual-dir`).
    pub manual_dir: Option<PathBuf>,
    /// Asked after the plan is shown, unless `yes` is set.
    pub confirm: Option<&'a (dyn Fn() -> Confirm + Sync)>,
}

impl UpdateOptions<'_> {
    pub fn new(instance: impl Into<PathBuf>) -> Self {
        Self {
            instance: instance.into(),
            layer: None,
            to: None,
            dry_run: false,
            yes: false,
            jobs: 4,
            allow_missing: false,
            skip_errors: false,
            purge_old: false,
            choices_overrides: None,
            optional: OptionalPolicy::Ask,
            manual_dir: None,
            confirm: None,
        }
    }
}

/// Parse `--to`: a revision number or `latest`.
pub fn parse_to(value: Option<&str>) -> std::result::Result<Option<i64>, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(v) if v.eq_ignore_ascii_case("latest") => Ok(None),
        Some(v) => v
            .parse()
            .map(Some)
            .map_err(|_| format!("--to must be a revision number or 'latest', not '{v}'")),
    }
}

/// What [`run_update`] did.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct UpdateOutcome {
    pub code: i32,
    pub plan: Vec<String>,
    pub diff: Option<ManifestDiff>,
    pub new_revision: Option<i64>,
    pub skipped: Vec<SkippedMod>,
}

fn pick_layer(led: &Ledger, slug: Option<&str>, rep: &dyn Reporter) -> Option<usize> {
    let layers = &led.data.layers;
    let known = || layers.iter().map(|l| format!("{}@{}", l.slug, l.revision)).collect::<Vec<_>>().join(", ");
    if layers.is_empty() {
        rep.warn("this instance has no collection layer to update");
        return None;
    }
    if let Some(s) = slug.filter(|s| !s.is_empty()) {
        let i = layers.iter().position(|l| l.slug == s);
        if i.is_none() {
            rep.warn(&format!("{s} is not a layer of this instance (layers: {})", known()));
        }
        return i;
    }
    if layers.len() == 1 {
        return Some(0);
    }
    rep.warn(&format!("this instance has {} layers ({}); pass --layer <slug>", layers.len(), known()));
    None
}

/// md5s of archives already in the downloads folder, from every layer's downloads.json.
fn downloaded_md5s(out: &Path, led: &Ledger) -> HashSet<String> {
    let mut have = HashSet::new();
    for l in &led.data.layers {
        let Some(p) = l.files.get("downloads").and_then(|r| instance_path(out, r)).filter(|p| p.exists()) else {
            continue;
        };
        let data = read_json_obj(&p).unwrap_or_default();
        for e in data.get("entries").and_then(Value::as_array).into_iter().flatten() {
            let md5 = e.get("md5").and_then(Value::as_str).unwrap_or("");
            let path = e.get("path").and_then(Value::as_str).unwrap_or("");
            if !md5.is_empty() && !path.is_empty() && Path::new(path).exists() {
                have.insert(md5.to_lowercase());
            }
        }
    }
    have
}

fn collection_ref(led: &Ledger, slug: &str) -> Result<CollectionRef> {
    let domain = led.data.game.domain.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| "x".into());
    Ok(CollectionRef::parse(&format!("https://www.nexusmods.com/games/{domain}/collections/{slug}"))?)
}

/// Move a layer to another revision, applying only the delta.
pub fn run_update(opts: &UpdateOptions, rep: &dyn Reporter) -> UpdateOutcome {
    let mut outcome = UpdateOutcome::default();
    match update_inner(opts, rep, &mut outcome) {
        Ok(code) => outcome.code = code,
        Err(e) => {
            rep.warn(&format!("{e:#}"));
            outcome.code = 1;
        }
    }
    outcome
}

fn update_optional_defaults(old: &[Mod], new: &[Mod], previous: &Selection) -> Selection {
    let (matches, _, _) = match_old_mods(old, new);
    matches
        .into_iter()
        .filter(|&(i, j)| new[j].optional && optional_mods::includes(i, &old[i], previous))
        .map(|(_, j)| j)
        .collect()
}

fn update_inner(opts: &UpdateOptions, rep: &dyn Reporter, outcome: &mut UpdateOutcome) -> Result<i32> {
    let started = Instant::now();
    let paths = Paths::for_instance(&opts.instance);
    migrate_legacy_instance(&paths, rep);
    if !paths.out.join(ledger::LEDGER_NAME).exists() {
        rep.warn(&format!("{} is not a c2mo2 instance ({} not found)", paths.out.display(), ledger::LEDGER_NAME));
        return Ok(2);
    }
    let Some(auth) = auth::default_api_key() else {
        rep.warn(NOT_SIGNED_IN);
        return Ok(2);
    };
    let mut led = Ledger::load(&paths.out);
    migrate_instance(&paths, &mut led, rep);
    let Some(pos) = pick_layer(&led, opts.layer.as_deref(), rep) else {
        return Ok(2);
    };
    let layer: Layer = led.data.layers[pos].clone();
    let slug = layer.slug.clone();
    let old_revision = layer.revision;
    let old_owner = layer.owner();
    let is_base = pos == 0;
    let cref = collection_ref(&led, &slug)?;

    // -- resolve the target revision
    rep.stage("resolve", None);
    let client = NexusClient::new(Some(auth));
    let (info, latest) = match client.revision_info(&cref, opts.to).and_then(|i| Ok((i, client.latest_revision(&cref)?))) {
        Ok(v) => v,
        Err(e) => {
            rep.warn(&format!("could not resolve the target revision: {e}"));
            return Ok(1);
        }
    };
    let new_revision = info.revision_number;
    outcome.new_revision = Some(new_revision);
    let latest_s = latest.map_or("None".to_string(), |l| l.to_string());
    rep.log(&format!("{} ({slug}): installed {old_revision}, latest published {latest_s}", info.name));
    if new_revision == old_revision {
        rep.done("update", &format!("{slug} is already at revision {new_revision}; nothing to do"));
        return Ok(0);
    }
    if let Some(l) = latest {
        if new_revision < l && opts.to.is_none() {
            rep.warn(&format!("target revision {new_revision} is not the latest ({l})"));
        }
    }
    if new_revision < old_revision {
        rep.warn(&format!(
            "revision {new_revision} is older than the installed {old_revision}: this is a downgrade, applied as a delta like any other"
        ));
    }

    // -- manifests
    rep.stage("fetch", None);
    let Some(old_manifest_path) = instance_path(&paths.out, &layer.manifest).filter(|p| p.exists()) else {
        rep.warn(&format!("the installed revision's manifest is missing ({})", layer.manifest));
        return Ok(2);
    };
    let new_manifest_path = match fetch_manifest(&client, &cref, Some(new_revision), &paths.collections(), Some(info.clone())) {
        Ok((_, p)) => p,
        Err(e) => {
            rep.warn(&format!("could not fetch revision {new_revision}: {e:#}"));
            return Ok(1);
        }
    };
    let mut old_manifest = load_manifest(&old_manifest_path)?;
    let mut new_manifest = load_manifest(&new_manifest_path)?;
    rep.done("fetch", &format!("revision {new_revision} manifest -> {}", new_manifest_path.display()));

    let lp_old = LayerPaths::new(&paths, &slug, old_revision);
    let lp_new = LayerPaths::new(&paths, &slug, new_revision);
    let old_selection: Selection = if lp_old.optional_mods_json().exists() {
        read_json(&lp_old.optional_mods_json())?
    } else {
        // Existing instances predate opt-ins and included every optional archive.
        optional_mods::all(&old_manifest.mods)
    };
    let selection_file = lp_new.optional_mods_json();
    let new_selection: Selection = if selection_file.exists() {
        rep.log("Using the optional mod choices already recorded for this layer and revision.");
        read_json(&selection_file)?
    } else {
        let defaults = update_optional_defaults(&old_manifest.mods, &new_manifest.mods, &old_selection);
        optional_mods::select(&new_manifest.mods, &defaults, opts.optional, rep)?
    };

    if !lp_new.categories_json().exists() {
        let domain = new_manifest.domain().or(led.data.game.domain.clone()).unwrap_or_default();
        categories::prepare_layer(
            &client,
            &domain,
            &slug,
            new_revision,
            Some(&new_manifest),
            &lp_new.categories_json(),
            Some(&paths.out),
            rep,
        );
    }
    let old_install: InstallFile = read_json(&lp_old.install_json())?;

    // -- the delta
    let old_entries: HashMap<String, InstallEntry> = old_install
        .entries
        .iter()
        .map(|e| (if e.tag.is_empty() { e.name.clone() } else { e.tag.clone() }, e.clone()))
        .collect();
    let old_folders: HashMap<String, String> = old_entries.iter().map(|(t, e)| (t.clone(), e.folder.clone())).collect();
    // Folders this layer alone owns may be reused and renamed; the rest are "taken".
    let mine: HashSet<String> = led.mods_owned_only_by(&old_owner).into_iter().collect();
    let taken: HashMap<String, String> = led
        .data
        .mods
        .iter()
        .filter(|(f, _)| !mine.contains(*f))
        .map(|(f, r)| (f.clone(), r.md5.clone()))
        .collect();
    let suffix = if is_base { String::new() } else { slug.clone() };
    let fallback_old = assign_folder_names(&old_manifest.mods, None, "");
    let new_folders = assign_folder_names(&new_manifest.mods, Some(&taken), &suffix);
    optional_mods::retain_selected(&mut old_manifest, &old_selection);
    optional_mods::retain_selected(&mut new_manifest, &new_selection);
    let mut diff = diff_mods(&old_manifest.mods, &new_manifest.mods, &old_folders, &fallback_old, &new_folders);
    plan_folder_actions(&mut diff, &paths.mods(), &mine);

    // -- removals: is the folder still ours to delete?
    let since = layer.updated.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| layer.added.clone());
    let mut keep_notes: HashMap<String, String> = HashMap::new();
    for d in &mut diff.removed {
        // Only release the recorded folder. A name inferred from the manifest may
        // belong to another selected mod if this entry never finished installing.
        if !old_entries.get(&d.old_tag).is_some_and(|entry| !entry.failed() && entry.folder == d.old_folder)
            || !led.owners_of(&d.old_folder).contains(&old_owner)
        {
            d.old_folder.clear();
        }
    }
    for d in diff.removed.iter().filter(|d| !d.old_folder.is_empty()) {
        let others: Vec<String> = led.owners_of(&d.old_folder).into_iter().filter(|o| *o != old_owner).collect();
        if !others.is_empty() {
            keep_notes.insert(d.old_folder.clone(), format!("(kept: also owned by {})", others.join(", ")));
            continue;
        }
        let recorded = old_entries.get(&d.old_tag).map(|e| e.file_count);
        let why = looks_user_modified(&paths.mods().join(&d.old_folder), recorded, &since);
        if !why.is_empty() {
            keep_notes.insert(d.old_folder.clone(), format!("(KEPT as a user mod: {why})"));
        }
    }

    let changelog = client.collection_changelog(&cref, Some(new_revision)).ok().flatten();
    let have = downloaded_md5s(&paths.out, &led);
    let already = diff.installing().filter(|d| have.contains(&d.md5)).count();
    let idiff = instructions_diff(&old_manifest, &new_manifest, old_revision, new_revision);
    let plan = render_plan(
        &diff,
        &PlanContext {
            slug: &slug,
            name: &info.name,
            old_revision,
            new_revision,
            latest_revision: latest,
            changelog: changelog.as_ref(),
            instructions_diff: &idiff,
            already_downloaded: already,
            keep_notes: &keep_notes,
        },
    );
    rep.stage("plan", None);
    for l in &plan {
        rep.log(l);
    }
    outcome.plan = plan;
    outcome.diff = Some(diff.clone());

    if opts.dry_run {
        rep.done(
            "update",
            &format!(
                "dry run: nothing in {} was changed (revision {new_revision}'s manifest was cached for the diff)",
                paths.out.file_name().unwrap_or_default().to_string_lossy()
            ),
        );
        return Ok(0);
    }
    let answer = if opts.yes {
        Confirm::Yes
    } else if let Some(ask) = opts.confirm {
        ask()
    } else {
        rep.warn("not running on a terminal: pass --yes to apply this plan (or --dry-run)");
        Confirm::NoTty
    };
    if answer != Confirm::Yes {
        rep.done("update", "cancelled; nothing was changed");
        return Ok(if answer == Confirm::No { 0 } else { 2 });
    }

    write_json(&selection_file, &new_selection)?;

    // -- download / inspect / install the delta
    let install_tags = diff.install_tags();
    let mut skipped: Vec<SkippedMod> = Vec::new();
    let skip = opts.skip_errors;
    let mut install_failed_names: HashSet<String> = HashSet::new();
    let mut fresh_downloads: HashMap<String, Value> = HashMap::new();
    let mut fresh_inspect: HashMap<String, Value> = HashMap::new();
    let mut fresh_install: HashMap<String, InstallEntry> = HashMap::new();

    let prefix = lp_new.prefix();
    let tmp = |k: &str| paths.stage().join(format!("{prefix}.delta-{k}.json"));
    let (tmp_downloads, tmp_inspect, tmp_install) = (tmp("downloads"), tmp("inspect"), tmp("install"));
    let scratch = [&tmp_downloads, &tmp_inspect, &tmp_install];
    let skip_mod = |skipped: &mut Vec<SkippedMod>, name: &str, stage: &str, reason: &str| {
        rep.warn(&format!("  {name}: {reason}"));
        skipped.push(SkippedMod {
            name: name.into(),
            stage: stage.into(),
            reason: reason.into(),
        });
    };

    if !install_tags.is_empty() {
        rep.stage("download", None);
        let downloads = paths.downloads();
        let dopts = DownloadOptions {
            manifest_path: &new_manifest_path,
            out_dir: &downloads,
            jobs: opts.jobs,
            limit: None,
            include_optional: true,
            selected_optional: Some(&new_selection),
            json_path: Some(&tmp_downloads),
            only_tags: Some(&install_tags),
            manual_dir: opts.manual_dir.as_deref(),
        };
        match run_download(&client, &dopts, rep) {
            Err(e) => {
                rep.warn(&format!("download failed: {e:#}"));
                return Ok(1);
            }
            Ok((_, true)) => {}
            Ok((_, false)) => {
                let failures = download_failures(&tmp_downloads);
                if !failures.allowed(opts.allow_missing, skip) {
                    for (name, reason) in failures.unavailable.iter().filter(|(_, r)| r.starts_with("manual download")) {
                        rep.warn(&format!("{name}: {reason}"));
                    }
                    rep.warn("one or more archives failed to download; nothing was changed");
                    return Ok(1);
                }
                let flag = if failures.unavailable.is_empty() && failures.mismatched.is_empty() {
                    "skipped when asked"
                } else if skip {
                    "--skip-errors"
                } else {
                    "--allow-missing"
                };
                rep.warn(&format!("{} archive(s) skipped ({flag}):", failures.count()));
                for (n, e) in failures.all() {
                    skip_mod(&mut skipped, &n, "download", &e);
                }
            }
        }
        rep.stage("inspect", None);
        match run_inspect(&tmp_downloads, Some(&tmp_inspect), opts.jobs, rep) {
            Err(e) => {
                rep.warn(&format!("inspect failed: {e:#}; nothing was changed"));
                return Ok(1);
            }
            Ok((_, 0)) => {}
            Ok(_) => {
                let failures = inspect_failures(&tmp_inspect);
                if !skip || failures.is_empty() {
                    rep.warn("one or more archives could not be listed; nothing was changed");
                    return Ok(1);
                }
                rep.warn(&format!("{} archive(s) could not be listed; skipped (--skip-errors):", failures.len()));
                for (n, e) in &failures {
                    skip_mod(&mut skipped, n, "inspect", e);
                }
            }
        }
        fresh_downloads = rows_by_tag(&tmp_downloads).1.into_iter().collect();
        fresh_inspect = rows_by_tag(&tmp_inspect).1.into_iter().collect();
    }

    let new_owner = ledger::collection_owner(&slug, new_revision);
    if !install_tags.is_empty() && tmp_inspect.exists() {
        rep.stage("install", None);
        let iopts = InstallOptions {
            inspect_json: tmp_inspect.clone(),
            manifest: Some(new_manifest_path.clone()),
            mods_dir: Some(paths.mods()),
            game_path: led.data.game.source_path.clone().filter(|s| !s.is_empty()).map(PathBuf::from),
            jobs: opts.jobs,
            force: true,
            out: Some(tmp_install.clone()),
            owner: Some(new_owner.clone()),
            categories_json: Some(lp_new.categories_json()),
            choices_overrides: opts.choices_overrides.clone(),
            taken_folders: Some(taken.clone()),
            folder_suffix: suffix.clone(),
            ..Default::default()
        };
        match run_install(&iopts, rep) {
            Err(e) => {
                rep.warn(&format!("install failed: {e:#}; the ledger and the profile were left as they were"));
                return Ok(1);
            }
            Ok((_, _, 0)) => {}
            Ok(_) => {
                let failures = install_failures(&tmp_install);
                if !skip || failures.is_empty() {
                    rep.warn(&format!(
                        "one or more mods failed to install (see {}); the ledger and the profile were left as they were",
                        tmp_install.file_name().unwrap_or_default().to_string_lossy()
                    ));
                    return Ok(1);
                }
                rep.warn(&format!("{} mod(s) failed to install; skipped (--skip-errors):", failures.len()));
                for (n, e) in &failures {
                    skip_mod(&mut skipped, n, "install", e);
                    install_failed_names.insert(n.clone());
                }
            }
        }
        let fi: InstallFile = read_json(&tmp_install).unwrap_or_default();
        // A failed entry must not replace the old row: the folder is still whatever the
        // previous revision installed (or nothing, for a new mod).
        fresh_install = fi
            .entries
            .into_iter()
            .filter(|e| !e.tag.is_empty() && !e.failed())
            .map(|e| (e.tag.clone(), e))
            .collect();
    }

    // -- folder renames and deletions, only now that every install has succeeded
    let mods = paths.mods();
    let mut renamed: Vec<String> = Vec::new();
    for d in diff.changed.iter().filter(|d| d.folder_action != FolderAction::None) {
        let (src, dest) = (mods.join(&d.old_folder), mods.join(&d.new_folder));
        match d.folder_action {
            FolderAction::Rename => {
                if !src.is_dir() || dest.exists() {
                    continue;
                }
                if let Err(e) = fs::rename(&src, &dest) {
                    rep.warn(&format!("could not rename mods/{} -> {}: {e}", d.old_folder, d.new_folder));
                    continue;
                }
                renamed.push(format!("{} -> {}", d.old_folder, d.new_folder));
            }
            FolderAction::DropOld if dest.is_dir() => rmtree(&src),
            _ => {}
        }
        let remaining = led.remove_mod_owner(&d.old_folder, &old_owner);
        if !remaining.is_empty() && src.is_dir() {
            stamp_owner(&src, &remaining.join(", "));
        }
    }

    // -- removals
    let mut deleted: Vec<String> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    for d in diff.removed.iter().filter(|d| !d.old_folder.is_empty()) {
        let folder = &d.old_folder;
        let remaining = led.remove_mod_owner(folder, &old_owner);
        let target = mods.join(folder);
        if !remaining.is_empty() {
            kept.push(folder.clone());
            if target.is_dir() {
                stamp_owner(&target, &remaining.join(", "));
            }
            continue;
        }
        if keep_notes.get(folder).is_some_and(|n| n.starts_with("(KEPT")) {
            kept.push(folder.clone());
            rep.warn(&format!("mods/{folder} looks modified since it was installed; kept as a user mod"));
            continue;
        }
        rmtree(&target);
        deleted.push(folder.clone());
    }

    // -- the new revision's stage JSON
    let (old_downloads, old_download_rows) = rows_by_tag(&lp_old.downloads_json());
    let old_download_rows: HashMap<String, Value> = old_download_rows.into_iter().collect();
    let old_inspect_rows: HashMap<String, Value> = rows_by_tag(&lp_old.inspect_json()).1.into_iter().collect();
    let kept_deltas: Vec<&ModDelta> = diff.unchanged.iter().chain(&diff.changed).collect();
    let tag_map: HashMap<&str, &str> = kept_deltas
        .iter()
        .filter(|d| !d.old_tag.is_empty())
        .map(|d| (d.new_tag.as_str(), d.old_tag.as_str()))
        .collect();

    let mut downloads_out: Vec<Value> = Vec::new();
    let mut inspect_out: Vec<Value> = Vec::new();
    let mut install_out: Vec<InstallEntry> = Vec::new();
    for m in &new_manifest.mods {
        let tag = tag_of(m);
        let old_tag = tag_map.get(tag.as_str()).copied().unwrap_or("");
        if let Some(r) = fresh_downloads.get(&tag) {
            downloads_out.push(r.clone());
        } else if let Some(r) = old_download_rows.get(old_tag) {
            downloads_out.push(retag(r.clone(), &tag));
        }
        if let Some(r) = fresh_inspect.get(&tag) {
            inspect_out.push(r.clone());
        } else if let Some(r) = old_inspect_rows.get(old_tag) {
            inspect_out.push(retag(r.clone(), &tag));
        }
        if let Some(e) = fresh_install.get(&tag) {
            install_out.push(e.clone());
        } else if let Some(old) = old_entries.get(old_tag) {
            let delta = kept_deltas.iter().find(|d| d.new_tag == tag);
            let folder = delta.map(|d| d.new_folder.clone()).unwrap_or_else(|| old.folder.clone());
            // A mod we meant to reinstall but could not keeps the archive it has.
            let stale = delta.is_some_and(|d| d.needs_install);
            let mut row = refresh_entry(old, m, &folder, !stale);
            if stale {
                let note = if install_failed_names.contains(&m.name) {
                    format!("revision {new_revision}'s file failed to install (--skip-errors); mods/{folder} is whatever revision {old_revision} left there")
                } else {
                    format!(
                        "revision {new_revision} re-pinned this mod to a file Nexus would not serve; the revision {old_revision} archive is still installed"
                    )
                };
                row.warnings.push(note);
            }
            install_out.push(row);
        }
    }
    let abs = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().into_owned();
    let pick = |k: &str, fallback: Option<String>| old_downloads.get(k).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!(fallback));
    write_json(
        &lp_new.downloads_json(),
        &json!({
            "manifest": abs(&new_manifest_path),
            "domain": pick("domain", led.data.game.domain.clone()),
            "game_name": pick("game_name", led.data.game.mo2_name.clone()),
            "entries": downloads_out,
            "selected_optional": new_selection,
        }),
    )?;
    write_json(
        &lp_new.inspect_json(),
        &json!({"downloads_json": abs(&lp_new.downloads_json()), "entries": inspect_out}),
    )?;
    write_json(
        &lp_new.install_json(),
        &InstallFile {
            manifest: abs(&new_manifest_path),
            mods_dir: mods.to_string_lossy().into_owned(),
            game_name: old_install.game_name.clone(),
            entries: install_out.clone(),
        },
    )?;

    // -- ownership: every surviving folder changes hands to the new revision
    for e in install_out.iter().filter(|e| !e.folder.is_empty()) {
        let others: Vec<String> = led
            .owners_of(&e.folder)
            .into_iter()
            .filter(|o| *o != old_owner && *o != new_owner && o != ledger::USER_OWNER)
            .collect();
        led.remove_mod_owner(&e.folder, &old_owner);
        led.set_mod_owner(&e.folder, &new_owner, &e.tag, &e.md5, &e.install_mode, &e.strategy, &e.plugins);
        for o in &others {
            led.add_mod_owner(&e.folder, o);
        }
        let dir = mods.join(&e.folder);
        if dir.is_dir() {
            stamp_owner(&dir, &led.owners_of(&e.folder).join(", "));
        }
    }

    // -- INI keys the old revision set, before the new one re-applies its own
    if !layer.profile.is_empty() {
        let pdir = paths.out.join("profiles").join(&layer.profile);
        if pdir.is_dir() {
            for n in revert_ini_keys(&pdir, &led.ini_keys_of(&old_owner))? {
                rep.log(&n);
            }
        }
    }
    led.drop_ini_keys(&old_owner);

    // -- the layer record
    let name = if new_manifest.info.name.is_empty() {
        info.name.clone()
    } else {
        new_manifest.info.name.clone()
    };
    led.update_layer_revision(
        &slug,
        old_revision,
        new_revision,
        &name,
        &new_manifest.info.author,
        &relative_posix(&new_manifest_path, &paths.out),
        Some(lp_new.ledger_files()),
    );
    led.set_layer_skipped(&slug, new_revision, skipped.clone());
    led.normalise_owner_order();
    led.save()?;

    // -- profile
    let game = led.data.game.clone();
    let gp = game
        .stock_game_dir
        .clone()
        .filter(|s| !s.is_empty())
        .or(game.source_path.clone())
        .unwrap_or_default();
    let mv = led
        .data
        .mo2
        .version
        .clone()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_MO2_VERSION.into());
    let report = match render_profile(&paths, &mut led, rep, Some(&gp), &mv, "keep", "keep", "keep") {
        Ok(r) => r,
        Err(e) => {
            rep.warn(&format!("profile could not be re-rendered: {e:#}"));
            return Ok(1);
        }
    };

    // A revision that empties a phase leaves its separator folder behind; MO2 would put
    // the unlisted folder back on the next launch, so an empty one nobody owns goes.
    let now_seps = led.separator_folders();
    let mut was: Vec<&String> = layer.separators.iter().filter(|s| !now_seps.contains(*s)).collect();
    was.sort();
    let mut dropped_separators: Vec<String> = Vec::new();
    for name in was {
        let dir = mods.join(name);
        if !dir.is_dir() {
            continue;
        }
        let non_meta = walkdir::WalkDir::new(&dir)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
            .any(|e| !e.file_name().to_string_lossy().eq_ignore_ascii_case("meta.ini"));
        if non_meta {
            rep.warn(&format!("mods/{name} is no longer a separator this instance uses, but is not empty"));
            continue;
        }
        rmtree(&dir);
        dropped_separators.push(name.clone());
    }

    // -- tidy up
    for p in &scratch {
        let _ = fs::remove_file(p);
    }
    let mut stale_files: Vec<String> = Vec::new();
    for (key, _) in STAGE_FILES {
        let p = paths.stage().join(format!("{}.{key}.json", lp_old.prefix()));
        if p.exists() && fs::remove_file(&p).is_ok() {
            stale_files.push(p.file_name().unwrap_or_default().to_string_lossy().into_owned());
        }
    }
    let old_dir = paths.collections().join(&slug).join(old_revision.to_string());
    let purged = opts.purge_old.then(|| {
        rmtree(&old_dir);
        old_dir.display().to_string()
    });

    let counts: BTreeMap<&str, usize> = diff.counts().into_iter().collect();
    rep.stage("summary", None);
    rep.log(&format!("  {slug}: revision {old_revision} -> {new_revision}"));
    rep.log(&format!("  unchanged:          {:>4}", counts["unchanged"]));
    rep.log(&format!("  changed:            {:>4} ({} reinstalled)", counts["changed"], install_tags.len()));
    rep.log(&format!("  added:              {:>4}", counts["added"]));
    rep.log(&format!("  removed:            {:>4} ({} folder(s) deleted)", counts["removed"], deleted.len()));
    rep.log(&format!("  folders renamed:    {:>4}", renamed.len()));
    for l in renamed.iter().take(MAX_LISTED) {
        rep.log(&format!("    {l}"));
    }
    let replaced: Vec<&ModDelta> = diff.changed.iter().filter(|d| d.folder_action == FolderAction::DropOld).collect();
    rep.log(&format!("  folders replaced:   {:>4} (renamed *and* reinstalled)", replaced.len()));
    for d in replaced.iter().take(MAX_LISTED) {
        rep.log(&format!("    {} -> {}", d.old_folder, d.new_folder));
    }
    if !dropped_separators.is_empty() {
        rep.log(&format!(
            "  separators dropped: {:>4} ({})",
            dropped_separators.len(),
            dropped_separators.join(", ")
        ));
    }
    rep.log(&format!("  folders kept:       {:>4}", kept.len()));
    for f in kept.iter().take(MAX_LISTED) {
        rep.log(&format!("    {f} {}", keep_notes.get(f).map(String::as_str).unwrap_or("")));
    }
    if !skipped.is_empty() {
        rep.log(&format!("  NOT installed (skipped): {}", skipped.len()));
        for s in &skipped {
            rep.log(&format!("    {}  [{}] {}", s.name, s.stage, s.reason));
        }
    }
    rep.log(&format!(
        "  stage files removed:{:>4} ({})",
        stale_files.len(),
        if stale_files.is_empty() { "none".into() } else { stale_files.join(", ") }
    ));
    match &purged {
        Some(p) => rep.log(&format!("  old manifest purged: {p}")),
        None => rep.log(&format!("  old manifest kept:  {}", old_dir.display())),
    }
    let n = |k: &str| report.get(k).and_then(Value::as_array).map_or(0, Vec::len);
    rep.log(&format!("  modlist entries:    {}", n("mod_order")));
    rep.log(&format!("  user mods kept:     {}", n("user_mods")));
    rep.log(&format!("  elapsed: {:.1}s", started.elapsed().as_secs_f64()));
    if !skipped.is_empty() {
        rep.warn(&format!(
            "{} mod(s) are NOT in the instance (--skip-errors / --allow-missing); install them by hand or run `c2mo2 update` again once Nexus serves them:",
            skipped.len()
        ));
        for s in &skipped {
            rep.warn(&format!("  {}  [{}] {}", s.name, s.stage, s.reason));
        }
    }
    rep.done("update", &format!("{slug} is now at revision {new_revision}"));
    outcome.skipped = skipped;
    Ok(0)
}

// ---------------------------------------------------------------------- status

/// One layer as `status` sees it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LayerStatus {
    pub slug: String,
    pub name: String,
    pub revision: i64,
    pub latest: Option<i64>,
    pub latest_error: Option<String>,
    pub is_base: bool,
    pub mods_on_disk: usize,
    pub shared: usize,
    pub separators: usize,
    pub previous_revisions: Vec<i64>,
    pub updated: Option<String>,
    pub skipped: Vec<SkippedMod>,
}

impl LayerStatus {
    pub fn update_available(&self) -> bool {
        self.latest.is_some_and(|l| l != self.revision)
    }
}

/// The read-only picture `status` prints.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct InstanceStatus {
    pub instance: String,
    pub game_name: String,
    pub domain: String,
    pub game_path: String,
    pub mo2_version: String,
    pub layers: Vec<LayerStatus>,
    pub total_folders: usize,
    pub collection_mods: usize,
    pub separators: usize,
    pub tool_mods: usize,
    pub user_mods: Vec<String>,
    pub tools: Vec<String>,
    pub profile: String,
    pub in_sync: bool,
}

/// Gather an instance's status without writing to it (beyond the legacy-name
/// migration). Latest revisions are looked up in parallel unless `offline`.
pub fn instance_status(instance: &Path, offline: bool, rep: &dyn Reporter) -> Result<InstanceStatus> {
    let paths = Paths::for_instance(instance);
    migrate_legacy_instance(&paths, rep);
    if !paths.out.join(ledger::LEDGER_NAME).exists() {
        anyhow::bail!("{} is not a c2mo2 instance ({} not found)", paths.out.display(), ledger::LEDGER_NAME);
    }
    let led = Ledger::load(&paths.out); // never saved
    let game = &led.data.game;
    let owners = led.scan_mods_dir(Some(&paths.mods()));
    let client = (!offline).then(|| NexusClient::new(auth::default_api_key()));
    use rayon::prelude::*;
    let latest: Vec<(Option<i64>, Option<String>)> = led
        .data
        .layers
        .par_iter()
        .map(|l| match &client {
            None => (None, None),
            Some(c) => match collection_ref(&led, &l.slug).and_then(|r| Ok(c.latest_revision(&r)?)) {
                Ok(v) => (v, None),
                Err(e) => (None, Some(e.to_string())),
            },
        })
        .collect();
    let layers = led
        .data
        .layers
        .iter()
        .zip(latest)
        .enumerate()
        .map(|(i, (l, (latest, err)))| {
            let owner = l.owner();
            let seps: HashSet<&String> = l.separators.iter().collect();
            let owned: Vec<&String> = owners.iter().filter(|(f, o)| o.contains(&owner) && !seps.contains(f)).map(|(f, _)| f).collect();
            let shared = owned.iter().filter(|f| owners[**f] != [owner.clone()]).count();
            LayerStatus {
                slug: l.slug.clone(),
                name: if l.name.is_empty() { l.slug.clone() } else { l.name.clone() },
                revision: l.revision,
                latest,
                latest_error: err,
                is_base: i == 0,
                mods_on_disk: owned.len(),
                shared,
                separators: seps.iter().filter(|s| owners.contains_key(**s)).count(),
                previous_revisions: l.previous_revisions.clone(),
                updated: l.updated.clone(),
                skipped: Ledger::layer_skipped(l),
            }
        })
        .collect();
    let separators: HashSet<String> = led.separator_folders().into_iter().filter(|s| owners.contains_key(s)).collect();
    let report = read_json_obj(&paths.profile_report()).unwrap_or_default();
    Ok(InstanceStatus {
        instance: paths.out.display().to_string(),
        game_name: game.mo2_name.clone().unwrap_or_default(),
        domain: game.domain.clone().unwrap_or_default(),
        game_path: game
            .stock_game_dir
            .clone()
            .filter(|s| !s.is_empty())
            .or(game.source_path.clone())
            .unwrap_or_default(),
        mo2_version: led.data.mo2.version.clone().unwrap_or_default(),
        layers,
        total_folders: owners.len(),
        collection_mods: owners
            .iter()
            .filter(|(f, o)| !separators.contains(*f) && o.iter().any(|x| x.starts_with("collection:")))
            .count(),
        separators: separators.len(),
        tool_mods: owners.values().filter(|o| o.iter().any(|x| x.starts_with("tool:"))).count(),
        user_mods: owners
            .iter()
            .filter(|(_, o)| o.as_slice() == [ledger::USER_OWNER])
            .map(|(f, _)| f.clone())
            .collect(),
        tools: led.data.tools.keys().cloned().collect(),
        profile: report.get("profile").and_then(Value::as_str).unwrap_or("").to_string(),
        in_sync: profile_is_current(&paths, &led),
    })
}

/// `status`: print what the instance is made of. Returns the exit code.
pub fn run_status(instance: &Path, offline: bool, rep: &dyn Reporter) -> i32 {
    let s = match instance_status(instance, offline, rep) {
        Ok(s) => s,
        Err(e) => {
            rep.warn(&format!("{e:#}"));
            return 2;
        }
    };
    let or_q = |v: &str| if v.is_empty() { "?".to_string() } else { v.to_string() };
    rep.stage("status", None);
    rep.log(&format!("instance:  {}", s.instance));
    rep.log(&format!("game:      {} ({})", or_q(&s.game_name), or_q(&s.domain)));
    rep.log(&format!("           {}", or_q(&s.game_path)));
    rep.log(&format!("MO2:       {}", or_q(&s.mo2_version)));
    rep.log("");
    rep.log(&format!("layers ({}):", s.layers.len()));
    for l in &s.layers {
        let latest = match (l.latest, &l.latest_error) {
            (Some(v), _) => v.to_string(),
            (None, Some(e)) => format!("? ({e})"),
            (None, None) => "?".into(),
        };
        let state = match l.latest {
            Some(v) if v == l.revision => "up to date".to_string(),
            Some(v) => format!("update available -> {v}"),
            None if offline => "not checked (--offline)".to_string(),
            None => "latest revision unknown".to_string(),
        };
        rep.log(&format!("  [{}] {} ({})", if l.is_base { "base" } else { "add-on" }, l.name, l.slug));
        rep.log(&format!("     installed revision {}, latest published {latest}: {state}", l.revision));
        if !l.previous_revisions.is_empty() {
            rep.log(&format!(
                "     previously: {}",
                l.previous_revisions.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
            ));
        }
        rep.log(&format!(
            "     mods on disk: {} ({} shared with other layers), {} separator(s)",
            l.mods_on_disk, l.shared, l.separators
        ));
        if let Some(u) = l.updated.as_deref().filter(|u| !u.is_empty()) {
            rep.log(&format!("     updated: {u}"));
        }
        if !l.skipped.is_empty() {
            rep.log(&format!("     NOT installed (skipped by the last run): {}", l.skipped.len()));
            for i in &l.skipped {
                rep.log(&format!("       {}  [{}] {}", i.name, i.stage, i.reason));
            }
        }
    }
    rep.log("");
    rep.log(&format!("mods/ folders: {} total", s.total_folders));
    rep.log(&format!("  owned by a collection layer: {}", s.collection_mods));
    rep.log(&format!("  separators:                  {}", s.separators));
    rep.log(&format!("  installed by a tool:         {}", s.tool_mods));
    rep.log(&format!("  user mods (unowned):         {}", s.user_mods.len()));
    for f in s.user_mods.iter().take(MAX_LISTED) {
        rep.log(&format!("    {f}"));
    }
    if s.user_mods.len() > MAX_LISTED {
        rep.log(&format!("    ... +{} more", s.user_mods.len() - MAX_LISTED));
    }
    rep.log("");
    rep.log(&format!(
        "tools ({}): {}",
        s.tools.len(),
        if s.tools.is_empty() { "none".into() } else { s.tools.join(", ") }
    ));
    rep.log("");
    rep.log(&format!("profile:   {}", or_q(&s.profile)));
    rep.log(&format!(
        "           {}",
        if s.in_sync {
            "in sync with the ledger"
        } else {
            "OUT OF SYNC: re-render it (c2mo2 update / add / remove)"
        }
    ));
    rep.done("status", &format!("{} layer(s), {} mod folder(s)", s.layers.len(), s.total_folders));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Source;

    fn m(name: &str, tag: &str, mod_id: i64, file_id: i64, md5: &str) -> Mod {
        Mod {
            name: name.into(),
            source: Source {
                tag: Some(tag.into()),
                mod_id: Some(mod_id),
                file_id: Some(file_id),
                md5: Some(md5.into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn updates_keep_matching_opt_ins_and_leave_new_optionals_unchecked() {
        let optional = |name, tag, id| Mod {
            optional: true,
            ..m(name, tag, id, 1, "")
        };
        let old = [optional("Kept", "old-tag", 1), optional("Skipped", "skipped", 2)];
        let new = [optional("New", "new", 3), optional("Skipped", "skipped", 2), optional("Kept", "changed-tag", 1)];
        assert_eq!(update_optional_defaults(&old, &new, &Selection::from([0])), Selection::from([2]));
    }

    #[test]
    fn diff_classifies() {
        let old = Manifest {
            mods: vec![m("A", "t1", 1, 10, "a"), m("B", "t2", 2, 20, "b"), m("C", "t3", 3, 30, "c")],
            ..Default::default()
        };
        let new = Manifest {
            mods: vec![m("A", "n1", 1, 10, "a"), m("B", "n2", 2, 21, "b2"), m("D", "n4", 4, 40, "d")],
            ..Default::default()
        };
        let d = diff_manifests(&old, &new, &HashMap::new(), None, "");
        assert_eq!(d.unchanged.len(), 1);
        assert_eq!(d.changed.len(), 1);
        assert!(d.changed[0].needs_install);
        assert_eq!(d.changed[0].reasons[0], "file 20 -> 21");
        assert_eq!(d.added.len(), 1);
        assert_eq!(d.removed.len(), 1);
        assert_eq!(d.install_tags(), ["n2".to_string(), "n4".to_string()].into_iter().collect());
    }

    #[test]
    fn udiff() {
        let out = unified_diff(&["a", "b", "c"], &["a", "x", "c"], "r1", "r2", 1);
        assert_eq!(out, vec!["--- r1", "+++ r2", "@@ -1,3 +1,3 @@", " a", "-b", "+x", " c"]);
    }

    #[test]
    fn user_modified() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.esp"), "x").unwrap();
        fs::write(dir.path().join("meta.ini"), "x").unwrap();
        assert_eq!(looks_user_modified(dir.path(), Some(1), ""), "");
        fs::write(dir.path().join("b.esp"), "x").unwrap();
        assert!(looks_user_modified(dir.path(), Some(1), "").starts_with("1 file(s) more"));
        assert!(looks_user_modified(dir.path(), None, "2000-01-01T00:00:00+00:00").contains("modified after"));
    }

    #[test]
    fn to_parse() {
        assert_eq!(parse_to(Some("latest")), Ok(None));
        assert_eq!(parse_to(Some("12")), Ok(Some(12)));
        assert!(parse_to(Some("x")).is_err());
    }
}
