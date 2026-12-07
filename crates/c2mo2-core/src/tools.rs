//! Optional modding tools for a generated MO2 instance.
//!
//! The catalogue (`data/tools_catalog.json`, compiled in) lists each tool's source (a
//! GitHub release asset, a Nexus "main" file, or a direct URL), how to unpack it, and
//! the MO2 executables to register. Installing a tool:
//!
//! - downloads it into the tools cache, extracts it into `<instance>/Tools/<id>/`;
//! - appends its `[customExecutables]` entries to `ModOrganizer.ini` (line-based, deduped
//!   by binary and arguments);
//! - copies the archive into the downloads folder with a `.meta` sidecar;
//! - installs its companion mods (e.g. DynDOLOD Resources) into `mods/` under the owner
//!   `tool:<id>`, unless a collection layer already pins the same Nexus mod, in which
//!   case the collection's copy is kept; and
//! - records the install under `tools[<id>]` in the ledger.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth;
use crate::build::cache_dir;
use crate::create::{migrate_legacy_instance, Paths};
use crate::installer::{install_single_mod, rmtree, stamp_owner};
use crate::ledger::{self, Ledger};
use crate::manifest::load_manifest;
use crate::mo2ini::{self, fwd, qt_escape, to_windows_path, ExeBlock};
use crate::naming::sanitize_folder_name;
use crate::nexus::{http_client, NexusClient};
use crate::profile::{self, RenderOptions};
use crate::reporter::Reporter;
use crate::sevenzip::extract;
use crate::util::{de_opt_i64, de_string_lenient};

const CATALOG_JSON: &str = include_str!("../data/tools_catalog.json");
const GITHUB_API: &str = "https://api.github.com";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolSource {
    #[serde(rename = "type", deserialize_with = "de_string_lenient")]
    pub kind: String,
    pub repo: Option<String>,
    pub asset: Option<String>,
    pub tag: Option<String>,
    pub domain: Option<String>,
    #[serde(deserialize_with = "de_opt_i64")]
    pub mod_id: Option<i64>,
    /// `latest-main` or a file id.
    pub file: Option<Value>,
    pub url: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Executable {
    pub title: String,
    pub binary: String,
    pub arguments: String,
    #[serde(rename = "workingDirectory")]
    pub working_directory: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolInstall {
    pub strip_single_root: bool,
    pub disabled: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolEntry {
    pub id: String,
    pub name: String,
    pub group: String,
    pub default: bool,
    pub source: Option<ToolSource>,
    pub install: ToolInstall,
    pub executables: Vec<Executable>,
    pub requires: Vec<String>,
    pub license_note: Option<String>,
    pub size_hint_mb: Option<f64>,
    pub companion_mods: Vec<String>,
}

impl ToolEntry {
    pub fn is_disabled(&self) -> bool {
        self.install.disabled
    }

    /// The requirements line shown next to a tool: `requires`, else the install note.
    pub fn requires_line(&self) -> String {
        if self.requires.is_empty() {
            self.install.note.clone().unwrap_or_default()
        } else {
            self.requires.join("; ")
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompanionMod {
    pub id: String,
    pub name: String,
    pub source: Option<ToolSource>,
    /// `fomod-defaults` or `plain`.
    pub install: String,
    pub choices: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Catalog {
    pub schema_version: i64,
    pub tools: Vec<ToolEntry>,
    pub companion_mods: Vec<CompanionMod>,
}

static CATALOG: Lazy<Catalog> = Lazy::new(|| serde_json::from_str(CATALOG_JSON).expect("tools_catalog.json is valid"));

pub fn catalog() -> &'static Catalog {
    &CATALOG
}

pub fn tool_by_id(id: &str) -> Option<&'static ToolEntry> {
    CATALOG.tools.iter().find(|t| t.id == id)
}

pub fn companion_by_id(id: &str) -> Option<&'static CompanionMod> {
    CATALOG.companion_mods.iter().find(|c| c.id == id)
}

/// Ids of every catalogue entry marked `default`.
pub fn default_tool_ids() -> Vec<String> {
    CATALOG.tools.iter().filter(|t| t.default).map(|t| t.id.clone()).collect()
}

fn open_instance(mo2_dir: &Path, rep: &dyn Reporter) {
    migrate_legacy_instance(&Paths::new(mo2_dir), rep);
}

// ----------------------------------------------------------------------- listing

/// A tool's status against an instance: `installed`, `not installed` or `unavailable`.
pub fn tool_status(entry: &ToolEntry, mo2_dir: Option<&Path>, led: Option<&Ledger>) -> &'static str {
    if entry.is_disabled() {
        return "unavailable";
    }
    match (mo2_dir, led) {
        (Some(dir), Some(led)) if led.data.tools.contains_key(&entry.id) && dir.join("Tools").join(&entry.id).exists() => "installed",
        _ => "not installed",
    }
}

pub fn companion_status(companion_id: &str, tool_record: Option<&Value>, mo2_dir: Option<&Path>) -> String {
    let (Some(dir), Some(record)) = (mo2_dir, tool_record) else {
        return "not installed".into();
    };
    let rec = record
        .get("companion_mods")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(companion_id)));
    let Some(rec) = rec else { return "not installed".into() };
    if let Some(p) = rec.get("provided_by").filter(|v| v.is_object()) {
        let layer = p.get("layer_name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("collection");
        return format!("provided by {layer}");
    }
    let folder = rec.get("folder").and_then(Value::as_str).unwrap_or("");
    if !folder.is_empty() && dir.join("mods").join(folder).is_dir() {
        "installed".into()
    } else {
        "not installed".into()
    }
}

/// One row of `tools list`.
#[derive(Debug, Clone, Serialize)]
pub struct ToolRow {
    pub id: String,
    pub name: String,
    pub group: String,
    pub default: bool,
    pub size: String,
    pub status: String,
    pub requires: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompanionRow {
    pub tool: String,
    pub id: String,
    pub name: String,
    pub status: String,
}

/// The catalogue with each tool's status against `mo2_dir` (when given).
pub fn list(mo2_dir: Option<&Path>, rep: &dyn Reporter) -> (Vec<ToolRow>, Vec<CompanionRow>) {
    let dir = mo2_dir.map(|d| std::path::absolute(d).unwrap_or_else(|_| d.to_path_buf()));
    if let Some(d) = dir.as_deref().filter(|d| d.is_dir()) {
        open_instance(d, rep);
    }
    let led = dir.as_deref().map(Ledger::load);
    let mut rows = Vec::new();
    let mut comps = Vec::new();
    for e in &CATALOG.tools {
        rows.push(ToolRow {
            id: e.id.clone(),
            name: e.name.clone(),
            group: e.group.clone(),
            default: e.default,
            size: e.size_hint_mb.map_or("-".into(), |s| format!("{s} MB")),
            status: tool_status(e, dir.as_deref(), led.as_ref()).into(),
            requires: e.requires_line(),
        });
        let record = led.as_ref().and_then(|l| l.data.tools.get(&e.id));
        for cid in &e.companion_mods {
            comps.push(CompanionRow {
                tool: e.id.clone(),
                id: cid.clone(),
                name: companion_by_id(cid).map_or(cid.clone(), |c| c.name.clone()),
                status: companion_status(cid, record, dir.as_deref()),
            });
        }
    }
    (rows, comps)
}

fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = (0..headers.len())
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0).max(headers[i].len()))
        .collect();
    let line = |cells: Vec<String>| {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<w$}", w = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let mut out = vec![
        line(headers.iter().map(|h| h.to_string()).collect()),
        line(widths.iter().map(|w| "-".repeat(*w)).collect()),
    ];
    out.extend(rows.iter().map(|r| line(r.clone())));
    out.join("\n")
}

