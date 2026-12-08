//! Archive listing and extraction.
//!
//! Zip archives are handled in-process (no child process, entries written straight to
//! disk with their recorded mtimes). Everything else -- .7z, .rar, and any zip using a
//! codec the native reader lacks -- goes through a standalone 7-Zip console binary.
//!
//! On Windows `tools/7za.exe` + `tools/7z.dll` are bootstrapped from the official 7-Zip
//! GitHub release in three steps, because no single asset is a RAR-capable portable
//! console binary: `7zr.exe` (uncompressed, reduced codecs) extracts the "extra" package's
//! `7za.exe`, which in turn reads the `.msi` to pull out the full `_7z.exe`/`_7z.dll`
//! (with the RAR decoder). Nothing is installed outside `tools/`. On other platforms a
//! `7zz`/`7z`/`7za` from `PATH` is used (development only; the tool targets Windows).
//!
//! The bootstrap is serialised with a lock: parallel inspect/install workers would
//! otherwise all download into the same folder at once.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{anyhow, bail, Context, Result};
use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use regex::Regex;

use crate::util::command;

const SEVENZIP_RELEASE: &str = "https://github.com/ip7z/7zip/releases/download/26.02";
const EXTRA_MEMBERS: [(&str, &str); 3] = [("x64/7za.exe", "7za.exe"), ("x64/7za.dll", "7za.dll"), ("7zxa.dll", "7zxa.dll")];
const MSI_MEMBERS: [(&str, &str); 2] = [("_7z.exe", "7za.exe"), ("_7z.dll", "7z.dll")];

static BOOTSTRAP_LOCK: Mutex<()> = Mutex::new(());
static TOOLS_DIR: Lazy<RwLock<PathBuf>> = Lazy::new(|| RwLock::new(default_tools_dir()));
/// 7-Zip errors that concern reapplying a reparse point / symlink *after* the bytes are on
/// disk (cloud-placeholder attributes on OneDrive/Dropbox zips). Tolerated when every file
/// is present at its recorded size.
static BENIGN_EXTRACT_ERROR: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)reparse|symbolic link|link path").unwrap());

fn default_tools_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("C2MO2_TOOLS_DIR") {
        return PathBuf::from(dir);
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("tools")))
        .unwrap_or_else(|| PathBuf::from("tools"))
}

/// Where `7za.exe` and the optional tools' downloads live.
pub fn tools_dir() -> PathBuf {
    TOOLS_DIR.read().clone()
}

pub fn set_tools_dir(dir: PathBuf) {
    *TOOLS_DIR.write() = dir;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
    /// 7z solid block the entry is packed in (`Block = n` in `-slt` output).
    pub block: Option<u32>,
    /// Per-entry solid flag (`Solid = +/-`, RAR); `false` means it decodes on its own.
    pub solid: Option<bool>,
}

fn run_7z(exe: &Path, args: &[&str]) -> io::Result<Output> {
    tracing::debug!(exe = %exe.display(), ?args, "running 7-Zip");
    let out = command(exe).args(args).output();
    match &out {
        Ok(o) if !o.status.success() => tracing::warn!(
            exe = %exe.display(),
            ?args,
            status = %o.status,
            stderr = %text(&o.stderr).trim(),
            stdout_tail = %tail(&text(&o.stdout)),
            "7-Zip failed"
        ),
        Ok(_) => {}
        Err(e) => tracing::error!(exe = %exe.display(), ?args, "could not start 7-Zip: {e}"),
    }
    out
}

/// The last few lines of 7-Zip's output, where it names what went wrong.
fn tail(out: &str) -> String {
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(8)..].join(" | ")
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

