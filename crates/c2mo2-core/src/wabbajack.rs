//! `wabbajack`: compile a generated MO2 instance into a `.wabbajack` modlist.
//!
//! Everything before this stage produced a portable MO2 instance; this one writes the
//! settings file Wabbajack's compiler reads and runs `wabbajack-cli.exe compile` over it.
//!
//! What the compiler wants (checked against Wabbajack 4.2.x's binaries and real
//! `.compiler_settings` files written by its GUI):
//!
//! - `wabbajack-cli.exe compile -i <path> -o <dir>`. A `.compiler_settings` file passed
//!   to `-i` is used as-is; anything else is inferred from `ModOrganizer.ini`. Only
//!   inference forces `UseGamePaths`, so the written file sets it itself. `-o` only takes
//!   effect when it names an existing directory.
//! - `<Source>/<ModListName>.compiler_settings` is plain PascalCase JSON with inconsistent
//!   spelling that matters: `ModListName` but `ModlistVersion`. A misspelled key is
//!   silently ignored.
//! - `Ignore`, `Include`, `NoMatchInclude` and `AlwaysEnabled` hold path *prefixes*
//!   relative to Source, with backslashes, so globs like `*.log` are expanded here.
//! - Every archive in `downloads/` needs a resolving `.meta` (`gameName` + `modID` +
//!   `fileID`, or `directURL`) or the compile aborts.
//! - `UseGamePaths: true` makes the compiler hash the real game install and match the
//!   Stock Game copy against it, so that copy costs hashing time, not modlist size.
//!
//! `--dry-run` does everything except the compile and leaves the ledger alone.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use once_cell::sync::Lazy;
use rayon::prelude::*;
use regex::Regex;
use serde_json::{json, Value};

use crate::build::{cache_dir, download_cached, BUILD_META};
use crate::create::{migrate_legacy_instance, Paths};
use crate::ledger::{self, Ledger, LEDGER_NAME};
use crate::nexus::http_client;
use crate::reporter::Reporter;
use crate::sevenzip::tools_dir;
use crate::util::command;

pub const WJ_LATEST_RELEASE: &str = "https://api.github.com/repos/wabbajack-tools/wabbajack/releases/latest";
pub const SETTINGS_SUFFIX: &str = ".compiler_settings";
pub const OUTPUT_SUBDIR: &str = "wabbajack";

/// Instance folders that never belong in a modlist. `wabbajack/` matters most: the
/// output folder lives inside the compile source, so without this the compiler would
/// index its own previous output. `c2wj` is the pre-rename stage folder.
pub const DEFAULT_IGNORE: [&str; 6] = ["c2mo2", "c2wj", "crashDumps", "logs", "overwrite", OUTPUT_SUBDIR];

/// Tool binaries come from GitHub/Nexus, not from an archive in downloads/, so they
/// have to be inlined.
pub const DEFAULT_NOMATCH_INCLUDE: [&str; 1] = ["Tools"];

pub const INLINE_WARN_BYTES: u64 = 500 * 1024 * 1024;
pub const LONG_PATH_CHARS: usize = 60;
const LISTED: usize = 20;

/// Where an unpacked Wabbajack release is kept when none is installed.
pub fn wj_dir() -> PathBuf {
    tools_dir().join("wabbajack")
}

/// Nexus domain to Wabbajack `Game` enum name.
fn game_by_domain(key: &str) -> Option<&'static str> {
    Some(match key {
        "morrowind" => "Morrowind",
        "oblivion" => "Oblivion",
        "oblivionremastered" => "OblivionRemastered",
        "fallout3" => "Fallout3",
        "newvegas" | "falloutnv" => "FalloutNewVegas",
        "skyrim" => "Skyrim",
        "skyrimspecialedition" => "SkyrimSpecialEdition",
        "skyrimvr" => "SkyrimVR",
        "fallout4" => "Fallout4",
        "fallout4vr" => "Fallout4VR",
        "enderal" => "Enderal",
        "enderalspecialedition" => "EnderalSpecialEdition",
        "starfield" => "Starfield",
        _ => return None,
    })
}

/// The same table keyed by MO2 game name, for ledgers that predate `domain`.
fn game_by_mo2(key: &str) -> Option<&'static str> {
    Some(match key {
        "morrowind" => "Morrowind",
        "oblivion" => "Oblivion",
        "fallout3" => "Fallout3",
        "newvegas" => "FalloutNewVegas",
        "skyrim" => "Skyrim",
        "skyrimse" => "SkyrimSpecialEdition",
        "skyrimvr" => "SkyrimVR",
        "fallout4" => "Fallout4",
        "fallout4vr" => "Fallout4VR",
        "starfield" => "Starfield",
        _ => return None,
    })
}

// ----------------------------------------------------------------------- helpers

/// `path` relative to `root` in Wabbajack's form: backslashes, no leading slash.
fn rel(path: &Path, root: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('/', "\\")
}

/// A path as Wabbajack writes them into the settings file.
fn win(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\")
}

static UNSAFE_NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap());
static DIGITS: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d+").unwrap());

/// A modlist name reduced to something Windows accepts as a file name.
pub fn safe_name(name: &str) -> String {
    let cleaned = UNSAFE_NAME.replace_all(name, "");
    let cleaned = cleaned.trim_matches([' ', '.']);
    if cleaned.is_empty() {
        "Modlist".into()
    } else {
        cleaned.into()
    }
}

/// Coerce a version to the `A.B.C[.D]` shape .NET's `Version` parses: `68` becomes
/// `68.0.0`, a pre-release tag is dropped.
pub fn dotnet_version(value: &str) -> String {
    let mut parts: Vec<&str> = DIGITS.find_iter(value).map(|m| m.as_str()).take(4).collect();
    if parts.is_empty() {
        return "0.0.1".into();
    }
    while parts.len() < 3 {
        parts.push("0");
    }
    parts.join(".")
}

/// The Wabbajack `Game` value for a ledger's game section.
pub fn game_name(domain: Option<&str>, mo2_name: Option<&str>) -> Result<String> {
    let key = domain.unwrap_or("").trim().to_lowercase();
    if let Some(g) = game_by_domain(&key) {
        return Ok(g.into());
    }
    if let Some(g) = game_by_mo2(&mo2_name.unwrap_or("").trim().to_lowercase()) {
        return Ok(g.into());
    }
    if !key.is_empty() {
        // Wabbajack matches game names case-insensitively: a better guess than failing.
        return Ok(key);
    }
    bail!("the ledger does not record which game this instance is for; re-run `c2mo2 build --game-path ...` or edit {LEDGER_NAME}")
}