/// `tools list` as text.
pub fn render_list(mo2_dir: Option<&Path>, rep: &dyn Reporter) -> String {
    let (rows, comps) = list(mo2_dir, rep);
    let t: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                r.id.clone(),
                r.name.clone(),
                r.group.clone(),
                if r.default { "yes" } else { "no" }.into(),
                r.size.clone(),
                r.status.clone(),
                r.requires.clone(),
            ]
        })
        .collect();
    let mut out = table(&["id", "name", "group", "default", "size", "status", "requires"], &t);
    if !comps.is_empty() {
        let c: Vec<Vec<String>> = comps
            .iter()
            .map(|r| vec![r.tool.clone(), r.id.clone(), r.name.clone(), r.status.clone()])
            .collect();
        out.push_str("\n\ncompanion mods:\n");
        out.push_str(&table(&["tool", "companion id", "name", "status"], &c));
    }
    out
}

// ------------------------------------------------------------- source resolution

#[derive(Debug, Clone)]
pub struct Resolved {
    pub download_url: String,
    pub filename: String,
    pub version: String,
    pub source_kind: String,
    pub nexus_domain: Option<String>,
    pub nexus_mod_id: Option<i64>,
    pub nexus_file_id: Option<i64>,
}

fn resolve_github(src: &ToolSource) -> Result<Resolved> {
    let repo = src.repo.as_deref().ok_or_else(|| anyhow!("github source without repo"))?;
    let tag = src.tag.as_deref().unwrap_or("latest");
    let url = if tag == "latest" {
        format!("{GITHUB_API}/repos/{repo}/releases/latest")
    } else {
        format!("{GITHUB_API}/repos/{repo}/releases/tags/{tag}")
    };
    static GH: Lazy<reqwest::blocking::Client> = Lazy::new(|| http_client(Duration::from_secs(30)));
    let resp = GH.get(&url).header("Accept", "application/vnd.github+json").send()?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("GitHub release not found: {repo}@{tag} ({url})");
    }
    let data: Value = resp.error_for_status()?.json()?;
    let version = data.get("tag_name").and_then(Value::as_str).unwrap_or(tag).to_string();
    let pattern = Regex::new(src.asset.as_deref().unwrap_or(".*"))?;
    let assets = data.get("assets").and_then(Value::as_array).cloned().unwrap_or_default();
    for a in &assets {
        let name = a.get("name").and_then(Value::as_str).unwrap_or("");
        if pattern.is_match(name) {
            let dl = a
                .get("browser_download_url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("asset {name} has no download URL"))?;
            return Ok(Resolved {
                download_url: dl.into(),
                filename: name.into(),
                version,
                source_kind: "github".into(),
                nexus_domain: None,
                nexus_mod_id: None,
                nexus_file_id: None,
            });
        }
    }
    let names: Vec<&str> = assets.iter().filter_map(|a| a.get("name").and_then(Value::as_str)).collect();
    bail!(
        "no asset in {repo}@{version} matches '{}' (assets: {names:?})",
        src.asset.as_deref().unwrap_or("")
    )
}

