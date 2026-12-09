//! Small shared helpers: hashing, atomic JSON writes, INI writing, lenient serde.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use md5::{Digest, Md5};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};

/// Read buffer for hashing and copying. Large enough that a modern NVMe drive is the
/// bottleneck rather than syscall overhead.
pub const IO_CHUNK: usize = 1 << 20;

/// Set a file's modification time (std's `File::set_modified`; the file must be writable).
pub fn set_mtime(path: &Path, modified: std::time::SystemTime) -> io::Result<()> {
    File::options().write(true).open(path)?.set_modified(modified)
}

/// Give `to` the modification time of `from_meta`. Best effort: a failure leaves the
/// file with its current time.
pub fn copy_mtime(to: &Path, from_meta: &fs::Metadata) {
    if let Ok(t) = from_meta.modified() {
        let _ = set_mtime(to, t);
    }
}

/// MD5 of a file as lowercase hex, streamed in 1 MiB chunks.
pub fn md5_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; IO_CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Human-readable byte size (`1.5 GB`), matching the Python tool's output.
pub fn fmt_bytes(n: u64) -> String {
    let mut size = n as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if size < 1024.0 || unit == "TB" {
            return if unit == "B" { format!("{} B", n) } else { format!("{size:.1} {unit}") };
        }
        size /= 1024.0;
    }
    format!("{size:.1} TB")
}

/// Write `value` as pretty JSON via a temp file + rename, so a crash never leaves a
/// truncated stage file that a later run would mistake for finished work.
pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = tmp_sibling(path);
    {
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut w = BufWriter::new(file);
        serde_json::to_writer_pretty(&mut w, value)?;
        w.flush()?;
    }
    replace_file(&tmp, path)?;
    Ok(())
}

/// Read and parse a JSON file.
pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
}

/// Write text atomically (temp file + rename).
pub fn write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = tmp_sibling(path);
    fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    replace_file(&tmp, path)?;
    Ok(())
}

fn tmp_sibling(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".tmp{}", std::process::id()));
    path.with_file_name(name)
}

/// `rename` that replaces an existing destination on every platform.
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) if to.exists() => {
            fs::remove_file(to)?;
            fs::rename(from, to)
        }
        Err(e) => Err(e),
    }
}

/// Whether two paths name the same location: canonical when both exist, otherwise
/// compared as absolute paths.
pub fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => std::path::absolute(a).ok() == std::path::absolute(b).ok(),
    }
}

/// Whether `ModOrganizer.exe` from `instance_dir` is running. MO2 writes its in-memory
/// order back to the profile when it exits, undoing any change made underneath it.
#[cfg(windows)]
pub fn mod_organizer_running(instance_dir: &Path) -> bool {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};

    let ours = instance_dir.join("ModOrganizer.exe");
    // SAFETY: plain Win32 calls on handles this function opens and closes; the entry
    // and path buffers outlive every call that writes to them.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut more = Process32FirstW(snap, &mut entry) != 0;
        while more && !found {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case("ModOrganizer.exe") {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
                if process.is_null() {
                    // Can't see whose it is (another user's, elevated): assume ours.
                    found = true;
                } else {
                    let mut buf = [0u16; 1024];
                    let mut n = buf.len() as u32;
                    found = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut n) == 0
                        || same_path(&PathBuf::from(OsString::from_wide(&buf[..n as usize])), &ours);
                    CloseHandle(process);
                }
            }
            more = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
        found
    }
}

#[cfg(not(windows))]
pub fn mod_organizer_running(_instance_dir: &Path) -> bool {
    false
}

/// Lowercased extension including the dot (`.esp`), or `""`.
pub fn ext_lower(name: &str) -> String {
    match name.rfind('.') {
        Some(i) => name[i..].to_ascii_lowercase(),
        None => String::new(),
    }
}

/// Last path component of a `/`-separated archive path.
pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Minimal ordered INI document: sections of `key=value` lines, written without spaces
/// around `=` the way MO2 writes its own files.
#[derive(Debug, Default, Clone)]
pub struct Ini {
    pub sections: Vec<(String, Vec<(String, String)>)>,
}

impl Ini {
    pub fn section_mut(&mut self, name: &str) -> &mut Vec<(String, String)> {
        if let Some(i) = self.sections.iter().position(|(n, _)| n == name) {
            return &mut self.sections[i].1;
        }
        self.sections.push((name.to_string(), Vec::new()));
        &mut self.sections.last_mut().expect("just pushed").1
    }

