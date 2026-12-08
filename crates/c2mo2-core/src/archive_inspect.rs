//! Inspect downloaded mod archives: layout, FOMOD installers, plugins, BSAs.
//!
//! Consumes `downloads.json` and lists every archive that downloaded, in parallel.
//! `inspect.json`: `{"downloads_json", "entries": [...], "failures": [...]}`; each entry is
//! the download entry's manifest fields plus the inspection result.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::downloader::{DownloadEntry, DownloadStatus, RunState};
use crate::manifest::InstallMode;
use crate::reporter::Reporter;
use crate::sevenzip::{ensure_7za, list_archive, ArchiveEntry};
use crate::util::{ext_lower, read_json, write_json};

const DATA_DIR_NAMES: [&str; 9] = ["meshes", "textures", "scripts", "interface", "skse", "sound", "strings", "seq", "shadersfx"];
const DATA_FILE_EXTS: [&str; 5] = [".esp", ".esm", ".esl", ".bsa", ".ini"];
const PLUGIN_EXTS: [&str; 3] = [".esp", ".esm", ".esl"];
const ROOT_EXTS: [&str; 2] = [".exe", ".dll"];

/// The manifest-derived fields every stage file carries for a mod.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModFields {
    pub name: String,
    pub mod_id: Option<i64>,
    pub file_id: Option<i64>,
    pub tag: Option<String>,
    pub md5: Option<String>,
    pub install_mode: Option<InstallMode>,
    pub optional: bool,
    pub phase: i64,
    pub mod_type: String,
    pub file_name: Option<String>,
    pub path: Option<String>,
}

impl ModFields {
    pub fn tag_or_name(&self) -> &str {
        self.tag.as_deref().filter(|tag| !tag.is_empty()).unwrap_or(&self.name)
    }
}