fn as_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn resolve_nexus(src: &ToolSource, client: &NexusClient) -> Result<Resolved> {
    let domain = src.domain.clone().ok_or_else(|| anyhow!("nexus source without domain"))?;
    let mod_id = src.mod_id.ok_or_else(|| anyhow!("nexus source without mod_id"))?;
    let spec = src
        .file
        .as_ref()
        .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
        .unwrap_or_else(|| "latest-main".into());
    let info = if spec == "latest-main" {
        let body = client.mod_files(&domain, mod_id)?;
        let files = body.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
        files
            .into_iter()
            .filter(|f| f.get("category_name").and_then(Value::as_str) == Some("MAIN"))
            .max_by_key(|f| f.get("uploaded_timestamp").and_then(as_i64).unwrap_or(0))
            .ok_or_else(|| anyhow!("no MAIN file for {domain}/{mod_id} (has this mod ever set one?)"))?
    } else {
        client.mod_file_info(&domain, mod_id, spec.parse().with_context(|| format!("bad file id {spec}"))?)?
    };
    let file_id = info.get("file_id").and_then(as_i64).ok_or_else(|| anyhow!("file info without file_id"))?;
    let version = ["version", "mod_version"]
        .iter()
        .find_map(|k| info.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_else(|| file_id.to_string());
    let filename = info
        .get("file_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{domain}-{mod_id}-{file_id}"));
    let url = client.mod_file_download_url(&domain, mod_id, file_id)?;
    Ok(Resolved {
        download_url: url,
        filename,
        version,
        source_kind: "nexus".into(),
        nexus_domain: Some(domain),
        nexus_mod_id: Some(mod_id),
        nexus_file_id: Some(file_id),
    })
}

fn resolve_direct(src: &ToolSource) -> Result<Resolved> {
    let url = src.url.clone().ok_or_else(|| anyhow!("direct source without url"))?;
    let filename = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("download")
        .to_string();
    let version = src.sha256.clone().unwrap_or_else(|| filename.clone());
    Ok(Resolved {
        download_url: url,
        filename,
        version,
        source_kind: "direct".into(),
        nexus_domain: None,
        nexus_mod_id: None,
        nexus_file_id: None,
    })
}

pub fn resolve_source(id: &str, source: Option<&ToolSource>, client: &NexusClient) -> Result<Resolved> {
    let src = source.ok_or_else(|| anyhow!("{id}: no installable source"))?;
    match src.kind.as_str() {
        "github" => resolve_github(src),
        "nexus" => resolve_nexus(src, client),
        "direct" => resolve_direct(src),
        other => bail!("{id}: unknown source type '{other}'"),
    }
}

/// Download into the tools cache unless a non-empty copy is already there.
fn download_cached(client: &NexusClient, url: &str, dest: &Path, rep: &dyn Reporter) -> Result<PathBuf> {
    if fs::metadata(dest).map(|m| m.len() > 0).unwrap_or(false) {
        rep.log(&format!(
            "  using cached {} ({:.1} MB)",
            dest.file_name().unwrap_or_default().to_string_lossy(),
            fs::metadata(dest)?.len() as f64 / 1e6
        ));
        return Ok(dest.to_path_buf());
    }
    rep.log(&format!("  downloading {url}"));
    client.download(url, dest).with_context(|| format!("downloading {url}"))?;
    Ok(dest.to_path_buf())
}