/// Total size of every file under `path`, walked in parallel per top-level child.
pub fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(path) else { return 0 };
    let children: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    children
        .par_iter()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => walkdir::WalkDir::new(e.path())
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum(),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

fn entry_size(path: &Path) -> u64 {
    if path.is_dir() {
        dir_size(path)
    } else {
        fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }
}

/// Binary units, as the compiler's own log prints them.
pub fn human(size: u64) -> String {
    let mut s = size as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if s < 1024.0 || unit == "TB" {
            return if unit == "B" { format!("{} B", s as u64) } else { format!("{s:.1} {unit}") };
        }
        s /= 1024.0;
    }
    unreachable!()
}

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

// ----------------------------------------------------------------- the compiler CLI

/// `wabbajack-cli.exe` inside an unpacked Wabbajack version folder.
fn cli_from_app_dir(app_dir: &Path) -> Option<PathBuf> {
    [app_dir.join("cli").join("wabbajack-cli.exe"), app_dir.join("wabbajack-cli.exe")]
        .into_iter()
        .find(|c| c.is_file())
}

/// The install folder named by the `wabbajack:` URL protocol handler, which records
/// where the launcher last ran (not always `%LOCALAPPDATA%`).
#[cfg(windows)]
fn registry_wabbajack_dir() -> Option<PathBuf> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Classes\wabbajack\shell\open\command")
        .ok()?;
    let command: String = key.get_value("").ok()?;
    static QUOTED: Lazy<Regex> = Lazy::new(|| Regex::new(r#""([^"]+\.exe)""#).unwrap());
    static BARE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\S+\.exe)").unwrap());
    let caps = QUOTED.captures(&command).or_else(|| BARE.captures(&command))?;
    let exe = PathBuf::from(&caps[1]);
    exe.parent().filter(|p| p.is_dir()).map(Path::to_path_buf)
}

#[cfg(not(windows))]
fn registry_wabbajack_dir() -> Option<PathBuf> {
    None
}

/// Version folders mentioned in `%LOCALAPPDATA%\Wabbajack\saved_settings\*.json`: those
/// files hold absolute paths inside the install, enough to walk back to the CLI.
fn saved_settings_dirs() -> Vec<PathBuf> {
    static DRIVE_PATH: Lazy<Regex> = Lazy::new(|| Regex::new(r#""([A-Za-z]:\\\\[^"]+)""#).unwrap());
    let Some(local) = std::env::var_os("LOCALAPPDATA") else { return vec![] };
    let saved = PathBuf::from(local).join("Wabbajack").join("saved_settings");
    let mut out = Vec::new();
    for path in sorted_children(&saved).into_iter().filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let Ok(text) = fs::read_to_string(&path) else { continue };
        for caps in DRIVE_PATH.captures_iter(&text) {
            let mut candidate = PathBuf::from(caps[1].replace("\\\\", "\\"));
            candidate.pop();
            for _ in 0..4 {
                if cli_from_app_dir(&candidate).is_some() {
                    out.push(candidate);
                    break;
                }
                if !candidate.pop() {
                    break;
                }
            }
        }
    }
    out
}

fn version_key(name: &str) -> Vec<u64> {
    let v: Vec<u64> = DIGITS.find_iter(name).filter_map(|m| m.as_str().parse().ok()).collect();
    if v.is_empty() {
        vec![0]
    } else {
        v
    }
}

fn scan_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("Wabbajack"));
    }
    for env in ["PROGRAMFILES", "PROGRAMFILES(X86)"] {
        if let Some(base) = std::env::var_os(env) {
            roots.push(PathBuf::from(base).join("Wabbajack"));
        }
    }
    roots.push(wj_dir());
    if let Some(h) = registry_wabbajack_dir() {
        roots.push(h.clone());
        if let Some(p) = h.parent() {
            roots.push(p.to_path_buf());
        }
    }
    roots
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

/// Locate `wabbajack-cli.exe`: an explicit path, `$WABBAJACK_CLI`, `PATH`, the
/// `wabbajack:` protocol handler, Wabbajack's saved settings, then the usual install
/// roots, newest version first.
pub fn find_wabbajack_cli(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(Some(p.to_path_buf()));
        }
        if p.is_dir() {
            if let Some(found) = cli_from_app_dir(p) {
                return Ok(Some(found));
            }
        }
        bail!("--wabbajack-cli: no wabbajack-cli.exe at {}", p.display());
    }
    if let Some(env) = std::env::var_os("WABBAJACK_CLI").map(PathBuf::from).filter(|p| p.is_file()) {
        return Ok(Some(env));
    }
    if let Some(p) = ["wabbajack-cli", "wabbajack-cli.exe"].into_iter().find_map(which) {
        return Ok(Some(p));
    }
    if let Some(found) = registry_wabbajack_dir().and_then(|h| cli_from_app_dir(&h)) {
        return Ok(Some(found));
    }
    if let Some(found) = saved_settings_dirs().iter().find_map(|d| cli_from_app_dir(d)) {
        return Ok(Some(found));
    }
    for root in scan_roots().into_iter().filter(|r| r.is_dir()) {
        if let Some(found) = cli_from_app_dir(&root) {
            return Ok(Some(found));
        }
        let mut versions: Vec<PathBuf> = sorted_children(&root).into_iter().filter(|d| d.is_dir()).collect();
        versions.sort_by_key(|d| std::cmp::Reverse(version_key(&file_name(d))));
        if let Some(found) = versions.iter().find_map(|d| cli_from_app_dir(d)) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Unpack the official Wabbajack release into `tools/wabbajack/<version>/`. The release
/// publishes `<version>.zip`, the unpacked application with the CLI, so no installer
/// has to run.
pub fn download_wabbajack_cli(rep: &dyn Reporter) -> Result<PathBuf> {
    let release: Value = http_client(Duration::from_secs(60))
        .get(WJ_LATEST_RELEASE)
        .header("Accept", "application/vnd.github+json")
        .send()?
        .error_for_status()?
        .json()?;
    let version = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start_matches('v')
        .to_string();
    let asset = release
        .get("assets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|a| a.get("name").and_then(Value::as_str).is_some_and(|n| n.ends_with(".zip")))
        .ok_or_else(|| anyhow!("the latest Wabbajack release publishes no .zip asset; install Wabbajack yourself and pass --wabbajack-cli"))?;
    let name = asset.get("name").and_then(Value::as_str).unwrap_or("wabbajack.zip");
    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("{name} has no download URL"))?;
    let folder = if version.is_empty() {
        name.trim_end_matches(".zip").to_string()
    } else {
        version.clone()
    };
    let target = wj_dir().join(folder);
    if let Some(existing) = cli_from_app_dir(&target) {
        return Ok(existing);
    }
    fs::create_dir_all(cache_dir())?;
    let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
    rep.log(&format!("Wabbajack {version} ({})", human(size)));
    let archive = download_cached(url, rep)?;
    fs::create_dir_all(&target)?;
    let file = fs::File::open(&archive)?;
    zip::ZipArchive::new(file)
        .and_then(|mut z| z.extract(&target))
        .with_context(|| format!("unpacking {}", archive.display()))?;
    if let Some(found) = cli_from_app_dir(&target) {
        return Ok(found);
    }
    // Some releases wrap everything in a single folder.
    let mut hits: Vec<PathBuf> = walkdir::WalkDir::new(&target)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().eq_ignore_ascii_case("wabbajack-cli.exe"))
        .map(|e| e.into_path())
        .collect();
    hits.sort();
    hits.into_iter().next().ok_or_else(|| anyhow!("{name} contains no wabbajack-cli.exe"))
}