/// Path to a usable 7-Zip console binary, bootstrapping it on Windows if needed.
pub fn ensure_7za() -> Result<PathBuf> {
    let dir = tools_dir();
    let exe = dir.join("7za.exe");
    let dll = dir.join("7z.dll");
    if exe.exists() && dll.exists() {
        return Ok(exe);
    }
    if !cfg!(windows) {
        for name in ["7zz", "7z", "7za"] {
            if let Some(p) = which(name) {
                return Ok(p);
            }
        }
        bail!("no 7-Zip binary found: install p7zip/7zip (7z, 7za or 7zz on PATH)");
    }
    let _guard = BOOTSTRAP_LOCK.lock();
    let dir = tools_dir();
    let exe = dir.join("7za.exe");
    let dll = dir.join("7z.dll");
    if exe.exists() && dll.exists() {
        return Ok(exe);
    }
    bootstrap_7za(&dir, &exe, &dll)?;
    Ok(exe)
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

fn fetch(url: &str, dest: &Path) -> Result<()> {
    let client = crate::nexus::NexusClient::new(None);
    client.download(url, dest).with_context(|| format!("downloading {url}"))
}

fn bootstrap_7za(dir: &Path, exe: &Path, dll: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let bootstrap = dir.join("_7zr-bootstrap.exe");
    let extra = dir.join("_7z-extra-download.7z");
    let msi = dir.join("_7z-msi-download.msi");
    let out_flag = format!("-o{}", dir.display());
    let result = (|| -> Result<()> {
        fetch(&format!("{SEVENZIP_RELEASE}/7zr.exe"), &bootstrap)?;
        fetch(&format!("{SEVENZIP_RELEASE}/7z2602-extra.7z"), &extra)?;
        let mut args = vec!["x", "-y", out_flag.as_str()];
        let extra_s = extra.to_string_lossy().to_string();
        args.push(&extra_s);
        args.extend(EXTRA_MEMBERS.iter().map(|(s, _)| *s));
        let out = run_7z(&bootstrap, &args)?;
        if !out.status.success() {
            bail!("bootstrap extraction of 7z extra package failed ({}): {}", out.status, text(&out.stderr));
        }
        for (src, dst) in EXTRA_MEMBERS {
            crate::util::replace_file(&dir.join(src), &dir.join(dst))?;
        }
        let _ = fs::remove_dir(dir.join("x64"));

        fetch(&format!("{SEVENZIP_RELEASE}/7z2602-x64.msi"), &msi)?;
        let msi_s = msi.to_string_lossy().to_string();
        let mut args = vec!["x", "-y", out_flag.as_str(), msi_s.as_str()];
        args.extend(MSI_MEMBERS.iter().map(|(s, _)| *s));
        let out = run_7z(exe, &args)?;
        if !out.status.success() {
            bail!("extraction of the 7-Zip msi failed ({}): {}", out.status, text(&out.stderr));
        }
        for (src, dst) in MSI_MEMBERS {
            crate::util::replace_file(&dir.join(src), &dir.join(dst))?;
        }
        let _ = fs::remove_file(dir.join("7za.dll"));
        let _ = fs::remove_file(dir.join("7zxa.dll"));
        Ok(())
    })();
    for f in [&bootstrap, &extra, &msi] {
        let _ = fs::remove_file(f);
    }
    result?;
    if !exe.exists() || !dll.exists() {
        bail!("7za.exe/7z.dll not found after bootstrapping from {SEVENZIP_RELEASE}");
    }
    let out = run_7z(exe, &[])?;
    if !text(&out.stdout).contains("7-Zip") {
        bail!("7za.exe did not report itself as 7-Zip");
    }
    Ok(())
}

fn is_zip(path: &Path) -> bool {
    let mut head = [0u8; 4];
    fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head == *b"PK\x03\x04"
}

// ------------------------------------------------------------------------- listing

/// List entries in a .7z/.zip/.rar archive.
pub fn list_archive(path: &Path) -> Result<Vec<ArchiveEntry>> {
    if is_zip(path) {
        if let Ok(entries) = list_zip(path) {
            return Ok(entries);
        }
    }
    list_7z(path)
}

fn list_zip(path: &Path) -> Result<Vec<ArchiveEntry>> {
    let mut archive = zip::ZipArchive::new(io::BufReader::new(fs::File::open(path)?))?;
    let mut out = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let f = archive.by_index_raw(i)?;
        let name = f.name().replace('\\', "/");
        let is_dir = f.is_dir();
        out.push(ArchiveEntry {
            path: name.trim_end_matches('/').to_string(),
            size: f.size(),
            is_dir,
            ..Default::default()
        });
    }
    Ok(out)
}