// ------------------------------------------------------------------ extraction

fn flatten_single_root(dir: &Path) -> PathBuf {
    let entries: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    if entries.len() == 1 && entries[0].is_dir() {
        entries[0].clone()
    } else {
        dir.to_path_buf()
    }
}

/// Extract next to the instance (so the final move is a rename) and move into place.
fn extract_tool(archive: &Path, entry: &ToolEntry, tool_dir: &Path, tmp_root: &Path) -> Result<()> {
    let tmp = tmp_root.join(format!("tool-{}", entry.id));
    if tmp.exists() {
        rmtree(&tmp);
    }
    fs::create_dir_all(&tmp)?;
    let result = (|| -> Result<()> {
        extract(archive, &tmp, None)?;
        let root = if entry.install.strip_single_root {
            flatten_single_root(&tmp)
        } else {
            tmp.clone()
        };
        if tool_dir.exists() {
            rmtree(tool_dir);
        }
        if let Some(p) = tool_dir.parent() {
            fs::create_dir_all(p)?;
        }
        if fs::rename(&root, tool_dir).is_err() {
            crate::build::copy_tree(&root, tool_dir, None)?;
        }
        Ok(())
    })();
    rmtree(&tmp);
    result
}

// ------------------------------------------------------------- executables

/// Expand `{game}`, `{game_data}` and `{tool}` in an `arguments` template, Windows-style,
/// then Qt-escape it for `ModOrganizer.ini`.
pub fn expand_arg_template(template: &str, game_path: &str, tool_dir_fwd: &str) -> String {
    if template.is_empty() {
        return String::new();
    }
    let game = if game_path.is_empty() { String::new() } else { to_windows_path(game_path) };
    let game_data = if game.is_empty() { String::new() } else { format!("{game}\\Data") };
    let expanded = template
        .replace("{game_data}", &game_data)
        .replace("{game}", &game)
        .replace("{tool}", &to_windows_path(tool_dir_fwd));
    qt_escape(&expanded)
}

fn abs_fwd(p: &Path) -> String {
    fwd(&std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy())
}

pub fn build_executable_blocks(name: &str, executables: &[Executable], tool_dir: &Path, game_path: &str) -> Vec<ExeBlock> {
    let tool = abs_fwd(tool_dir);
    executables
        .iter()
        .map(|exe| {
            let working = match exe.working_directory.as_str() {
                "tool" => tool.clone(),
                "game" => game_path.to_string(),
                _ => String::new(),
            };
            let title = if exe.title.is_empty() { name } else { &exe.title };
            ExeBlock::new(
                title,
                format!("{tool}/{}", fwd(&exe.binary)),
                expand_arg_template(&exe.arguments, game_path, &tool),
                working,
            )
        })
        .collect()
}

// -------------------------------------------------------------- .meta sidecar

fn write_tool_meta(meta_path: &Path, mod_name: &str, r: &Resolved) -> Result<()> {
    let nexus = r.source_kind == "nexus";
    let mut rows: Vec<(&str, String)> = vec![
        ("gameName", r.nexus_domain.clone().unwrap_or_default()),
        ("modID", r.nexus_mod_id.map(|v| v.to_string()).unwrap_or_default()),
        ("fileID", r.nexus_file_id.map(|v| v.to_string()).unwrap_or_default()),
        ("url", if nexus { String::new() } else { r.download_url.clone() }),
        ("name", r.filename.clone()),
        ("description", String::new()),
        ("modName", mod_name.into()),
        ("version", r.version.clone()),
        ("newestVersion", String::new()),
        ("fileCategory", String::new()),
        ("category", String::new()),
        ("repository", if nexus { "Nexus".into() } else { String::new() }),
        ("installed", "false".into()),
        ("uninstalled", "false".into()),
        ("paused", "false".into()),
        ("removed", "false".into()),
    ];
    if !nexus {
        rows.push(("directURL", r.download_url.clone()));
    }
    let mut text = String::from("[General]\n");
    for (k, v) in rows {
        text.push_str(&format!("{k}={v}\n"));
    }
    text.push('\n');
    crate::util::write_text(meta_path, &text)
}

fn copy_to_downloads(archive: &Path, downloads: &Path, mod_name: &str, r: &Resolved) -> Result<()> {
    fs::create_dir_all(downloads)?;
    let dest = downloads.join(&r.filename);
    if !dest.exists() && fs::hard_link(archive, &dest).is_err() {
        fs::copy(archive, &dest)?;
    }
    write_tool_meta(&downloads.join(format!("{}.meta", r.filename)), mod_name, r)
}

// ------------------------------------------------------------- companion mods