// ----------------------------------------------------------------- the settings file

fn profiles(instance: &Path) -> Vec<String> {
    sorted_children(&instance.join("profiles"))
        .iter()
        .filter(|d| d.is_dir())
        .map(|d| file_name(d))
        .collect()
}

/// Top-level `*.log` files: `Ignore` matches prefixes, not globs.
fn root_logs(instance: &Path) -> Vec<String> {
    sorted_children(instance)
        .iter()
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "log"))
        .map(|p| file_name(p))
        .collect()
}

fn stock_game_dir(instance: &Path, led: &Ledger) -> Option<PathBuf> {
    if let Some(p) = led.data.game.stock_game_dir.as_deref().filter(|s| !s.is_empty()).map(PathBuf::from) {
        if p.is_dir() {
            return Some(p);
        }
    }
    Some(instance.join("Stock Game")).filter(|p| p.is_dir())
}

pub fn collection_url(led: &Ledger, slug: Option<&str>) -> String {
    match (led.data.game.domain.as_deref().filter(|d| !d.is_empty()), slug.filter(|s| !s.is_empty())) {
        (Some(d), Some(s)) => format!("https://www.nexusmods.com/games/{d}/collections/{s}"),
        _ => String::new(),
    }
}

/// Modlist metadata derived from the ledger, before overrides.
#[derive(Debug, Clone)]
pub struct Defaults {
    pub name: String,
    pub author: String,
    pub description: String,
    pub version: String,
    pub website: String,
    pub readme: String,
    pub profile: String,
    pub game: String,
}

impl Defaults {
    pub fn from_ledger(led: &Ledger) -> Result<Self> {
        let base = led.base_layer();
        let pick = |f: fn(&ledger::Layer) -> &str| base.map(f).filter(|s| !s.is_empty());
        let name = pick(|l| &l.name).or(pick(|l| &l.slug)).unwrap_or("Modlist").to_string();
        let author = pick(|l| &l.author).unwrap_or("Unknown").to_string();
        let url = collection_url(led, base.map(|l| l.slug.as_str()));
        let mut description = format!("{name} by {author}. Converted from a Nexus Mods collection with collections2mo2.");
        if !url.is_empty() {
            description.push_str(&format!(" Source collection: {url}"));
        }
        let profile = pick(|l| &l.profile)
            .map(str::to_string)
            .or_else(|| profiles(&led.instance_dir).into_iter().next())
            .unwrap_or_else(|| name.clone());
        let revision = base.map(|l| l.revision).filter(|r| *r != 0).unwrap_or(1);
        let game = &led.data.game;
        Ok(Self {
            game: game_name(game.domain.as_deref(), game.mo2_name.as_deref())?,
            version: dotnet_version(&revision.to_string()),
            website: url.clone(),
            readme: url,
            name,
            author,
            description,
            profile,
        })
    }
}

/// Overrides for [`build_settings`]; `None` keeps the ledger-derived default.
#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub name: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub version: Option<String>,
    pub website: Option<String>,
    pub readme: Option<String>,
    pub image: Option<PathBuf>,
    pub output: Option<PathBuf>,
}

/// The `CompilerSettings` JSON for this instance, keys spelled as Wabbajack 4.x reads them.
pub fn build_settings(instance: &Path, led: &Ledger, meta: &Metadata, no_match_include: Option<Vec<String>>) -> Result<Value> {
    let d = Defaults::from_ledger(led)?;
    let list_name = meta.name.clone().filter(|s| !s.is_empty()).unwrap_or(d.name.clone());
    let all_profiles = profiles(instance);
    let profile = if all_profiles.contains(&d.profile) || all_profiles.is_empty() {
        d.profile.clone()
    } else {
        all_profiles[0].clone()
    };
    let additional: Vec<&String> = all_profiles.iter().filter(|p| **p != profile).collect();
    let out_file = meta
        .output
        .clone()
        .unwrap_or_else(|| instance.join(OUTPUT_SUBDIR).join(format!("{}.wabbajack", safe_name(&list_name))));
    let mut ignore: Vec<String> = DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect();
    ignore.extend(root_logs(instance));
    let description = meta.description.clone().filter(|s| !s.is_empty()).unwrap_or(d.description);
    let version = dotnet_version(meta.version.as_deref().filter(|s| !s.is_empty()).unwrap_or(&d.version));
    let nomatch = no_match_include.unwrap_or_else(|| DEFAULT_NOMATCH_INCLUDE.iter().map(|s| s.to_string()).collect());
    Ok(json!({
        "ModlistIsNSFW": false,
        "Source": win(instance),
        "Downloads": win(&led.downloads_dir()),
        "Game": d.game,
        "OutputFile": win(&out_file),
        "ModListImage": meta.image.as_deref().map(win).unwrap_or_default(),
        "UseGamePaths": true,
        "UseTextureRecompression": false,
        "OtherGames": [],
        "MaxVerificationTime": "00:01:00",
        "ModListName": list_name,
        "ModListAuthor": meta.author.clone().filter(|s| !s.is_empty()).unwrap_or(d.author),
        "ModListDescription": description,
        "ModListReadme": meta.readme.clone().unwrap_or(d.readme),
        "ModListWebsite": meta.website.clone().unwrap_or(d.website),
        "ModListCommunity": "",
        "ModlistVersion": version,
        "PublishUpdate": false,
        "MachineUrl": "",
        "AutoGenerateReport": false,
        "Profile": profile,
        "AdditionalProfiles": additional,
        "NoMatchInclude": nomatch,
        "Include": [],
        "Ignore": ignore,
        "AlwaysEnabled": [],
        // `Version` is what the compiler copies onto the modlist; `ModlistVersion` is
        // obsolete but still round-tripped by the GUI. `Description` is the GUI's twin
        // of `ModListDescription`.
        "Version": version,
        "Description": description,
    }))
}