impl From<&DownloadEntry> for ModFields {
    fn from(e: &DownloadEntry) -> Self {
        Self {
            name: e.name.clone(),
            mod_id: e.mod_id,
            file_id: e.file_id,
            tag: e.tag.clone(),
            md5: e.md5.clone(),
            install_mode: Some(e.install_mode),
            optional: e.optional,
            phase: e.phase,
            mod_type: e.mod_type.clone(),
            file_name: e.file_name.clone(),
            path: e.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Inspection {
    pub archive_type: String,
    pub file_count: usize,
    pub total_size: u64,
    pub has_fomod: bool,
    pub fomod_dir: Option<String>,
    pub top_level: Vec<String>,
    pub layout: String,
    pub plugins: Vec<String>,
    pub bsa_count: usize,
    pub has_skse_plugin: bool,
    pub has_dll_root: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InspectEntry {
    #[serde(flatten)]
    pub fields: ModFields,
    #[serde(flatten)]
    pub inspection: Inspection,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct InspectFailure {
    pub name: String,
    pub file_name: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InspectFile {
    pub downloads_json: String,
    pub entries: Vec<InspectEntry>,
    pub failures: Vec<InspectFailure>,
}

fn find_fomod_dir(entries: &[ArchiveEntry]) -> Option<String> {
    entries.iter().filter(|e| !e.is_dir).find_map(|e| {
        let parts: Vec<&str> = e.path.split('/').collect();
        let n = parts.len();
        (n >= 2 && parts[n - 1].eq_ignore_ascii_case("moduleconfig.xml") && parts[n - 2].eq_ignore_ascii_case("fomod")).then(|| parts[..n - 1].join("/"))
    })
}

fn top_level_names(entries: &[ArchiveEntry]) -> Vec<String> {
    let set: BTreeSet<String> = entries
        .iter()
        .filter(|e| !e.path.is_empty())
        .map(|e| e.path.split('/').next().unwrap_or("").to_string())
        .collect();
    set.into_iter().collect()
}

fn is_top_folder(name: &str, entries: &[ArchiveEntry]) -> bool {
    let prefix = format!("{name}/");
    entries.iter().any(|e| (e.path == name && e.is_dir) || e.path.starts_with(&prefix))
}

fn classify_layout(top: &[String], entries: &[ArchiveEntry], fomod_dir: Option<&str>) -> &'static str {
    let fomod_top = fomod_dir.map(|d| d.split('/').next().unwrap_or("").to_lowercase());
    let considered: Vec<&String> = top.iter().filter(|t| fomod_top.as_deref().is_none_or(|f| t.to_lowercase() != f)).collect();
    let has_data = considered
        .iter()
        .any(|n| DATA_DIR_NAMES.contains(&n.to_lowercase().as_str()) || DATA_FILE_EXTS.contains(&ext_lower(n).as_str()));
    if has_data {
        return "data";
    }
    if considered.len() == 1 && is_top_folder(considered[0], entries) {
        return if considered[0].eq_ignore_ascii_case("data") {
            "data_wrapped"
        } else {
            "single_folder"
        };
    }
    if considered.iter().any(|n| ROOT_EXTS.contains(&ext_lower(n).as_str())) {
        return "root";
    }
    if fomod_dir.is_some() {
        return "fomod_only";
    }
    "unknown"
}

/// Classify an archive from its listing.
pub fn classify(path: &Path, entries: &[ArchiveEntry]) -> Inspection {
    let files: Vec<&ArchiveEntry> = entries.iter().filter(|e| !e.is_dir).collect();
    let fomod_dir = find_fomod_dir(entries);
    let top_level = top_level_names(entries);
    let layout = classify_layout(&top_level, entries, fomod_dir.as_deref()).to_string();
    let plugins: BTreeSet<String> = files
        .iter()
        .filter(|e| PLUGIN_EXTS.contains(&ext_lower(&e.path).as_str()))
        .map(|e| crate::util::basename(&e.path).to_string())
        .collect();
    let has_skse_plugin = files.iter().any(|e| {
        let lower = e.path.to_lowercase();
        let parts: Vec<&str> = lower.split('/').collect();
        let n = parts.len();
        n >= 3 && parts[n - 1].ends_with(".dll") && parts[n - 2] == "plugins" && parts[n - 3] == "skse"
    });
    Inspection {
        archive_type: path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default(),
        file_count: files.len(),
        total_size: files.iter().map(|e| e.size).sum(),
        has_fomod: fomod_dir.is_some(),
        fomod_dir,
        top_level,
        layout,
        plugins: plugins.into_iter().collect(),
        bsa_count: files.iter().filter(|e| ext_lower(&e.path) == ".bsa").count(),
        has_skse_plugin,
        has_dll_root: files.iter().any(|e| !e.path.contains('/') && ROOT_EXTS.contains(&ext_lower(&e.path).as_str())),
    }
}

/// List and classify one archive.
pub fn inspect_archive(path: &Path) -> Result<Inspection> {
    let entries = list_archive(path)?;
    Ok(classify(path, &entries))
}

/// Run the inspect stage over `downloads.json`. Returns the number of failures.
pub fn run_inspect(downloads_json: &Path, out: Option<&Path>, jobs: usize, rep: &dyn Reporter) -> Result<(PathBuf, usize)> {
    let downloads_json = std::path::absolute(downloads_json)?;
    let data: RunState = read_json(&downloads_json)?;
    let candidates: Vec<&DownloadEntry> = data
        .entries
        .iter()
        .filter(|e| matches!(e.status, DownloadStatus::Ok | DownloadStatus::Skipped) && e.path.is_some())
        .collect();
    let total = candidates.len();
    rep.stage("inspect", Some(total));
    let needs_7z = candidates.iter().any(|e| {
        let p = Path::new(e.path.as_deref().unwrap_or(""));
        ext_lower(&p.to_string_lossy()) != ".zip"
    });
    if needs_7z {
        if let Err(e) = ensure_7za() {
            rep.warn(&format!("inspect: could not set up 7-Zip: {e}"));
            anyhow::bail!("could not set up 7-Zip: {e}");
        }
    }
    let done = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(total));
    let failures = Mutex::new(Vec::new());
    crate::util::pool(crate::util::local_jobs(jobs)).install(|| {
        let _ = candidates.par_iter().try_for_each(|entry| {
            if rep.cancelled() {
                return Err(());
            }
            let fields = ModFields::from(*entry);
            let res = inspect_archive(Path::new(entry.path.as_deref().unwrap_or("")));
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            let name = if fields.name.is_empty() {
                fields.file_name.clone().unwrap_or_else(|| "?".into())
            } else {
                fields.name.clone()
            };
            match res {
                Ok(inspection) => {
                    rep.progress(n, Some(total), &format!("ok       {name}"), None);
                    results.lock().push(InspectEntry { fields, inspection });
                }
                Err(e) => {
                    rep.progress(n, Some(total), &format!("FAILED   {name}"), None);
                    failures.lock().push(InspectFailure {
                        name,
                        file_name: fields.file_name.unwrap_or_default(),
                        error: format!("{e:#}"),
                    });
                }
            }
            Ok(())
        });
    });
    if rep.cancelled() {
        anyhow::bail!("inspect cancelled");
    }
    let mut entries = results.into_inner();
    let mut failures = failures.into_inner();
    entries.sort_by(|a, b| a.fields.name.cmp(&b.fields.name));
    failures.sort_by(|a, b| a.name.cmp(&b.name));
    let out_path = out.map(Path::to_path_buf).unwrap_or_else(|| downloads_json.with_file_name("inspect.json"));
    let nfail = failures.len();
    for f in &failures {
        rep.warn(&format!("inspect failed: {} ({}): {}", f.name, f.file_name, f.error));
    }
    let file = InspectFile {
        downloads_json: downloads_json.to_string_lossy().into_owned(),
        entries,
        failures,
    };
    write_json(&out_path, &file)?;
    rep.done(
        "inspect",
        &format!("{} archives inspected, {nfail} failed -> {}", file.entries.len(), out_path.display()),
    );
    report(&file, rep);
    Ok((out_path, nfail))
}

fn report(file: &InspectFile, rep: &dyn Reporter) {
    let mut types: BTreeMap<&str, usize> = BTreeMap::new();
    let mut layouts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut mode_fomod: BTreeMap<(String, bool), usize> = BTreeMap::new();
    for e in &file.entries {
        *types.entry(e.inspection.archive_type.as_str()).or_default() += 1;
        *layouts.entry(e.inspection.layout.as_str()).or_default() += 1;
        let mode = e.fields.install_mode.map(|m| m.to_string()).unwrap_or_default();
        *mode_fomod.entry((mode, e.inspection.has_fomod)).or_default() += 1;
    }
    rep.log("\n== archive types");
    for (k, v) in types {
        rep.log(&format!("  {}: {v}", if k.is_empty() { "(none)" } else { k }));
    }
    rep.log("\n== layouts");
    for (k, v) in layouts {
        rep.log(&format!("  {k}: {v}"));
    }
    rep.log("\n== install_mode x has_fomod");
    for ((m, f), v) in mode_fomod {
        rep.log(&format!("  {m} / fomod={}: {v}", if f { "True" } else { "False" }));
    }
    let fresh: Vec<_> = file
        .entries
        .iter()
        .filter(|e| e.fields.install_mode == Some(InstallMode::Fresh) && e.inspection.has_fomod)
        .collect();
    rep.log(&format!("\n== fresh mods WITH a FOMOD ({})", fresh.len()));
    for e in fresh {
        rep.log(&format!("  - {}", e.fields.name));
    }
    let anomalies: Vec<_> = file
        .entries
        .iter()
        .filter(|e| e.fields.install_mode == Some(InstallMode::Choices) && !e.inspection.has_fomod)
        .collect();
    rep.log(&format!("\n== choices mods WITHOUT a FOMOD -- anomalies ({})", anomalies.len()));
    for e in anomalies {
        rep.log(&format!("  - {}", e.fields.name));
    }
    let plugins: usize = file.entries.iter().map(|e| e.inspection.plugins.len()).sum();
    let bsas: usize = file.entries.iter().map(|e| e.inspection.bsa_count).sum();
    let with_plugins = file.entries.iter().filter(|e| !e.inspection.plugins.is_empty()).count();
    rep.log(&format!(
        "\n== plugins: {with_plugins} mods ship plugins, {plugins} plugins total, {bsas} BSAs total"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(p: &str, dir: bool) -> ArchiveEntry {
        ArchiveEntry {
            path: p.into(),
            size: 1,
            is_dir: dir,
            ..Default::default()
        }
    }

    #[test]
    fn layouts() {
        let a = [e("textures/a.dds", false), e("Mod.esp", false)];
        assert_eq!(classify(Path::new("x.7z"), &a).layout, "data");
        let b = [e("Data", true), e("Data/x.esp", false)];
        assert_eq!(classify(Path::new("x.7z"), &b).layout, "data_wrapped");
        let c = [e("Wrapper/textures/a.dds", false)];
        assert_eq!(classify(Path::new("x.7z"), &c).layout, "single_folder");
        let d = [e("fomod/ModuleConfig.xml", false), e("opt1/a.esp", false), e("opt2/a.esp", false)];
        let i = classify(Path::new("x.rar"), &d);
        assert_eq!(i.layout, "fomod_only");
        assert_eq!(i.fomod_dir.as_deref(), Some("fomod"));
        assert_eq!(i.archive_type, "rar");
        let s = [e("SKSE/Plugins/x.dll", false)];
        assert!(classify(Path::new("x.zip"), &s).has_skse_plugin);
    }
}