fn companion_tag(id: &str, version: &str) -> String {
    format!("companion:{id}@{version}")
}

/// Nexus mod id to the first collection-layer mod pinning it, across every layer.
fn collection_nexus_mods(mo2_dir: &Path, led: &Ledger) -> HashMap<i64, Value> {
    let mut found = HashMap::new();
    for layer in &led.data.layers {
        let Some(path) = profile::instance_path(mo2_dir, &layer.manifest).filter(|p| p.exists()) else {
            continue;
        };
        let Ok(manifest) = load_manifest(&path) else { continue };
        let domain = manifest.info.domain_name.clone();
        for m in &manifest.mods {
            let kind = if m.source.kind.is_empty() { "nexus" } else { m.source.kind.as_str() };
            let Some(mod_id) = m.source.mod_id.filter(|_| kind == "nexus") else {
                continue;
            };
            found.entry(mod_id).or_insert_with(|| {
                json!({
                    "layer": layer.slug,
                    "revision": layer.revision,
                    "layer_name": if layer.name.is_empty() { &layer.slug } else { &layer.name },
                    "domain": domain,
                    "mod": m.name,
                    "version": m.version,
                    "optional": m.optional,
                })
            });
        }
    }
    found
}

fn provided_by_collection<'a>(companion: &CompanionMod, mods: &'a HashMap<i64, Value>) -> Option<&'a Value> {
    let src = companion.source.as_ref().filter(|s| s.kind == "nexus")?;
    let provided = mods.get(&src.mod_id?)?;
    let pd = provided.get("domain").and_then(Value::as_str).unwrap_or("");
    if let Some(d) = src.domain.as_deref().filter(|d| !d.is_empty()) {
        if !pd.is_empty() && pd != d {
            return None;
        }
    }
    Some(provided)
}

/// Install a tool's companion mods into `mods/`. Returns `(records, ok)`.
fn install_companion_mods(entry: &ToolEntry, mo2_dir: &Path, client: &NexusClient, led: &mut Ledger, force: bool, rep: &dyn Reporter) -> (Vec<Value>, bool) {
    let tool_id = &entry.id;
    if entry.companion_mods.is_empty() {
        return (vec![], true);
    }
    let owner = ledger::tool_owner(tool_id);
    let mods_dir = mo2_dir.join("mods");
    let _ = fs::create_dir_all(&mods_dir);
    let downloads = led.downloads_dir();
    let tmp_root = mo2_dir.join(".c2mo2-tools-tmp");
    let _ = fs::create_dir_all(&tmp_root);
    let game_name = led.data.game.mo2_name.clone().unwrap_or_default();
    let collection_mods = collection_nexus_mods(mo2_dir, led);

    let mut records = Vec::new();
    let mut ok = true;
    for cid in &entry.companion_mods {
        let Some(companion) = companion_by_id(cid) else {
            rep.warn(&format!("[{tool_id}] unknown companion mod id '{cid}', skipped"));
            ok = false;
            continue;
        };
        let name = if companion.name.is_empty() { cid.as_str() } else { companion.name.as_str() };
        let folder = sanitize_folder_name(name);

        if let Some(provided) = provided_by_collection(companion, &collection_mods) {
            // The collection's pinned copy wins; remove one an earlier run put in place.
            let ours = led.data.mods.get(&folder).is_some_and(|r| r.tag.starts_with(&format!("companion:{cid}@")));
            if ours && led.owners_of(&folder) == [owner.clone()] {
                rmtree(&mods_dir.join(&folder));
                led.remove_mod_owner(&folder, &owner);
                rep.log(&format!("[{tool_id}] companion removed: {folder} (the collection's copy takes over)"));
            }
            let s = |k: &str| provided.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let pinned = format!("{} {}", s("mod"), s("version")).trim().to_string();
            rep.log(&format!(
                "[{tool_id}] companion {name}: already provided by {} ({pinned}); the collection's copy is used",
                s("layer_name")
            ));
            records.push(json!({"id": cid, "name": name, "provided_by": provided}));
            continue;
        }

        let resolved = match resolve_source(cid, companion.source.as_ref(), client) {
            Ok(r) => r,
            Err(e) => {
                rep.warn(&format!("[{tool_id}] error resolving companion {cid}: {e:#}"));
                ok = false;
                continue;
            }
        };
        let tag = companion_tag(cid, &resolved.version);
        let dest_root = mods_dir.join(&folder);
        if !force && dest_root.is_dir() && led.data.mods.get(&folder).is_some_and(|r| r.tag == tag) {
            rep.log(&format!("[{tool_id}] companion already installed: {name} {}", resolved.version));
            led.add_mod_owner(&folder, &owner);
            records.push(json!({"id": cid, "name": name, "folder": folder, "version": resolved.version}));
            continue;
        }
        rep.log(&format!("[{tool_id}] companion: {name} {}", resolved.version));
        let cache_dest = cache_dir().join(format!("{cid}-{}", resolved.filename));
        let archive = match download_cached(client, &resolved.download_url, &cache_dest, rep) {
            Ok(a) => a,
            Err(e) => {
                rep.warn(&format!("[{tool_id}] error downloading companion {cid}: {e:#}"));
                ok = false;
                continue;
            }
        };
        let result = install_single_mod(
            &archive,
            &mods_dir,
            &tmp_root,
            name,
            &folder,
            &game_name,
            Some(&owner),
            companion.install == "fomod-defaults",
            companion.choices.clone(),
            "",
            resolved.nexus_mod_id,
            resolved.nexus_file_id,
            &resolved.filename,
            &resolved.version,
            force,
        );
        if result.failed() {
            let detail = result.warnings.last().cloned().unwrap_or_else(|| "unknown error".into());
            rep.warn(&format!("[{tool_id}] companion {name} failed: {detail}"));
            ok = false;
            continue;
        }
        for w in &result.warnings {
            rep.log(&format!("[{tool_id}] companion {name}: {w}"));
        }
        led.set_mod_owner(&folder, &owner, &tag, "", "fresh", &result.strategy, &result.plugins);
        if let Err(e) = copy_to_downloads(&archive, &downloads, name, &resolved) {
            rep.warn(&format!("[{tool_id}] could not copy {} to downloads: {e:#}", resolved.filename));
        }
        rep.log(&format!(
            "[{tool_id}] companion installed: {name} -> {} ({})",
            dest_root.display(),
            result.strategy
        ));
        records.push(json!({
            "id": cid,
            "name": name,
            "folder": folder,
            "version": resolved.version,
            "mod_id": resolved.nexus_mod_id,
            "file_id": resolved.nexus_file_id,
            "strategy": result.strategy,
        }));
    }
    rmtree(&tmp_root);
    (records, ok)
}