fn s<'a>(settings: &'a Value, key: &str) -> &'a str {
    settings.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn settings_path(instance: &Path, settings: &Value) -> PathBuf {
    instance.join(format!("{}{SETTINGS_SUFFIX}", safe_name(s(settings, "ModListName"))))
}

/// Write `<instance>/<name>.compiler_settings` atomically.
pub fn write_settings(instance: &Path, settings: &Value) -> Result<PathBuf> {
    let path = settings_path(instance, settings);
    let tmp = path.with_file_name(format!("{}.tmp{}", file_name(&path), std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(settings)? + "\n")?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// A solid-colour PNG so `ModListImage` is never empty: Wabbajack resizes the image while
/// exporting, and an empty one is an easy way to lose a long compile.
pub fn write_placeholder_image(path: &Path, width: u32, height: u32) -> Result<PathBuf> {
    let row: Vec<u8> = std::iter::once(0u8)
        .chain(std::iter::repeat_n([28u8, 32, 40], width as usize).flatten())
        .collect();
    let raw = row.repeat(height as usize);
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(&raw)?;
    let idat = enc.finish()?;
    let chunk = |tag: &[u8], data: &[u8]| {
        let mut c = (data.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(tag);
        c.extend_from_slice(data);
        let mut h = crc32fast::Hasher::new();
        h.update(tag);
        h.update(data);
        c.extend_from_slice(&h.finalize().to_be_bytes());
        c
    };
    let mut ihdr = width.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &ihdr));
    png.extend(chunk(b"IDAT", &idat));
    png.extend(chunk(b"IEND", b""));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, png)?;
    Ok(path.to_path_buf())
}

