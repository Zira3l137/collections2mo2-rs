//! Turn a generated portable MO2 instance into a runnable one.
//!
//! Lays the Mod Organizer 2 program files plus the Root Builder plugin on top of the
//! instance written by `profile`, optionally copies the game into `Stock Game`, and
//! rewrites `ModOrganizer.ini` so MO2 manages the copy.
//!
//! Release archives are cached in `<tools>/cache/` and also copied into the instance's
//! downloads folder with a `directURL` `.meta`, so a Wabbajack compile can reference
//! MO2's own files by hash instead of inlining them.
//!
//! The stock-game copy is a parallel, incremental tree copy (files with the same size
//! and mtime are skipped), replacing robocopy: it saturates the disk on every platform.
//!
//! `ModOrganizer.ini` is rewritten line by line, never through an INI parser: MO2 wraps
//! backslash paths in Qt's `@ByteArray(...)` and uses keys like `1\binary`.

use crate::util::py_repr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use once_cell::sync::Lazy;
use rayon::prelude::*;
use regex::Regex;
use serde_json::{json, Value};

use crate::downloader::{write_meta, MetaFields};
use crate::game_version::main_exe_for_display;
use crate::installer::rmtree;
use crate::reporter::Reporter;
use crate::sevenzip::{extract, list_archive, tools_dir};

pub const DEFAULT_MO2_VERSION: &str = "2.5.2";
pub const DEFAULT_ROOTBUILDER_VERSION: &str = "5.1.1";
pub const BUILD_META: &str = "c2mo2-build.json";

pub fn mo2_url(ver: &str) -> String {
    format!("https://github.com/ModOrganizer2/modorganizer/releases/download/v{ver}/Mod.Organizer-{ver}.7z")
}

pub fn rootbuilder_url(ver: &str) -> String {
    format!("https://github.com/Kezyma/ModOrganizer-Plugins/releases/download/rootbuilder/rootbuilder.{ver}.zip")
}

/// Instance-owned top-level paths that must survive an MO2 extraction.
const PROTECTED: [&str; 5] = ["mods", "profiles", "downloads", "overwrite", "ModOrganizer.ini"];
static DRIVE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z]:[\\/]").unwrap());
static QT_QUOTED_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"\\"(.*?)\\""#).unwrap());
static BINARY_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)\\binary=(.*)$").unwrap());
static WORKDIR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)\\workingDirectory=(.*)$").unwrap());
static ARGS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)\\arguments=(.*)$").unwrap());

pub fn cache_dir() -> PathBuf {
    tools_dir().join("cache")
}

/// Download `url` into the tools cache unless it is already there.
pub fn download_cached(url: &str, rep: &dyn Reporter) -> Result<PathBuf> {
    let name = url.rsplit('/').next().unwrap_or("download.bin");
    let dest = cache_dir().join(name);
    if fs::metadata(&dest).map(|m| m.len() > 0).unwrap_or(false) {
        rep.log(&format!("using cached {name} ({:.1} MB)", fs::metadata(&dest)?.len() as f64 / 1e6));
        return Ok(dest);
    }
    rep.log(&format!("downloading {url}"));
    crate::nexus::NexusClient::new(None)
        .download(url, &dest)
        .with_context(|| format!("downloading {url}"))?;
    Ok(dest)
}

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

fn move_path(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    if src.is_dir() {
        copy_tree(src, dst, None)?;
        rmtree(src);
    } else {
        fs::copy(src, dst)?;
        fs::remove_file(src)?;
    }
    Ok(())
}

fn merge_into(src_root: &Path, dest_root: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let mut entries: Vec<PathBuf> = fs::read_dir(src_root)?.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    let (mut moved, mut skipped) = (vec![], vec![]);
    for entry in entries {
        let name = entry.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let target = dest_root.join(&name);
        if PROTECTED.contains(&name.as_str()) && target.exists() {
            skipped.push(name);
            continue;
        }
        if target.is_dir() {
            rmtree(&target);
        } else if target.exists() {
            fs::remove_file(&target)?;
        }
        move_path(&entry, &target)?;
        moved.push(name);
    }
    Ok((moved, skipped))
}