// ---------------------------------------------------------------------- install

/// Install one catalogue entry and its companion mods. Updates `led` (not saved).
fn install_one(entry: &ToolEntry, mo2_dir: &Path, client: &NexusClient, led: &mut Ledger, force: bool, rep: &dyn Reporter) -> bool {
    let id = &entry.id;
    if entry.is_disabled() {
        rep.log(&format!("[{id}] skipping: {}", entry.install.note.as_deref().unwrap_or("not yet installable")));
        return true;
    }
    if !entry.requires.is_empty() {
        rep.log(&format!("[{id}] requires: {}", entry.requires.join("; ")));
    }
    let resolved = match resolve_source(id, entry.source.as_ref(), client) {
        Ok(r) => r,
        Err(e) => {
            rep.warn(&format!("[{id}] error resolving source: {e:#}"));
            return false;
        }
    };
    let tool_dir = mo2_dir.join("Tools").join(id);
    let current =
        !force && tool_dir.exists() && led.data.tools.get(id).and_then(|r| r.get("version")).and_then(Value::as_str) == Some(resolved.version.as_str());
    if current {
        rep.log(&format!("[{id}] already installed (version {}); skipping", resolved.version));
    } else {
        rep.log(&format!("[{id}] {} {}", entry.name, resolved.version));
        let cache_dest = cache_dir().join(format!("{id}-{}", resolved.filename));
        // Nexus download links are pre-signed CDN URLs: no credentials needed.
        let archive = match download_cached(client, &resolved.download_url, &cache_dest, rep) {
            Ok(a) => a,
            Err(e) => {
                rep.warn(&format!("[{id}] error downloading: {e:#}"));
                return false;
            }
        };
        if let Err(e) = extract_tool(&archive, entry, &tool_dir, &mo2_dir.join(".c2mo2-tools-tmp")) {
            rep.warn(&format!("[{id}] error extracting: {e:#}"));
            return false;
        }
        let missing: Vec<&str> = entry
            .executables
            .iter()
            .filter(|e| !tool_dir.join(&e.binary).exists())
            .map(|e| e.binary.as_str())
            .collect();
        if !missing.is_empty() {
            rep.warn(&format!(
                "[{id}] executable(s) not found after install: {}",
                crate::util::py_repr_list(&missing)
            ));
        }
        if let Err(e) = copy_to_downloads(&archive, &led.downloads_dir(), &entry.name, &resolved) {
            rep.warn(&format!("[{id}] could not copy {} to downloads: {e:#}", resolved.filename));
        }
        rep.log(&format!("[{id}] installed -> {}", tool_dir.display()));
    }

    let ini_path = mo2_dir.join("ModOrganizer.ini");
    let game_path = mo2ini::read_game_path(&ini_path);
    let blocks = build_executable_blocks(&entry.name, &entry.executables, &tool_dir, &game_path);
    if !ini_path.exists() {
        rep.warn(&format!("[{id}] {} not found; skipped registering executables", ini_path.display()));
    } else if !blocks.is_empty() {
        match mo2ini::merge_executables(&ini_path, &blocks) {
            Ok(added) if !added.is_empty() => rep.log(&format!("[{id}] registered executable(s) in ModOrganizer.ini: {}", added.join(", "))),
            Ok(_) => rep.log(&format!("[{id}] executable(s) already registered in ModOrganizer.ini")),
            Err(e) => rep.warn(&format!("[{id}] could not update ModOrganizer.ini: {e:#}")),
        }
    }

    let (companions, companions_ok) = install_companion_mods(entry, mo2_dir, client, led, force, rep);
    led.data.tools.insert(
        id.clone(),
        json!({
            "name": entry.name,
            "version": resolved.version,
            "source": entry.source,
            "dir": tool_dir.to_string_lossy(),
            "executables": entry.executables,
            "companion_mods": companions,
            "installed": ledger::now_iso(),
        }),
    );
    companions_ok
}