// ------------------------------------------------------------ the pre-compile checklist

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveSource {
    Nexus,
    Direct,
    Unrecognised,
    Missing,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ArchiveCheck {
    pub name: String,
    pub source: ArchiveSource,
    pub detail: String,
    /// The parsed `[General]` block, reused for tool and companion-mod tracing.
    #[serde(skip)]
    pub meta: BTreeMap<String, String>,
}

impl ArchiveCheck {
    pub fn ok(&self) -> bool {
        matches!(self.source, ArchiveSource::Nexus | ArchiveSource::Direct)
    }
    fn meta(&self, key: &str) -> &str {
        self.meta.get(key).map(String::as_str).unwrap_or("")
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct InlineEntry {
    pub path: String,
    pub size: u64,
    pub reason: String,
}

/// A folder the compiler can reproduce from a `downloads/` archive: it costs nothing in
/// the `.wabbajack`, so it is reported apart from the inlined ones.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TracedEntry {
    pub path: String,
    pub archive: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Checklist {
    pub archives: Vec<ArchiveCheck>,
    pub inlined: Vec<InlineEntry>,
    pub traced: Vec<TracedEntry>,
    pub game_state: Vec<InlineEntry>,
    pub stock_game: Option<PathBuf>,
    pub instance_path_len: usize,
    pub warnings: Vec<String>,
}

impl Checklist {
    pub fn bad_archives(&self) -> Vec<&ArchiveCheck> {
        self.archives.iter().filter(|a| !a.ok()).collect()
    }
    pub fn inlined_bytes(&self) -> u64 {
        self.inlined.iter().map(|e| e.size).sum()
    }
}

/// The `[General]` block of an MO2 `.meta` / `meta.ini`, values trimmed.
pub fn read_meta(path: &Path) -> BTreeMap<String, String> {
    let Ok(ini) = crate::util::Ini::read(path) else { return BTreeMap::new() };
    ini.sections
        .iter()
        .find(|(n, _)| n == "General")
        .map(|(_, kv)| kv.iter().map(|(k, v)| (k.clone(), v.trim().to_string())).collect())
        .unwrap_or_default()
}

/// What Wabbajack's downloaders look for: `gameName`/`modID`/`fileID` (Nexus) or
/// `directURL` (HTTP).
pub fn classify_meta(meta: &BTreeMap<String, String>) -> (ArchiveSource, String) {
    if meta.is_empty() {
        return (ArchiveSource::Unrecognised, "no [General] section".into());
    }
    let get = |k: &str| meta.get(k).map(String::as_str).unwrap_or("");
    let (mod_id, file_id, game) = (get("modID"), get("fileID"), get("gameName"));
    if !game.is_empty() && !["", "0"].contains(&mod_id) && !["", "0"].contains(&file_id) {
        return (ArchiveSource::Nexus, format!("{game} {mod_id}/{file_id}"));
    }
    let direct = Some(get("directURL")).filter(|s| !s.is_empty()).unwrap_or(get("url"));
    if direct.starts_with("http://") || direct.starts_with("https://") {
        return (ArchiveSource::Direct, direct.into());
    }
    (ArchiveSource::Unrecognised, "no Nexus modID/fileID and no directURL".into())
}

/// Every archive in `downloads/` and whether its `.meta` resolves, parsed in parallel.
pub fn check_downloads(downloads: &Path) -> Vec<ArchiveCheck> {
    sorted_children(downloads)
        .into_par_iter()
        .filter(|p| p.is_file() && !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("meta")))
        .map(|p| {
            let name = file_name(&p);
            let meta_path = p.with_file_name(format!("{name}.meta"));
            if !meta_path.is_file() {
                return ArchiveCheck {
                    name,
                    source: ArchiveSource::Missing,
                    detail: "no .meta sidecar".into(),
                    meta: BTreeMap::new(),
                };
            }
            let meta = read_meta(&meta_path);
            let (source, detail) = classify_meta(&meta);
            ArchiveCheck { name, source, detail, meta }
        })
        .collect()
}

struct Tracer<'a> {
    led: &'a Ledger,
    archives: &'a [ArchiveCheck],
    by_name: std::collections::HashMap<String, &'a ArchiveCheck>,
}

impl<'a> Tracer<'a> {
    fn new(led: &'a Ledger, archives: &'a [ArchiveCheck]) -> Self {
        Self {
            led,
            archives,
            by_name: archives.iter().map(|a| (a.name.to_lowercase(), a)).collect(),
        }
    }

    fn ok(&self) -> impl Iterator<Item = &'a ArchiveCheck> {
        self.archives.iter().filter(|a| a.ok())
    }

    /// The archive `<mod_dir>/meta.ini`'s `installationFile=` names, if it resolves.
    fn via_installation_file(&self, mod_dir: &Path) -> Option<&'a ArchiveCheck> {
        let ini = mod_dir.join("meta.ini");
        if !ini.is_file() {
            return None;
        }
        let name = read_meta(&ini).get("installationFile").cloned().unwrap_or_default();
        if name.is_empty() {
            return None;
        }
        self.by_name.get(&name.to_lowercase()).copied().filter(|a| a.ok())
    }

    /// The archive a tool's `companion_mods` record points at, for a companion mod that
    /// has no (or lost its) `meta.ini`.
    fn via_companion_record(&self, folder: &str) -> Option<&'a ArchiveCheck> {
        let as_str = |v: &Value| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        for owner in self.led.owners_of(folder) {
            let Some(tool_id) = owner.strip_prefix("tool:") else { continue };
            let Some(record) = self.led.data.tools.get(tool_id) else { continue };
            for c in record.get("companion_mods").and_then(Value::as_array).into_iter().flatten() {
                if c.get("folder").and_then(Value::as_str) != Some(folder) {
                    continue;
                }
                let (m, f) = (
                    c.get("mod_id").map(as_str).unwrap_or_default(),
                    c.get("file_id").map(as_str).unwrap_or_default(),
                );
                if m.is_empty() || f.is_empty() || m == "0" || f == "0" {
                    continue;
                }
                if let Some(a) = self.ok().find(|a| a.meta("modID") == m && a.meta("fileID") == f) {
                    return Some(a);
                }
            }
        }
        None
    }

    fn mod_archive(&self, mod_dir: &Path, folder: &str) -> Option<&'a ArchiveCheck> {
        self.via_installation_file(mod_dir).or_else(|| self.via_companion_record(folder))
    }

    /// The archive behind `Tools/<tool_id>`: by display name (`modName`), then by the
    /// recorded source, then a loose substring match.
    fn tool_archive(&self, tool_id: &str) -> Option<&'a ArchiveCheck> {
        let empty = json!({});
        let record = self.led.data.tools.get(tool_id).unwrap_or(&empty);
        let name = record.get("name").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
        let source = record.get("source").unwrap_or(&empty);
        let field = |k: &str| match source.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(v) => v.to_string(),
        };
        if !name.is_empty() {
            if let Some(a) = self.ok().find(|a| a.meta("modName").trim().to_lowercase() == name) {
                return Some(a);
            }
        }
        let hit = match field("type").as_str() {
            "nexus" => {
                let (domain, mod_id) = (field("domain").to_lowercase(), field("mod_id"));
                if domain.is_empty() || mod_id.is_empty() {
                    None
                } else {
                    self.ok().find(|a| a.meta("gameName").to_lowercase() == domain && a.meta("modID") == mod_id)
                }
            }
            "direct" => {
                let url = field("url");
                if url.is_empty() {
                    None
                } else {
                    self.ok().find(|a| a.meta("directURL") == url)
                }
            }
            "github" => Regex::new(&field("asset"))
                .ok()
                .filter(|_| !field("asset").is_empty())
                .and_then(|re| self.ok().find(|a| re.is_match(&a.name))),
            _ => None,
        };
        if hit.is_some() || name.is_empty() {
            return hit;
        }
        self.ok()
            .find(|a| a.name.to_lowercase().contains(&name) || a.meta("directURL").to_lowercase().contains(&name))
    }
}

/// Split `mods/` and `Tools/` into folders a `downloads/` archive reproduces and folders
/// that will be stored inside the `.wabbajack`. Folders are sized in parallel.
fn classify_mod_and_tool_folders(instance: &Path, led: &Ledger, archives: &[ArchiveCheck]) -> (Vec<InlineEntry>, Vec<TracedEntry>) {
    enum Out {
        Inline(InlineEntry),
        Traced(TracedEntry),
        Skip,
    }
    let tracer = Tracer::new(led, archives);
    let separators = led.separator_folders();
    let mods: Vec<PathBuf> = sorted_children(&instance.join("mods")).into_iter().filter(|p| p.is_dir()).collect();
    let tools: Vec<PathBuf> = sorted_children(&instance.join("Tools")).into_iter().filter(|p| p.is_dir()).collect();
    let mod_rows: Vec<Out> = mods
        .par_iter()
        .map(|child| {
            let name = file_name(child);
            if separators.contains(&name) || led.data.mods.get(&name).is_some_and(|r| !r.md5.is_empty()) {
                return Out::Skip;
            }
            if let Some(a) = tracer.mod_archive(child, &name) {
                return Out::Traced(TracedEntry {
                    path: rel(child, instance),
                    archive: a.name.clone(),
                });
            }
            let reason = if led.owners_of(&name) == [ledger::USER_OWNER] {
                "user mod"
            } else {
                "no archive recorded"
            };
            Out::Inline(InlineEntry {
                path: rel(child, instance),
                size: dir_size(child),
                reason: reason.into(),
            })
        })
        .collect();
    let tool_rows: Vec<Out> = tools
        .par_iter()
        .map(|child| match tracer.tool_archive(&file_name(child)) {
            Some(a) => Out::Traced(TracedEntry {
                path: rel(child, instance),
                archive: a.name.clone(),
            }),
            None => Out::Inline(InlineEntry {
                path: rel(child, instance),
                size: dir_size(child),
                reason: "tool binaries".into(),
            }),
        })
        .collect();
    let (mut inlined, mut traced) = (Vec::new(), Vec::new());
    for row in mod_rows.into_iter().chain(tool_rows) {
        match row {
            Out::Inline(e) => inlined.push(e),
            Out::Traced(t) => traced.push(t),
            Out::Skip => {}
        }
    }
    (inlined, traced)
}