fn temp_dir_in(parent: &Path, prefix: &str) -> Result<PathBuf> {
    let dir = parent.join(format!(".{prefix}{}", std::process::id()));
    rmtree(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn extract_mo2(archive: &Path, mo2_dir: &Path) -> Result<(Vec<String>, Vec<String>)> {
    fs::create_dir_all(mo2_dir)?;
    // Extract next to the instance so the merge is a rename, not a cross-volume copy.
    let tmp = temp_dir_in(mo2_dir, "c2mo2-mo2-")?;
    let res = extract(archive, &tmp, None).and_then(|_| merge_into(&flatten_single_root(&tmp), mo2_dir));
    rmtree(&tmp);
    res
}

fn extract_rootbuilder(archive: &Path, mo2_dir: &Path) -> Result<usize> {
    let plugins = mo2_dir.join("plugins");
    fs::create_dir_all(&plugins)?;
    let tmp = temp_dir_in(mo2_dir, "c2mo2-rootbuilder-")?;
    let res = (|| -> Result<usize> {
        extract(archive, &tmp, None)?;
        let src = fs::read_dir(&tmp)?
            .filter_map(|e| e.ok())
            .find(|e| e.path().is_dir() && e.file_name().to_string_lossy().eq_ignore_ascii_case("rootbuilder"))
            .map(|e| e.path())
            .unwrap_or_else(|| tmp.clone());
        let dest = plugins.join("rootbuilder");
        rmtree(&dest);
        move_path(&src, &dest)?;
        Ok(fs::read_dir(&dest)?.count())
    })();
    rmtree(&tmp);
    res
}

/// Top-level names an archive would merge into a fresh instance (one level inside a
/// single wrapping folder, if there is one).
pub fn archive_top_level_names(archive: &Path) -> Result<Vec<String>> {
    let entries = list_archive(archive)?;
    let mut top: Vec<String> = entries
        .iter()
        .filter(|e| !e.path.is_empty())
        .map(|e| e.path.split('/').next().unwrap_or("").to_string())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if top.len() == 1 {
        let prefix = format!("{}/", top[0]);
        let inner: std::collections::BTreeSet<String> = entries
            .iter()
            .filter_map(|e| e.path.strip_prefix(&prefix).map(|r| r.split('/').next().unwrap_or("").to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        if !inner.is_empty() {
            top = inner.into_iter().collect();
        }
    }
    Ok(top)
}

/// Copy a cached release archive into the instance's downloads folder with a `.meta`.
pub fn ensure_release_download(mo2_dir: &Path, archive: &Path, url: &str, mod_name: &str, version: &str) -> Result<PathBuf> {
    let dl = crate::ledger::downloads_dir(mo2_dir);
    fs::create_dir_all(&dl)?;
    let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let dest = dl.join(&name);
    if !dest.exists() {
        crate::util::link_or_copy(archive, &dest)?;
    }
    write_meta(
        &dest.with_file_name(format!("{name}.meta")),
        &MetaFields {
            game_name: "",
            mod_id: 0,
            file_id: 0,
            name: &name,
            mod_name,
            version,
            file_category: "",
            direct_url: Some(url),
            repository: "",
        },
    )?;
    Ok(dest)
}

// -- Stock game copy -------------------------------------------------------------------

/// Statistics from [`copy_tree`].
#[derive(Debug, Default, Clone, Copy)]
pub struct CopyStats {
    pub files: usize,
    pub copied: usize,
    pub bytes: u64,
}

/// Incremental, parallel tree copy: files whose size and mtime already match are
/// skipped; directories are created up front, files are copied on the rayon pool.
pub fn copy_tree(src: &Path, dst: &Path, rep: Option<&dyn Reporter>) -> Result<CopyStats> {
    let mut files = Vec::new();
    for e in walkdir::WalkDir::new(src).into_iter() {
        let e = e?;
        let rel = e.path().strip_prefix(src).expect("under src").to_path_buf();
        if e.file_type().is_dir() {
            fs::create_dir_all(dst.join(&rel))?;
        } else if e.file_type().is_file() {
            files.push((rel, e.metadata()?.len()));
        }
    }
    let total = files.len();
    let copied = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let bytes = AtomicU64::new(0);
    files.par_iter().try_for_each(|(rel, len)| -> Result<()> {
        if rep.is_some_and(|r| r.cancelled()) {
            anyhow::bail!("copy cancelled");
        }
        let from = src.join(rel);
        let to = dst.join(rel);
        let src_meta = fs::metadata(&from)?;
        let same = fs::metadata(&to)
            .map(|m| m.len() == *len && m.modified().ok() == src_meta.modified().ok())
            .unwrap_or(false);
        if !same {
            if to.exists() {
                let mut p = fs::metadata(&to)?.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(false);
                let _ = fs::set_permissions(&to, p);
            }
            fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
            let _ = filetime::set_file_mtime(&to, filetime::FileTime::from_last_modification_time(&src_meta));
            copied.fetch_add(1, Ordering::Relaxed);
            bytes.fetch_add(*len, Ordering::Relaxed);
        }
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(r) = rep {
            if n.is_multiple_of(250) || n == total {
                r.progress(n, Some(total), &format!("copying {}", rel.display()), None);
            }
        }
        Ok(())
    })?;
    Ok(CopyStats {
        files: total,
        copied: copied.into_inner(),
        bytes: bytes.into_inner(),
    })
}

pub fn read_ini_game_name(ini: &Path) -> Option<String> {
    let text = fs::read_to_string(ini).ok()?;
    let mut section = "";
    for line in text.lines() {
        let s = line.trim();
        if s.starts_with('[') && s.ends_with(']') {
            section = &s[1..s.len() - 1];
            continue;
        }
        if section == "General" {
            if let Some(v) = s.strip_prefix("gameName=") {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn ensure_stock_game(game_path: &Path, stock_dir: &Path, ini: &Path, force: bool, rep: &dyn Reporter) -> Result<PathBuf> {
    let main_exe = read_ini_game_name(ini).and_then(|g| main_exe_for_display(&g));
    if !force {
        if let Some(exe) = main_exe {
            if stock_dir.join(exe).exists() {
                rep.log(&format!(
                    "stock game copy already present at {} ({exe} found); skipping copy (use --force-stock to re-copy)",
                    stock_dir.display()
                ));
                return Ok(stock_dir.to_path_buf());
            }
        }
    }
    rep.log(&format!(
        "copying game files: {} -> {} (parallel copy) ...",
        game_path.display(),
        stock_dir.display()
    ));
    let start = Instant::now();
    let stats = copy_tree(game_path, stock_dir, Some(rep))?;
    rep.log(&format!(
        "stock game copy finished in {:.1}s: {} of {} files copied ({})",
        start.elapsed().as_secs_f64(),
        stats.copied,
        stats.files,
        crate::util::fmt_bytes(stats.bytes)
    ));
    rep.log(&format!(
        "note: Steam must be running to launch the game; mods and patchers (e.g. a collection's Runtime Swapper) \
         will modify the copy at {}, not your Steam install.",
        stock_dir.display()
    ));
    Ok(stock_dir.to_path_buf())
}

// -- ModOrganizer.ini rewrite ---------------------------------------------------------

/// MO2's own gamePath format: backslashes, `@ByteArray(...)`, each backslash doubled.
pub fn to_windows_bytearray(path: &str) -> String {
    format!("@ByteArray({})", path.replace('/', "\\").replace('\\', "\\\\"))
}

pub fn qt_unescape(v: &str) -> String {
    v.replace("\\\"", "\"").replace("\\\\", "\\")
}

pub fn qt_escape(v: &str) -> String {
    v.replace('\\', "\\\\").replace('"', "\\\"")
}

fn rebase_arguments(value: &str, rebase: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    if value.is_empty() || !value.contains("\\\"") {
        return None;
    }
    let mut changed = false;
    let out = QT_QUOTED_RE.replace_all(value, |caps: &regex::Captures| {
        let inner = qt_unescape(&caps[1]);
        match rebase(&inner) {
            Some(p) => {
                changed = true;
                qt_escape(&format!("\"{}\"", p.replace('/', "\\")))
            }
            None => caps[0].to_string(),
        }
    });
    changed.then(|| out.into_owned())
}

/// Line-based rewrite of gamePath/game_edition and customExecutables paths. Paths under
/// `source_game_path` are re-based onto `game_path`; working directories that do not
/// exist here (a curator's Steam path) fall back to `game_path`.
pub fn rewrite_ini(ini: &Path, game_path: &str, source_game_path: Option<&str>) -> Result<Vec<String>> {
    let text = fs::read_to_string(ini)?;
    let mut changes = Vec::new();
    let game_win = to_windows_bytearray(game_path);
    let game_fwd = game_path.replace('\\', "/");
    let source_fwd = source_game_path
        .map(|s| s.replace('\\', "/").trim_end_matches('/').to_string())
        .unwrap_or_default();
    let rebase = |value: &str| -> Option<String> {
        if source_fwd.is_empty() {
            return None;
        }
        let v = value.replace('\\', "/");
        let (vl, sl) = (v.to_lowercase(), source_fwd.to_lowercase());
        if vl == sl {
            return Some(game_fwd.clone());
        }
        if vl.starts_with(&format!("{sl}/")) {
            return Some(format!("{game_fwd}/{}", &v[source_fwd.len() + 1..]));
        }
        None
    };
    let mut out: Vec<String> = Vec::new();
    let mut section = String::new();
    let (mut seen_path, mut seen_edition) = (false, false);
    let close_general = |section: &str, out: &mut Vec<String>, changes: &mut Vec<String>, sp: &mut bool, se: &mut bool| {
        if section != "General" {
            return;
        }
        if !*sp {
            out.push(format!("gamePath={game_win}"));
            changes.push(format!("added gamePath={game_win}"));
            *sp = true;
        }
        if !*se {
            out.push("game_edition=Steam".into());
            changes.push("added game_edition=Steam".into());
            *se = true;
        }
    };
    for line in text.lines() {
        let s = line.trim();
        if s.starts_with('[') && s.ends_with(']') {
            close_general(&section, &mut out, &mut changes, &mut seen_path, &mut seen_edition);
            section = s[1..s.len() - 1].to_string();
            out.push(line.to_string());
            continue;
        }
        if section == "General" {
            if s.starts_with("gamePath=") {
                let new = format!("gamePath={game_win}");
                if new != line {
                    changes.push(format!("gamePath: {} -> {}", py_repr(line), py_repr(&new)));
                }
                out.push(new);
                seen_path = true;
                continue;
            }
            if s.starts_with("game_edition=") {
                seen_edition = true;
            }
        }
        if section == "customExecutables" {
            if let Some(c) = BINARY_RE.captures(line) {
                let (idx, value) = (&c[1], &c[2]);
                let new = if !value.is_empty() && !DRIVE_RE.is_match(value) {
                    Some(format!("{game_fwd}/{value}"))
                } else {
                    rebase(value)
                };
                if let Some(n) = new.filter(|n| n != value) {
                    changes.push(format!("{idx}\\binary: {} -> {}", py_repr(value), py_repr(&n)));
                    out.push(format!("{idx}\\binary={n}"));
                    continue;
                }
            } else if let Some(c) = WORKDIR_RE.captures(line) {
                let (idx, value) = (&c[1], &c[2]);
                let mut new = if value.is_empty() { Some(game_fwd.clone()) } else { rebase(value) };
                if new.is_none() && !value.is_empty() && !Path::new(value).exists() {
                    new = Some(game_fwd.clone());
                }
                if let Some(n) = new.filter(|n| n != value) {
                    changes.push(format!("{idx}\\workingDirectory: {} -> {}", py_repr(value), py_repr(&n)));
                    out.push(format!("{idx}\\workingDirectory={n}"));
                    continue;
                }
            } else if let Some(c) = ARGS_RE.captures(line) {
                let (idx, value) = (&c[1], &c[2]);
                if let Some(n) = rebase_arguments(value, &rebase).filter(|n| n != value) {
                    changes.push(format!("{idx}\\arguments: {} -> {}", py_repr(value), py_repr(&n)));
                    out.push(format!("{idx}\\arguments={n}"));
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    close_general(&section, &mut out, &mut changes, &mut seen_path, &mut seen_edition);
    fs::write(ini, out.join("\n") + "\n")?;
    Ok(changes)
}

// -- Command ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub mo2_dir: PathBuf,
    pub game_path: Option<PathBuf>,
    pub mo2_version: String,
    pub rootbuilder_version: String,
    pub force: bool,
    pub stock_game: bool,
    pub stock_game_dir: Option<PathBuf>,
    pub force_stock: bool,
}

impl BuildOptions {
    pub fn new(mo2_dir: PathBuf) -> Self {
        Self {
            mo2_dir,
            game_path: None,
            mo2_version: DEFAULT_MO2_VERSION.into(),
            rootbuilder_version: DEFAULT_ROOTBUILDER_VERSION.into(),
            force: false,
            stock_game: false,
            stock_game_dir: None,
            force_stock: false,
        }
    }
}

pub fn run_build(opts: &BuildOptions, rep: &dyn Reporter) -> Result<PathBuf> {
    if opts.stock_game && opts.game_path.is_none() {
        rep.warn("--stock-game requires --game-path");
        bail!("--stock-game requires --game-path");
    }
    rep.stage("build", None);
    let mo2_dir = std::path::absolute(&opts.mo2_dir)?;
    fs::create_dir_all(&mo2_dir)?;
    let murl = mo2_url(&opts.mo2_version);
    let rurl = rootbuilder_url(&opts.rootbuilder_version);
    // The two release downloads are independent: fetch them concurrently.
    let (mo2_archive, rb_archive) = rayon::join(|| download_cached(&murl, rep), || download_cached(&rurl, rep));
    let (mo2_archive, rb_archive) = (mo2_archive?, rb_archive?);

    let mo2_exe = mo2_dir.join("ModOrganizer.exe");
    let rb_dir = mo2_dir.join("plugins").join("rootbuilder");
    if opts.force || !mo2_exe.exists() {
        let (moved, skipped) = extract_mo2(&mo2_archive, &mo2_dir)?;
        let mut msg = format!(
            "extracted MO2 {}: {} top-level entries written to {}",
            opts.mo2_version,
            moved.len(),
            mo2_dir.display()
        );
        if !skipped.is_empty() {
            msg.push_str(&format!("; preserved existing instance files: {}", skipped.join(", ")));
        }
        rep.log(&msg);
    } else {
        rep.log(&format!(
            "MO2 {} already present at {} (use --force to re-extract)",
            opts.mo2_version,
            mo2_exe.display()
        ));
    }
    if opts.force || !rb_dir.exists() {
        let n = extract_rootbuilder(&rb_archive, &mo2_dir)?;
        rep.log(&format!(
            "extracted Root Builder {} into {} ({n} item(s))",
            opts.rootbuilder_version,
            rb_dir.display()
        ));
    } else {
        rep.log(&format!("Root Builder already present at {} (use --force to re-extract)", rb_dir.display()));
    }

    let mo2_top_level = archive_top_level_names(&mo2_archive).unwrap_or_default();
    ensure_release_download(&mo2_dir, &mo2_archive, &murl, "Mod Organizer 2", &opts.mo2_version)?;
    ensure_release_download(&mo2_dir, &rb_archive, &rurl, "Root Builder", &opts.rootbuilder_version)?;
    rep.log("downloads/: cached MO2 and Root Builder archives (with .meta) so Wabbajack can reference MO2's own program files instead of inlining them");

    let mut stock_dir = None;
    if opts.game_path.is_some() || opts.stock_game {
        let ini = mo2_dir.join("ModOrganizer.ini");
        if !ini.exists() {
            rep.warn(&format!("{} not found; run `c2mo2 profile` first", ini.display()));
            bail!("{} not found; run `c2mo2 profile` first", ini.display());
        }
        let game_path = opts.game_path.clone().expect("checked above");
        let mut effective = game_path.to_string_lossy().into_owned();
        if opts.stock_game {
            let dir = opts.stock_game_dir.clone().unwrap_or_else(|| mo2_dir.join("Stock Game"));
            let dir = ensure_stock_game(&game_path, &dir, &ini, opts.force_stock, rep)?;
            effective = std::path::absolute(&dir)?.to_string_lossy().into_owned();
            stock_dir = Some(dir);
        }
        let changes = rewrite_ini(&ini, &effective, Some(&game_path.to_string_lossy()))?;
        rep.log(&format!("rewrote {}: {} change(s)", ini.display(), changes.len()));
        for c in changes {
            rep.log(&format!("  - {c}"));
        }
    }
    let marker = mo2_dir.join("portable.txt");
    if !marker.exists() {
        fs::write(&marker, "")?;
        rep.log(&format!("created {}", marker.display()));
    }
    let resolved = mo2_dir.to_string_lossy();
    if resolved.len() > 60 {
        rep.warn(&format!(
            "instance path is {} characters long ({resolved}). Windows limits full paths to 260 characters and mod \
             files nest deeply; prefer a short location such as D:\\GTS for real installs.",
            resolved.len()
        ));
    }
    let meta_path = mo2_dir.join(BUILD_META);
    let mut meta: serde_json::Map<String, Value> = crate::util::read_json(&meta_path).unwrap_or_default();
    let abs = |p: &Path| std::path::absolute(p).map(|p| p.to_string_lossy().into_owned()).ok();
    for (k, v) in [
        ("mo2_version", json!(opts.mo2_version)),
        ("rootbuilder_version", json!(opts.rootbuilder_version)),
        ("mo2_top_level", json!(mo2_top_level)),
        ("rootbuilder_dir", json!("plugins/rootbuilder")),
        ("game_path_source", json!(opts.game_path.as_deref().and_then(abs))),
        ("stock_game_dir", json!(stock_dir.as_deref().and_then(abs))),
        ("built_at", json!(chrono::Utc::now().to_rfc3339())),
    ] {
        meta.insert(k.into(), v);
    }
    crate::util::write_json(&meta_path, &meta)?;
    rep.log(&format!("wrote {}", meta_path.display()));
    rep.done("build", &format!("portable instance ready: {}", mo2_exe.display()));
    Ok(mo2_exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let ini = dir.path().join("ModOrganizer.ini");
        fs::write(
            &ini,
            "[General]\ngameName=Skyrim Special Edition\ngamePath=\n\n[customExecutables]\n1\\binary=C:/Steam/Skyrim/skse64_loader.exe\n\
             1\\workingDirectory=\n2\\binary=skse64_loader.exe\n2\\arguments=-D:\\\"C:\\\\Steam\\\\Skyrim\\\\Data\\\" -sse\n",
        )
        .unwrap();
        let changes = rewrite_ini(&ini, "D:/GTS/Stock Game", Some("C:\\Steam\\Skyrim")).unwrap();
        let text = fs::read_to_string(&ini).unwrap();
        assert!(
            text.contains("gamePath=@ByteArray(D:\\\\GTS\\\\Stock Game)\n") && text.contains("game_edition=Steam\n"),
            "{text}"
        );
        assert!(text.contains("1\\binary=D:/GTS/Stock Game/skse64_loader.exe"));
        assert!(text.contains("1\\workingDirectory=D:/GTS/Stock Game"));
        assert!(text.contains("2\\binary=D:/GTS/Stock Game/skse64_loader.exe"));
        assert!(text.contains("2\\arguments=-D:\\\"D:\\\\GTS\\\\Stock Game\\\\Data\\\" -sse"), "{text}");
        assert!(changes.len() >= 5);
    }

    #[test]
    fn incremental_copy() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("Data/sub")).unwrap();
        fs::write(src.join("Game.exe"), b"exe").unwrap();
        fs::write(src.join("Data/sub/a.esm"), b"esm").unwrap();
        let dst = dir.path().join("dst");
        let s1 = copy_tree(&src, &dst, None).unwrap();
        assert_eq!((s1.files, s1.copied), (2, 2));
        let s2 = copy_tree(&src, &dst, None).unwrap();
        assert_eq!(s2.copied, 0);
        assert_eq!(fs::read(dst.join("Data/sub/a.esm")).unwrap(), b"esm");
    }
}