fn dedup(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.iter().filter(|i| seen.insert((*i).clone())).cloned().collect()
}

fn instance_dir(mo2_dir: &Path) -> Result<PathBuf> {
    let dir = std::path::absolute(mo2_dir)?;
    if !dir.exists() {
        bail!("{} does not exist", dir.display());
    }
    Ok(dir)
}

/// Install catalogue tools into an instance. `Ok(false)` when a tool failed; an error
/// for a missing instance or an unknown id.
pub fn install_tools(mo2_dir: &Path, ids: &[String], force: bool, rep: &dyn Reporter) -> Result<bool> {
    let mo2_dir = instance_dir(mo2_dir)?;
    open_instance(&mo2_dir, rep);
    let ids = dedup(ids);
    if ids.is_empty() {
        bail!("no tool ids given (pass ids, and/or --all-default)");
    }
    let unknown: Vec<&str> = ids.iter().filter(|i| tool_by_id(i).is_none()).map(String::as_str).collect();
    if !unknown.is_empty() {
        bail!("unknown tool id(s): {} (see: c2mo2 tools list)", unknown.join(", "));
    }
    let client = NexusClient::new(auth::default_api_key());
    let mut led = Ledger::load(&mo2_dir);
    let mut ok = true;
    let mut has_companions = false;
    for (n, id) in ids.iter().enumerate() {
        let entry = tool_by_id(id).expect("checked");
        has_companions |= !entry.companion_mods.is_empty();
        rep.progress(n, Some(ids.len()), &entry.name, None);
        ok &= install_one(entry, &mo2_dir, &client, &mut led, force, rep);
    }
    rep.progress(ids.len(), Some(ids.len()), "", None);
    led.save()?;
    if has_companions && !led.data.layers.is_empty() {
        // Companion mods have no layer entry; re-render so they show up enabled.
        match profile::render_instance(&mo2_dir, &mut led, &RenderOptions::default(), rep) {
            Ok(_) => rep.log("profile re-rendered so companion mods show up in modlist.txt"),
            Err(e) => rep.warn(&format!("profile could not be re-rendered: {e:#}")),
        }
    }
    Ok(ok)
}

/// Remove installed tools, their executables and the companion mods they solely own.
pub fn remove_tools(mo2_dir: &Path, ids: &[String], rep: &dyn Reporter) -> Result<()> {
    let mo2_dir = instance_dir(mo2_dir)?;
    open_instance(&mo2_dir, rep);
    let ids = dedup(ids);
    if ids.is_empty() {
        bail!("no tool ids given");
    }
    let mut led = Ledger::load(&mo2_dir);
    let mut any = false;
    for id in &ids {
        let Some(record) = led.data.tools.get(id).cloned() else {
            rep.log(&format!("[{id}] not installed, nothing to remove"));
            continue;
        };
        let tool_dir = mo2_dir.join("Tools").join(id);
        if tool_dir.is_dir() {
            rmtree(&tool_dir);
            rep.log(&format!("[{id}] removed {}", tool_dir.display()));
        }
        let executables: Vec<Executable> = match tool_by_id(id) {
            Some(e) => e.executables.clone(),
            None => serde_json::from_value(record.get("executables").cloned().unwrap_or(Value::Null)).unwrap_or_default(),
        };
        let tool_fwd = abs_fwd(&tool_dir);
        let binaries: HashSet<String> = executables.iter().map(|e| format!("{tool_fwd}/{}", fwd(&e.binary))).collect();
        let ini = mo2_dir.join("ModOrganizer.ini");
        if !binaries.is_empty() && ini.exists() {
            for t in mo2ini::drop_executables_by_binary(&ini, &binaries)? {
                rep.log(&format!("[{id}] executable removed from ModOrganizer.ini: {t}"));
            }
        }
        let owner = ledger::tool_owner(id);
        for c in record.get("companion_mods").and_then(Value::as_array).into_iter().flatten() {
            let Some(folder) = c.get("folder").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let remaining = led.remove_mod_owner(folder, &owner);
            let target = mo2_dir.join("mods").join(folder);
            if remaining.is_empty() {
                rmtree(&target);
                rep.log(&format!("[{id}] companion removed: {folder}"));
            } else {
                if target.is_dir() {
                    stamp_owner(&target, &remaining.join(", "));
                }
                rep.log(&format!("[{id}] companion kept (still owned by {}): {folder}", remaining.join(", ")));
            }
        }
        led.data.tools.remove(id);
        any = true;
        rep.log(&format!("[{id}] removed"));
    }
    led.save()?;
    if any && !led.data.layers.is_empty() {
        match profile::render_instance(&mo2_dir, &mut led, &RenderOptions::default(), rep) {
            Ok(_) => rep.log("profile re-rendered"),
            Err(e) => rep.warn(&format!("profile could not be re-rendered: {e:#}")),
        }
    }
    Ok(())
}