fn list_7z(path: &Path) -> Result<Vec<ArchiveEntry>> {
    let exe = ensure_7za()?;
    let p = path.to_string_lossy();
    let out = run_7z(&exe, &["l", "-slt", "-ba", "-sccUTF-8", &p])?;
    if !out.status.success() {
        bail!("7za l failed for {} ({}): {}", path.display(), out.status, text(&out.stderr).trim());
    }
    Ok(parse_slt(&text(&out.stdout)))
}

/// Parse `7za l -slt -ba` output: blank-line separated `Key = Value` blocks.
pub fn parse_slt(stdout: &str) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
    let mut cur = ArchiveEntry::default();
    let mut attrs = String::new();
    let mut folder = String::new();
    let mut have = false;
    let mut flush = |cur: &mut ArchiveEntry, attrs: &mut String, folder: &mut String, have: &mut bool| {
        if *have {
            let mut e = std::mem::take(cur);
            e.path = e.path.replace('\\', "/");
            e.is_dir = folder == "+" || attrs.contains('D');
            entries.push(e);
        }
        *cur = ArchiveEntry::default();
        attrs.clear();
        folder.clear();
        *have = false;
    };
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            flush(&mut cur, &mut attrs, &mut folder, &mut have);
            continue;
        }
        let Some((k, v)) = line.split_once(" = ").or_else(|| line.strip_suffix(" =").map(|k| (k, ""))) else {
            continue;
        };
        have = true;
        let v = v.trim();
        match k.trim() {
            "Path" => cur.path = v.to_string(),
            "Size" => cur.size = v.parse().unwrap_or(0),
            "Attributes" => attrs = v.to_string(),
            "Folder" => folder = v.to_string(),
            "Block" => cur.block = v.parse().ok(),
            "Solid" => {
                cur.solid = match v {
                    "+" => Some(true),
                    "-" => Some(false),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    flush(&mut cur, &mut attrs, &mut folder, &mut have);
    entries
}

/// Bytes 7-Zip must decompress (and throw away) before it reaches `entries[idx]` when
/// extracting that one member: zero for zip and non-solid entries, otherwise the files
/// packed ahead of it in the same solid stream. Listing order is packing order.
pub fn bytes_before(archive: &Path, entries: &[ArchiveEntry], idx: usize) -> u64 {
    if is_zip(archive) {
        return 0;
    }
    let target = &entries[idx];
    let earlier = entries[..idx].iter().filter(|e| !e.is_dir);
    match (target.block, target.solid) {
        (Some(b), _) => earlier.filter(|e| e.block == Some(b)).map(|e| e.size).sum(),
        (None, Some(false)) => 0,
        // Unknown layout (solid RAR, other formats): assume one stream.
        (None, _) => earlier.map(|e| e.size).sum(),
    }
}

// ---------------------------------------------------------------------- extraction

/// Extract an archive (or the given members) into `dest`. Returns warnings worth
/// recording (empty on a clean run).
pub fn extract(path: &Path, dest: &Path, members: Option<&[String]>) -> Result<Vec<String>> {
    fs::create_dir_all(dest)?;
    if is_zip(path) && extract_zip(path, dest, members).is_ok() {
        return Ok(vec![]);
    }
    extract_7z(path, dest, members)
}

fn member_wanted(name: &str, members: Option<&[String]>) -> bool {
    match members {
        None => true,
        Some(ms) => ms.iter().any(|m| {
            let m = m.replace('\\', "/");
            let m = m.trim_end_matches('/');
            name == m || name.starts_with(&format!("{m}/"))
        }),
    }
}

fn zip_mtime(dt: zip::DateTime) -> Option<std::time::SystemTime> {
    use chrono::{NaiveDate, TimeZone};
    let date = NaiveDate::from_ymd_opt(dt.year() as i32, dt.month() as u32, dt.day() as u32)?;
    let naive = date.and_hms_opt(dt.hour() as u32, dt.minute() as u32, dt.second() as u32)?;
    // Zip timestamps are local time, as 7-Zip interprets them.
    let local = chrono::Local.from_local_datetime(&naive).earliest()?;
    let secs = u64::try_from(local.timestamp()).ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
}

fn extract_zip(path: &Path, dest: &Path, members: Option<&[String]>) -> Result<()> {
    let mut archive = zip::ZipArchive::new(io::BufReader::new(fs::File::open(path)?))?;
    // Parent folders already created: create_dir_all per file is two syscalls even when
    // the folder exists, and archives hold thousands of files in a handful of folders.
    let mut made: HashSet<PathBuf> = HashSet::new();
    for i in 0..archive.len() {
        let mut f = archive.by_index(i)?;
        if f.encrypted() {
            bail!("encrypted zip entry");
        }
        let raw = f.name().replace('\\', "/");
        let name = raw.trim_end_matches('/');
        if name.is_empty() || !member_wanted(name, members) {
            continue;
        }
        let Some(rel) = f.enclosed_name() else { bail!("unsafe path in zip: {raw}") };
        let out = dest.join(rel);
        if f.is_dir() {
            if made.insert(out.clone()) {
                fs::create_dir_all(&out)?;
            }
            continue;
        }
        if let Some(parent) = out.parent() {
            if !made.contains(parent) {
                fs::create_dir_all(parent)?;
                made.insert(parent.to_path_buf());
            }
        }
        let file = match fs::File::create(&out) {
            Ok(file) => file,
            // A read-only file from an earlier duplicate entry: clear the bit and retry.
            Err(_) if out.exists() => {
                make_writable(&out)?;
                fs::File::create(&out)?
            }
            Err(e) => return Err(e.into()),
        };
        let cap = usize::try_from(f.size()).unwrap_or(usize::MAX).clamp(8 << 10, 1 << 20);
        let mut w = io::BufWriter::with_capacity(cap, file);
        io::copy(&mut f, &mut w)?;
        let file = w.into_inner().map_err(|e| e.into_error())?;
        // Stamp the time on the open handle: reopening every file just to set it doubles
        // the opens, and on Windows each open-for-write is another antivirus scan.
        if let Some(mt) = f.last_modified().and_then(zip_mtime) {
            let _ = file.set_modified(mt);
        }
    }
    Ok(())
}

fn make_writable(path: &Path) -> io::Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(path, perms)
}

fn error_lines(out: &Output) -> Vec<String> {
    let all = format!("{}\n{}", text(&out.stderr), text(&out.stdout));
    all.lines().map(str::trim).filter(|l| l.starts_with("ERROR:")).map(str::to_string).collect()
}

fn missing_after_extract(path: &Path, dest: &Path, members: Option<&[String]>) -> Result<Vec<String>> {
    let mut missing = Vec::new();
    for e in list_archive(path)? {
        if e.is_dir || !member_wanted(&e.path, members) {
            continue;
        }
        let ok = fs::metadata(dest.join(&e.path)).map(|m| m.is_file() && m.len() == e.size).unwrap_or(false);
        if !ok {
            missing.push(e.path);
        }
    }
    Ok(missing)
}

/// A list file beside `dest` naming `members`, one per line (UTF-8). Thousands of member
/// names do not fit Windows' 32K command line.
struct ListFile(PathBuf);

impl ListFile {
    fn write(dest: &Path, members: &[String]) -> Result<Self> {
        let mut name = dest.file_name().unwrap_or_default().to_os_string();
        name.push(".members.txt");
        let path = dest.with_file_name(name);
        let mut body = String::with_capacity(members.iter().map(|m| m.len() + 1).sum());
        for m in members {
            // 7-Zip on Windows accepts `/`, but its own separator leaves nothing to chance.
            #[cfg(windows)]
            let m = &m.replace('/', "\\");
            body.push_str(m);
            body.push('\n');
        }
        fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for ListFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn extract_7z(path: &Path, dest: &Path, members: Option<&[String]>) -> Result<Vec<String>> {
    let exe = ensure_7za()?;
    let out_flag = format!("-o{}", dest.display());
    let p = path.to_string_lossy().to_string();
    let mut args: Vec<&str> = vec!["x", "-y", "-sccUTF-8", &out_flag, &p];
    let list = members.map(|ms| ListFile::write(dest, ms)).transpose()?;
    let list_arg = list.as_ref().map(|l| format!("@{}", l.0.display()));
    if let Some(arg) = &list_arg {
        args.extend(["-scsUTF-8", arg.as_str()]);
    }
    let out = run_7z(&exe, &args)?;
    if out.status.success() {
        return Ok(vec![]);
    }
    let errors = error_lines(&out);
    if !errors.is_empty() && errors.iter().all(|e| BENIGN_EXTRACT_ERROR.is_match(e)) {
        let missing = missing_after_extract(path, dest, members)?;
        if missing.is_empty() {
            let code = out.status.code().unwrap_or(-1);
            return Ok(errors.iter().map(|e| format!("7za x reported (exit {code}): {e}")).collect());
        }
    }
    let detail = text(&out.stderr);
    let detail = if detail.trim().is_empty() { text(&out.stdout) } else { detail };
    Err(anyhow!("7za x failed for {} ({}): {}", path.display(), out.status, detail.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn slt_parse() {
        let out = "Path = a\\b.esp\nSize = 10\nAttributes = A\n\nPath = dir\nSize = 0\nFolder = +\n\n";
        let e = parse_slt(out);
        assert_eq!(e.len(), 2);
        assert_eq!(
            e[0],
            ArchiveEntry {
                path: "a/b.esp".into(),
                size: 10,
                ..Default::default()
            }
        );
        assert!(e[1].is_dir);
    }

    #[test]
    fn slt_blocks_and_decode_cost() {
        let out = "Path = W\nSize = 0\nAttributes = D\nBlock = \n\n\
                   Path = W/big.dds\nSize = 500\nAttributes = A\nBlock = 0\n\n\
                   Path = W/other.dds\nSize = 70\nAttributes = A\nBlock = 1\n\n\
                   Path = W/fomod/ModuleConfig.xml\nSize = 9\nAttributes = A\nBlock = 0\n\n";
        let e = parse_slt(out);
        assert_eq!(e.len(), 4);
        assert!(e[0].is_dir && e[0].block.is_none());
        assert_eq!(e[3].block, Some(0));
        let p = Path::new("x.7z");
        assert_eq!(bytes_before(p, &e, 3), 500);
        assert_eq!(bytes_before(p, &e, 2), 0);
        let rar = parse_slt("Path = a\nSize = 40\nSolid = -\n\nPath = b\nSize = 5\nSolid = -\n\n");
        assert_eq!(bytes_before(Path::new("x.rar"), &rar, 1), 0);
        let unknown = parse_slt("Path = a\nSize = 40\n\nPath = b\nSize = 5\n\n");
        assert_eq!(bytes_before(Path::new("x.rar"), &unknown, 1), 40);
    }

    #[test]
    fn native_zip_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let zp = dir.path().join("t.zip");
        {
            let mut z = zip::ZipWriter::new(fs::File::create(&zp).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            z.add_directory("Data/", opts).unwrap();
            z.start_file("Data/x.esp", opts).unwrap();
            z.write_all(b"hello").unwrap();
            z.start_file("readme.txt", opts).unwrap();
            z.write_all(b"r").unwrap();
            z.finish().unwrap();
        }
        let entries = list_archive(&zp).unwrap();
        assert!(entries.iter().any(|e| e.path == "Data/x.esp" && e.size == 5));
        assert!(entries.iter().any(|e| e.path == "Data" && e.is_dir));
        let out = dir.path().join("out");
        extract(&zp, &out, Some(&["Data".to_string()])).unwrap();
        assert_eq!(fs::read(out.join("Data/x.esp")).unwrap(), b"hello");
        assert!(!out.join("readme.txt").exists());
    }
}