    pub fn set(&mut self, section: &str, key: &str, value: impl Into<String>) {
        let value = value.into();
        let sec = self.section_mut(section);
        if let Some(entry) = sec.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            entry.1 = value;
        } else {
            sec.push((key.to_string(), value));
        }
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(section))
            .and_then(|(_, kv)| kv.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)))
            .map(|(_, v)| v.as_str())
    }

    pub fn has_section(&self, section: &str) -> bool {
        self.sections.iter().any(|(n, _)| n.eq_ignore_ascii_case(section))
    }

    /// Lenient parse: `[Section]` headers, `key=value` (or `key = value`) lines; comments
    /// (`;`/`#`) and junk are skipped. Keys keep their case.
    pub fn parse(text: &str) -> Self {
        let mut ini = Ini::default();
        let mut current: Option<usize> = None;
        for raw in text.lines() {
            let line = raw.trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace());
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let name = line[1..line.len() - 1].trim().to_string();
                current = Some(match ini.sections.iter().position(|(n, _)| *n == name) {
                    Some(i) => i,
                    None => {
                        ini.sections.push((name, Vec::new()));
                        ini.sections.len() - 1
                    }
                });
                continue;
            }
            if let (Some(i), Some((k, v))) = (current, line.split_once('=')) {
                ini.sections[i].1.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        ini
    }

    pub fn read(path: &Path) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        Ok(Self::parse(&String::from_utf8_lossy(&bytes)))
    }

    pub fn to_string_ini(&self) -> String {
        let mut out = String::new();
        for (name, kv) in &self.sections {
            out.push('[');
            out.push_str(name);
            out.push_str("]\n");
            for (k, v) in kv {
                out.push_str(k);
                out.push('=');
                out.push_str(v);
                out.push('\n');
            }
            out.push('\n');
        }
        out
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        write_text(path, &self.to_string_ini())
    }
}

/// Deserialize an optional integer that may be written as a number or a numeric string
/// (Vortex manifests use both for `modId`/`fileId`).
pub fn de_opt_i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        Some(serde_json::Value::Bool(_)) => None,
        Some(other) => return Err(de::Error::custom(format!("expected integer, got {other}"))),
    })
}

/// Deserialize an integer (number or numeric string), defaulting to 0.
pub fn de_i64_default<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Ok(de_opt_i64(d)?.unwrap_or(0))
}

/// Deserialize a string that may be `null` or a non-string scalar.
pub fn de_string_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s,
        Some(other) => other.to_string(),
    })
}

/// Deserialize `Option<String>`, mapping non-string scalars to their text.
pub fn de_opt_string_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(other) => Some(other.to_string()),
    })
}

/// Deserialize a bool that may be written as a bool, number or string.
pub fn de_bool_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::Bool(b)) => b,
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(serde_json::Value::String(s)) => matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        _ => false,
    })
}

/// Hard-link `src` to `dst`, falling back to a copy across volumes.
pub fn link_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if dst.exists() {
        fs::remove_file(dst)?;
    }
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => fs::copy(src, dst).map(|_| ()),
    }
}

/// Recursively list every file under `root` as `/`-separated relative paths.
pub fn list_files_rel(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        if entry.file_type().is_file() {
            if let Ok(rel) = entry.path().strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out
}

/// Run a child process without flashing a console window on Windows.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Number of worker threads to use for CPU/disk-bound stages when the caller passes 0.
pub fn default_jobs() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 32)
}

/// Workers for the local stages (inspect, install). `--jobs` sizes the download pool,
/// where Nexus' limits matter; extraction is bound by the disk and the CPU, so use at
/// least one per core. Capped at 8: each 7-Zip process holds its archive's dictionary
/// (up to 1.5 GB for ultra-compressed packs) and runs several threads of its own.
pub fn local_jobs(jobs: usize) -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    jobs.max(cores.min(8)).max(1)
}

/// Build a scoped rayon pool with `jobs` threads (0 = all cores).
pub fn pool(jobs: usize) -> rayon::ThreadPool {
    let n = if jobs == 0 { default_jobs() } else { jobs };
    rayon::ThreadPoolBuilder::new()
        .num_threads(n)
        .thread_name(|i| format!("c2mo2-worker-{i}"))
        .build()
        .expect("thread pool")
}

/// Quote a string the way Python's `repr()` does (`'name'`), so log and warning lines
/// keep the wording users and tests know.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python's `repr()` of a list of strings: `['a', 'b']`.
pub fn py_repr_list<S: AsRef<str>>(items: &[S]) -> String {
    let inner: Vec<String> = items.iter().map(|s| py_repr(s.as_ref())).collect();
    format!("[{}]", inner.join(", "))
}

#[cfg(test)]
mod tests {
    #[test]
    fn copy_mtime_carries_the_source_time() {
        use std::time::{Duration, UNIX_EPOCH};
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"y").unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        super::set_mtime(&a, old).unwrap();
        super::copy_mtime(&b, &std::fs::metadata(&a).unwrap());
        assert_eq!(std::fs::metadata(&b).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn py_repr_matches_python() {
        use super::{py_repr, py_repr_list};
        assert_eq!(py_repr("TypeA"), "'TypeA'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("x\\y\n"), "'x\\\\y\\n'");
        assert_eq!(py_repr_list(&["a", "b"]), "['a', 'b']");
    }

    use super::*;

    #[test]
    fn fmt_bytes_units() {
        assert_eq!(fmt_bytes(12), "12 B");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn ini_roundtrip() {
        let ini = Ini::parse("[General]\nfoo = bar\n; c\nbaz=1\n[X]\na=b\n");
        assert_eq!(ini.get("general", "FOO"), Some("bar"));
        assert_eq!(ini.to_string_ini(), "[General]\nfoo=bar\nbaz=1\n\n[X]\na=b\n\n");
    }
}