/// Rewrite installed tools' `[customExecutables]` entries from the current catalogue
/// and `gamePath`, without re-downloading. Empty `ids` means every installed tool.
pub fn refresh_tools(mo2_dir: &Path, ids: &[String], rep: &dyn Reporter) -> Result<()> {
    let mo2_dir = instance_dir(mo2_dir)?;
    open_instance(&mo2_dir, rep);
    let ini = mo2_dir.join("ModOrganizer.ini");
    if !ini.exists() {
        bail!("{} not found", ini.display());
    }
    let led = Ledger::load(&mo2_dir);
    let installed: &BTreeMap<String, Value> = &led.data.tools;
    let ids = if ids.is_empty() { installed.keys().cloned().collect() } else { dedup(ids) };
    if ids.is_empty() {
        rep.log("no tools installed; nothing to refresh");
        return Ok(());
    }
    let unknown: Vec<&str> = ids.iter().filter(|i| !installed.contains_key(*i)).map(String::as_str).collect();
    if !unknown.is_empty() {
        bail!("not installed: {}", unknown.join(", "));
    }
    let game_path = mo2ini::read_game_path(&ini);
    if game_path.is_empty() {
        rep.warn(&format!("{} has no gamePath yet; -D:-style arguments will be empty", ini.display()));
    }
    let mut any = false;
    for id in &ids {
        let record = &installed[id];
        let (name, executables) = match tool_by_id(id) {
            Some(e) => (e.name.clone(), e.executables.clone()),
            None => (
                record.get("name").and_then(Value::as_str).unwrap_or(id).to_string(),
                serde_json::from_value(record.get("executables").cloned().unwrap_or(Value::Null)).unwrap_or_default(),
            ),
        };
        let blocks = build_executable_blocks(&name, &executables, &mo2_dir.join("Tools").join(id), &game_path);
        let changed = mo2ini::replace_executables(&ini, &blocks)?;
        if changed.is_empty() {
            rep.log(&format!("[{id}] already up to date"));
        } else {
            any = true;
            rep.log(&format!("[{id}] refreshed: {}", changed.join(", ")));
        }
    }
    if !any {
        rep.log("nothing to refresh");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses() {
        let c = catalog();
        assert!(c.tools.iter().any(|t| t.id == "xedit"));
        let dyndolod = tool_by_id("dyndolod").unwrap();
        assert!(dyndolod.install.strip_single_root);
        for cid in &dyndolod.companion_mods {
            assert!(companion_by_id(cid).is_some(), "{cid}");
        }
    }

    #[test]
    fn arg_template() {
        let a = expand_arg_template("-D:\"{game_data}\" -sse", "D:/Lorerim/Stock Game", "D:/Lorerim/Tools/xedit");
        assert_eq!(a, "-D:\\\"D:\\\\Lorerim\\\\Stock Game\\\\Data\\\" -sse");
        assert_eq!(expand_arg_template("", "x", "y"), "");
    }

    #[test]
    fn blocks_for_xedit() {
        let e = tool_by_id("xedit").unwrap();
        let blocks = build_executable_blocks(&e.name, &e.executables, Path::new("/i/Tools/xedit"), "");
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].binary.ends_with("/Tools/xedit/xTESEdit64.exe"));
        assert_eq!(blocks[0].working_directory, abs_fwd(Path::new("/i/Tools/xedit")));
    }
}