fn read_build_meta(instance: &Path) -> serde_json::Map<String, Value> {
    fs::read_to_string(instance.join(BUILD_META))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Top-level instance entries the MO2 release archive in `downloads/` accounts for, as
/// `c2mo2 build` recorded them (`mo2_top_level`). Empty for an instance built before
/// that archive was copied there.
fn release_archives_covered(instance: &Path, build_meta: &serde_json::Map<String, Value>) -> HashSet<String> {
    let version = build_meta.get("mo2_version").and_then(Value::as_str).unwrap_or("");
    let top: Vec<&str> = build_meta
        .get("mo2_top_level")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if version.is_empty() || top.is_empty() {
        return HashSet::new();
    }
    let archive = ledger::downloads_dir(instance).join(format!("Mod.Organizer-{version}.7z"));
    let meta = archive.with_file_name(format!("{}.meta", file_name(&archive)));
    if !archive.is_file() || !meta.is_file() {
        return HashSet::new();
    }
    match classify_meta(&read_meta(&meta)).0 {
        ArchiveSource::Nexus | ArchiveSource::Direct => top.iter().map(|n| n.to_lowercase()).collect(),
        _ => HashSet::new(),
    }
}

/// MO2's own top-level files that no archive in `downloads/` can produce.
pub fn check_program_files(instance: &Path, led: &Ledger) -> Vec<InlineEntry> {
    let covered = release_archives_covered(instance, &read_build_meta(instance));
    let mut skip: HashSet<String> = DEFAULT_IGNORE.iter().map(|s| s.to_lowercase()).collect();
    skip.extend(["mods", "downloads", "profiles", "tools", "webcache", "saves", "__temp__"].map(String::from));
    if let Some(stock) = stock_game_dir(instance, led) {
        skip.insert(file_name(&stock).to_lowercase());
    }
    let children: Vec<PathBuf> = sorted_children(instance)
        .into_iter()
        .filter(|c| {
            let n = file_name(c);
            let l = n.to_lowercase();
            !skip.contains(&l) && !n.ends_with(SETTINGS_SUFFIX) && !n.ends_with(".log") && !covered.contains(&l)
        })
        .collect();
    children
        .par_iter()
        .map(|c| InlineEntry {
            path: rel(c, instance),
            size: entry_size(c),
            reason: "MO2 program file".into(),
        })
        .collect()
}

/// Dot-prefixed tool state in the Stock Game copy (e.g. a runtime swapper's backups and
/// lock files), which no game hash accounts for and which would otherwise be fatal
/// ("No Match in Stack").
pub fn check_game_state(instance: &Path, led: &Ledger) -> Vec<InlineEntry> {
    let Some(stock) = stock_game_dir(instance, led) else { return vec![] };
    sorted_children(&stock)
        .par_iter()
        .filter(|c| file_name(c).starts_with('.'))
        .map(|c| InlineEntry {
            path: rel(c, instance),
            size: entry_size(c),
            reason: "game-folder tool state".into(),
        })
        .collect()
}

/// `NoMatchInclude`: `Tools` plus everything else with no archive behind it.
pub fn no_match_include(checklist: &Checklist) -> Vec<String> {
    let mut out: Vec<String> = DEFAULT_NOMATCH_INCLUDE.iter().map(|s| s.to_string()).collect();
    let covered: Vec<String> = DEFAULT_NOMATCH_INCLUDE.iter().map(|s| s.to_lowercase()).collect();
    for e in checklist.inlined.iter().chain(&checklist.game_state) {
        let l = e.path.to_lowercase();
        if covered.iter().any(|c| l == *c || l.starts_with(&format!("{c}\\"))) {
            continue;
        }
        out.push(e.path.clone());
    }
    out
}

pub fn precompile_checklist(instance: &Path, led: &Ledger) -> Checklist {
    let archives = check_downloads(&led.downloads_dir());
    let ((mut inlined, traced), (program, game_state)) = rayon::join(
        || classify_mod_and_tool_folders(instance, led, &archives),
        || (check_program_files(instance, led), check_game_state(instance, led)),
    );
    inlined.extend(program);
    let mut c = Checklist {
        archives,
        inlined,
        traced,
        game_state,
        stock_game: stock_game_dir(instance, led),
        instance_path_len: instance.to_string_lossy().chars().count(),
        warnings: vec![],
    };
    let bad = c.bad_archives().len();
    if bad > 0 {
        c.warnings.push(format!(
            "{bad} archive(s) in downloads/ have no usable .meta; the compiler will abort on the first one ('No download metadata found for ...')"
        ));
    }
    if c.inlined_bytes() > INLINE_WARN_BYTES {
        c.warnings.push(format!(
            "{} of files have no download behind them and will be stored inside the .wabbajack (over the {} rule of thumb); consider trimming Tools/ or user mods",
            human(c.inlined_bytes()),
            human(INLINE_WARN_BYTES)
        ));
    }
    let program: u64 = c.inlined.iter().filter(|e| e.reason == "MO2 program file").map(|e| e.size).sum();
    if program > 0 {
        if !release_archives_covered(instance, &read_build_meta(instance)).is_empty() {
            c.warnings.push(format!(
                "{} of instance-specific top-level files (ModOrganizer.ini, the c2mo2 ledger, portable.txt, ...) will be inlined -- there is no archive these could come from, which is expected and usually small",
                human(program)
            ));
        } else {
            c.warnings.push(format!(
                "{} of Mod Organizer's own program files will be inlined: no Mod.Organizer-<version>.7z (with a resolving .meta) was found in downloads/, so the compiler has nothing to match them against. This instance was likely built before `c2mo2 build` started copying that archive into downloads/ for this reason; re-run `c2mo2 build` to add it",
                human(program)
            ));
        }
    }
    if c.stock_game.is_none() {
        c.warnings.push(
            "no Stock Game folder: the compile will reference the user's own game install directly, so any file the collection patched in place cannot be reproduced".into(),
        );
    }
    if c.instance_path_len > LONG_PATH_CHARS {
        c.warnings.push(format!(
            "instance path is {} characters; Wabbajack nests temporary folders under it and Windows still caps full paths at 260",
            c.instance_path_len
        ));
    }
    c
}

pub fn report_checklist(c: &Checklist, rep: &dyn Reporter) {
    let nexus = c.archives.iter().filter(|a| a.source == ArchiveSource::Nexus).count();
    let direct = c.archives.iter().filter(|a| a.source == ArchiveSource::Direct).count();
    let bad = c.bad_archives();
    rep.log(&format!(
        "downloads: {} archive(s); {nexus} Nexus, {direct} direct URL, {} unusable",
        c.archives.len(),
        bad.len()
    ));
    for b in bad.iter().take(LISTED) {
        rep.log(&format!("  ! {}: {}", b.name, b.detail));
    }
    if bad.len() > LISTED {
        rep.log(&format!("  ! ... and {} more", bad.len() - LISTED));
    }
    if !c.traced.is_empty() {
        rep.log(&format!(
            "traced to a downloads/ archive (not inlined): {} folder(s) -- tool binaries and tool-owned companion mods the compiler can reference instead of storing",
            c.traced.len()
        ));
    }
    rep.log(&format!(
        "inlined into the modlist: {} folder(s), {}",
        c.inlined.len(),
        human(c.inlined_bytes())
    ));
    let mut by_size: Vec<&InlineEntry> = c.inlined.iter().collect();
    by_size.sort_by_key(|e| std::cmp::Reverse(e.size));
    for e in by_size.iter().take(LISTED) {
        rep.log(&format!("  - {}  {}  ({})", e.path, human(e.size), e.reason));
    }
    if c.inlined.len() > LISTED {
        rep.log(&format!("  - ... and {} more", c.inlined.len() - LISTED));
    }
    if let Some(s) = &c.stock_game {
        rep.log(&format!("Stock Game: {}", s.display()));
    }
    for e in &c.game_state {
        rep.log(&format!(
            "  ~ {}  {}  ({}; most of it should match the installed game, only leftovers are stored)",
            e.path,
            human(e.size),
            e.reason
        ));
    }
    for w in &c.warnings {
        rep.warn(w);
    }
}

// ------------------------------------------------------------------------ the compile

/// `wabbajack-cli.exe compile -i <settings> -o <output dir>`, streamed line by line.
///
/// Nothing written here may live under the compile source while the compiler runs: it
/// hashes every file under `Source` before consulting `Ignore` and fails on a file held
/// open for writing. So the transcript goes to a scratch directory (also the compiler's
/// working directory, where it keeps its own log) and is moved to `log_file` at the end.
pub fn run_compile(cli: &Path, settings_file: &Path, output_file: &Path, log_file: Option<&Path>, rep: &dyn Reporter) -> Result<i32> {
    let out_dir = output_file.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(out_dir)?;
    let args = [
        "compile".to_string(),
        "-i".into(),
        settings_file.display().to_string(),
        "-o".into(),
        out_dir.display().to_string(),
    ];
    let shown: Vec<String> = std::iter::once(cli.display().to_string())
        .chain(args.iter().cloned())
        .map(|c| if c.contains(' ') { format!("\"{c}\"") } else { c })
        .collect();
    rep.log(&format!("running: {}", shown.join(" ")));

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let work = std::env::temp_dir().join(format!("c2mo2-wabbajack-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&work)?;
    let scratch_log = work.join("compile.log");
    let result = (|| -> Result<i32> {
        let mut handle = fs::File::create(&scratch_log)?;
        let mut child = command(cli)
            .args(&args)
            .current_dir(&work)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // stdout and stderr interleaved through one channel, as `2>&1` would.
        let (tx, rx) = crossbeam_channel::unbounded::<String>();
        let pipes: Vec<Box<dyn std::io::Read + Send>> = vec![Box::new(child.stdout.take().expect("piped")), Box::new(child.stderr.take().expect("piped"))];
        let readers: Vec<_> = pipes
            .into_iter()
            .map(|pipe| {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    for chunk in BufReader::new(pipe).split(b'\n').map_while(|r| r.ok()) {
                        let line = String::from_utf8_lossy(&chunk).trim_end_matches('\r').to_string();
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                })
            })
            .collect();
        drop(tx);
        for line in rx {
            writeln!(handle, "{line}")?;
            handle.flush()?;
            rep.log(&line);
        }
        for r in readers {
            let _ = r.join();
        }
        let code = child.wait()?.code().unwrap_or(1);
        drop(handle);
        if let Some(log) = log_file {
            if let Some(p) = log.parent() {
                fs::create_dir_all(p)?;
            }
            if fs::rename(&scratch_log, log).is_err() {
                fs::copy(&scratch_log, log)?;
            }
        }
        Ok(code)
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

/// Merge a `wabbajack` section into the instance ledger.
pub fn record_in_ledger(instance: &Path, settings_file: &Path, output_file: &Path, version: &str, compiled_at: Option<&str>) -> Result<PathBuf> {
    let mut led = Ledger::load(instance);
    led.data.extra.insert(
        "wabbajack".into(),
        json!({
            "settings": settings_file.display().to_string(),
            "output": output_file.display().to_string(),
            "version": version,
            "compiled_at": compiled_at,
        }),
    );
    led.save()
}

// ---------------------------------------------------------------------------- command

/// Options for [`run_wabbajack`].
#[derive(Debug, Clone, Default)]
pub struct WabbajackOptions {
    pub instance: PathBuf,
    pub meta: Metadata,
    pub wabbajack_cli: Option<PathBuf>,
    pub dry_run: bool,
}

/// `c2mo2 wabbajack`. Returns the exit code.
pub fn run_wabbajack(opts: &WabbajackOptions, rep: &dyn Reporter) -> i32 {
    rep.stage("wabbajack", None);
    let instance = std::path::absolute(&opts.instance).unwrap_or_else(|_| opts.instance.clone());
    if !instance.is_dir() {
        rep.warn(&format!("{} is not a directory", instance.display()));
        return 1;
    }
    migrate_legacy_instance(&Paths::for_instance(&instance), rep);
    if !instance.join(LEDGER_NAME).exists() {
        rep.warn(&format!(
            "{} not found: this does not look like a c2mo2 instance (run `c2mo2 create` first)",
            instance.join(LEDGER_NAME).display()
        ));
        return 1;
    }
    let led = Ledger::load(&instance);
    let checklist = precompile_checklist(&instance, &led);
    let mut settings = match build_settings(&instance, &led, &opts.meta, Some(no_match_include(&checklist))) {
        Ok(s) => s,
        Err(e) => {
            rep.warn(&format!("{e:#}"));
            return 1;
        }
    };
    let out_dir = instance.join(OUTPUT_SUBDIR);
    let step = (|| -> Result<PathBuf> {
        fs::create_dir_all(&out_dir)?;
        if s(&settings, "ModListImage").is_empty() {
            let image = write_placeholder_image(&out_dir.join(format!("{}.png", safe_name(s(&settings, "ModListName")))), 640, 360)?;
            settings["ModListImage"] = Value::String(win(&image));
            rep.log(&format!("no --image given; wrote a placeholder at {}", image.display()));
        }
        write_settings(&instance, &settings)
    })();
    let written = match step {
        Ok(p) => p,
        Err(e) => {
            rep.warn(&format!("{e:#}"));
            return 1;
        }
    };
    rep.log(&format!("wrote {}", written.display()));
    rep.log(&format!(
        "modlist: {} {} by {} [{}]",
        s(&settings, "ModListName"),
        s(&settings, "ModlistVersion"),
        s(&settings, "ModListAuthor"),
        s(&settings, "Game")
    ));
    let additional: Vec<&str> = settings["AdditionalProfiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    rep.log(&format!(
        "profile: {}  additional: {}",
        s(&settings, "Profile"),
        if additional.is_empty() { "none".into() } else { additional.join(", ") }
    ));
    report_checklist(&checklist, rep);

    let output_file = PathBuf::from(s(&settings, "OutputFile").replace('\\', std::path::MAIN_SEPARATOR_STR));
    if opts.dry_run {
        let cli = find_wabbajack_cli(opts.wabbajack_cli.as_deref()).unwrap_or_else(|e| {
            rep.warn(&format!("{e:#}"));
            None
        });
        match cli {
            Some(c) => rep.log(&format!("wabbajack-cli: {}", c.display())),
            None => rep.log("wabbajack-cli: not found (would download)"),
        }
        rep.done(
            "wabbajack",
            &format!("dry run; settings at {}, would write {}", written.display(), output_file.display()),
        );
        return 0;
    }

    let cli = match find_wabbajack_cli(opts.wabbajack_cli.as_deref()).and_then(|c| match c {
        Some(c) => Ok(c),
        None => {
            rep.log("no Wabbajack install found; fetching the official release");
            download_wabbajack_cli(rep)
        }
    }) {
        Ok(c) => c,
        Err(e) => {
            rep.warn(&format!("{e:#}"));
            rep.warn("pass --wabbajack-cli <path to wabbajack-cli.exe> to use an existing install");
            return 1;
        }
    };
    rep.log(&format!("wabbajack-cli: {}", cli.display()));
    if !checklist.bad_archives().is_empty() {
        rep.warn("compiling anyway, but the archives listed above have no usable .meta and the compiler is expected to stop on them");
    }
    let started = Instant::now();
    let log_file = out_dir.join("compile.log");
    let code = match run_compile(&cli, &written, &output_file, Some(&log_file), rep) {
        Ok(c) => c,
        Err(e) => {
            rep.warn(&format!("could not run wabbajack-cli: {e:#}"));
            return 1;
        }
    };
    let minutes = started.elapsed().as_secs_f64() / 60.0;
    if code != 0 || !output_file.exists() {
        rep.warn(&format!("wabbajack-cli compile exited {code} after {minutes:.1} min"));
        rep.warn(&format!("full compiler output: {}", log_file.display()));
        return if code == 0 { 1 } else { code };
    }
    let size = fs::metadata(&output_file).map(|m| m.len()).unwrap_or(0);
    if let Err(e) = record_in_ledger(
        &instance,
        &written,
        &output_file,
        s(&settings, "ModlistVersion"),
        Some(&chrono::Utc::now().to_rfc3339()),
    ) {
        rep.warn(&format!("could not record the compile in the ledger: {e:#}"));
    }
    rep.done("wabbajack", &format!("{} ({}) in {minutes:.1} min", output_file.display(), human(size)));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_versions() {
        assert_eq!(safe_name("A: B/C?"), "A BC");
        assert_eq!(safe_name(" .. "), "Modlist");
        assert_eq!(dotnet_version("68"), "68.0.0");
        assert_eq!(dotnet_version("1.2.0-rc1"), "1.2.0.1");
        assert_eq!(dotnet_version("x"), "0.0.1");
        assert_eq!(game_name(Some("skyrimspecialedition"), None).unwrap(), "SkyrimSpecialEdition");
        assert_eq!(game_name(None, Some("SkyrimSE")).unwrap(), "SkyrimSpecialEdition");
        assert!(game_name(None, None).is_err());
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1536), "1.5 KB");
    }

    #[test]
    fn meta_classification() {
        let m = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>();
        assert_eq!(
            classify_meta(&m(&[("gameName", "SkyrimSE"), ("modID", "1"), ("fileID", "2")])).0,
            ArchiveSource::Nexus
        );
        assert_eq!(classify_meta(&m(&[("directURL", "https://x/y.7z")])).0, ArchiveSource::Direct);
        assert_eq!(classify_meta(&m(&[("modID", "0")])).0, ArchiveSource::Unrecognised);
        assert_eq!(classify_meta(&BTreeMap::new()).0, ArchiveSource::Unrecognised);
    }

    #[test]
    fn placeholder_png() {
        let dir = tempfile::tempdir().unwrap();
        let p = write_placeholder_image(&dir.path().join("x.png"), 8, 4).unwrap();
        let bytes = fs::read(p).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(bytes.ends_with(&[0xAE, 0x42, 0x60, 0x82]));
    }

    #[test]
    fn nomatch_dedups_tools() {
        let c = Checklist {
            inlined: vec![
                InlineEntry {
                    path: "Tools\\DynDOLOD".into(),
                    size: 1,
                    reason: String::new(),
                },
                InlineEntry {
                    path: "mods\\Mine".into(),
                    size: 1,
                    reason: String::new(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(no_match_include(&c), vec!["Tools", "mods\\Mine"]);
    }
}
