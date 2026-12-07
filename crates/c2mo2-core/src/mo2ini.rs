//! Line-based editing of `ModOrganizer.ini`.
//!
//! MO2's INI is not something a generic INI library round-trips: `gamePath` is a
//! `@ByteArray(...)` with doubled backslashes, custom executables are `N\key=value` rows,
//! and Qt escapes quotes and backslashes in values. Everything here therefore works on
//! lines and leaves every line it does not mean to change byte for byte.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::Result;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::util::write_text;

/// One `[customExecutables]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExeBlock {
    pub title: String,
    pub binary: String,
    pub arguments: String,
    #[serde(rename = "workingDirectory")]
    pub working_directory: String,
    pub hide: String,
    pub ownicon: String,
    #[serde(rename = "steamAppID")]
    pub steam_app_id: String,
    pub toolbar: String,
}

impl ExeBlock {
    pub fn new(title: impl Into<String>, binary: impl Into<String>, arguments: impl Into<String>, working_directory: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            binary: binary.into(),
            arguments: arguments.into(),
            working_directory: working_directory.into(),
            hide: "false".into(),
            ownicon: "true".into(),
            steam_app_id: String::new(),
            toolbar: "true".into(),
        }
    }

    /// The `N\key=value` rows for this block at position `index` (1-based).
    pub fn lines(&self, index: usize) -> Vec<String> {
        vec![
            format!("{index}\\title={}", self.title),
            format!("{index}\\binary={}", self.binary),
            format!("{index}\\arguments={}", self.arguments),
            format!("{index}\\workingDirectory={}", self.working_directory),
            format!("{index}\\hide={}", self.hide),
            format!("{index}\\ownicon={}", self.ownicon),
            format!("{index}\\steamAppID={}", self.steam_app_id),
            format!("{index}\\toolbar={}", self.toolbar),
        ]
    }

    /// The `(binary, arguments)` dedup key: binary case-insensitive, both trimmed.
    fn key(&self) -> (String, String) {
        (self.binary.trim().to_lowercase(), self.arguments.trim().to_string())
    }
}

/// Forward slashes.
pub fn fwd(path: &str) -> String {
    path.replace('\\', "/")
}

/// Backslashes.
pub fn to_windows_path(path: &str) -> String {
    path.replace('/', "\\")
}

/// Qt IniFormat escaping: backslashes doubled, then quotes escaped.
pub fn qt_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Decode MO2's `@ByteArray(...)` (backslashes doubled) or a plain path value, as a
/// forward-slash path.
pub fn decode_bytearray(value: &str) -> String {
    let mut v = value.trim();
    if let Some(inner) = v.strip_prefix("@ByteArray(").and_then(|s| s.strip_suffix(')')) {
        v = inner;
    }
    fwd(&v.replace("\\\\", "\\"))
}

/// File text with any UTF-8 BOM removed; lossy for odd encodings.
pub fn read_text_lossy(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF".as_slice()).unwrap_or(&bytes);
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// Split on `\n`, `\r\n` or a lone `\r`, like Python's `str.splitlines` for INI text.
pub fn split_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push(std::mem::take(&mut cur)),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn join_lines(lines: &[String]) -> String {
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

fn section_header(stripped: &str) -> Option<&str> {
    stripped.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
}

/// Read and decode `gamePath=` from `[General]` of an existing `ModOrganizer.ini`.
pub fn read_game_path(ini_path: &Path) -> String {
    let Ok(text) = read_text_lossy(ini_path) else { return String::new() };
    let mut section = "";
    for line in text.lines() {
        let stripped = line.trim();
        if let Some(name) = section_header(stripped) {
            section = name;
            continue;
        }
        if section == "General" {
            if let Some(value) = stripped.strip_prefix("gamePath=") {
                return if value.is_empty() { String::new() } else { decode_bytearray(value) };
            }
        }
    }
    String::new()
}

static CE_BINARY: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)\\binary=(.*)$").unwrap());
static CE_ARGUMENTS: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)\\arguments=(.*)$").unwrap());
static CE_ANY_KEY: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)\\(\w+)=(.*)$").unwrap());

/// Append `new_blocks` to `[customExecutables]`, skipping any whose `(binary, arguments)`
/// is already registered. Every other line is kept verbatim. Returns the titles added.
pub fn merge_executables(ini_path: &Path, new_blocks: &[ExeBlock]) -> Result<Vec<String>> {
    if new_blocks.is_empty() {
        return Ok(vec![]);
    }
    let lines = split_lines(&read_text_lossy(ini_path)?);
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + new_blocks.len() * 8);
    let mut in_ce = false;
    let mut has_ce = false;
    let mut max_idx = 0usize;
    let mut binaries: BTreeMap<usize, String> = BTreeMap::new();
    let mut arguments: BTreeMap<usize, String> = BTreeMap::new();
    let mut size_line: Option<usize> = None;
    let mut last_ce: Option<usize> = None;

    for line in lines {
        let stripped = line.trim();
        if let Some(name) = section_header(stripped) {
            in_ce = name == "customExecutables";
            has_ce |= in_ce;
            out.push(line);
            if in_ce {
                last_ce = Some(out.len() - 1);
            }
            continue;
        }
        if in_ce {
            if stripped.starts_with("size=") {
                size_line = Some(out.len());
            } else if let Some(c) = CE_BINARY.captures(&line) {
                let idx: usize = c[1].parse().unwrap_or(0);
                max_idx = max_idx.max(idx);
                binaries.insert(idx, c[2].trim().to_string());
            } else if let Some(c) = CE_ARGUMENTS.captures(&line) {
                let idx: usize = c[1].parse().unwrap_or(0);
                max_idx = max_idx.max(idx);
                arguments.insert(idx, c[2].trim().to_string());
            }
            out.push(line);
            last_ce = Some(out.len() - 1);
            continue;
        }
        out.push(line);
    }

    let mut existing: HashSet<(String, String)> = binaries
        .iter()
        .map(|(idx, b)| (b.to_lowercase(), arguments.get(idx).cloned().unwrap_or_default()))
        .collect();
    let mut to_add: Vec<(usize, &ExeBlock)> = Vec::new();
    let mut idx = max_idx;
    for block in new_blocks {
        if existing.insert(block.key()) {
            idx += 1;
            to_add.push((idx, block));
        }
    }
    if to_add.is_empty() {
        return Ok(vec![]);
    }
    let new_lines: Vec<String> = to_add.iter().flat_map(|(i, b)| b.lines(*i)).collect();
    if !has_ce {
        out.push(String::new());
        out.push("[customExecutables]".into());
        out.push(format!("size={}", to_add.len()));
        out.extend(new_lines);
    } else {
        if let Some(i) = size_line {
            out[i] = format!("size={}", max_idx + to_add.len());
        }
        let at = last_ce.map_or(out.len(), |i| i + 1);
        out.splice(at..at, new_lines);
    }
    write_text(ini_path, &join_lines(&out))?;
    Ok(to_add.into_iter().map(|(_, b)| b.title.clone()).collect())
}

/// `[customExecutables]` parsed into numbered blocks (keys in file order).
struct CeParse {
    out: Vec<String>,
    has_ce: bool,
    blocks: BTreeMap<usize, Vec<(String, String)>>,
    order: Vec<usize>,
    size_line: Option<usize>,
    tail: Vec<String>,
}

fn parse_custom_executables(lines: Vec<String>) -> CeParse {
    let mut p = CeParse {
        out: vec![],
        has_ce: false,
        blocks: BTreeMap::new(),
        order: vec![],
        size_line: None,
        tail: vec![],
    };
    let mut in_ce = false;
    for line in lines {
        let stripped = line.trim().to_string();
        if let Some(name) = section_header(&stripped) {
            in_ce = name == "customExecutables";
            p.has_ce |= in_ce;
            p.out.push(line);
            continue;
        }
        if in_ce {
            if stripped.starts_with("size=") {
                p.size_line = Some(p.out.len());
                p.out.push(line);
                continue;
            }
            if let Some(c) = CE_ANY_KEY.captures(&line) {
                let idx: usize = c[1].parse().unwrap_or(0);
                let block = p.blocks.entry(idx).or_insert_with(|| {
                    p.order.push(idx);
                    vec![]
                });
                let key = c[2].to_string();
                match block.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => slot.1 = c[3].to_string(),
                    None => block.push((key, c[3].to_string())),
                }
                continue;
            }
            if !stripped.is_empty() {
                p.tail.push(line);
            }
            continue;
        }
        p.out.push(line);
    }
    p
}

fn block_get<'a>(block: &'a [(String, String)], key: &str) -> &'a str {
    block.iter().find(|(k, _)| k == key).map_or("", |(_, v)| v.as_str())
}

fn block_set(block: &mut Vec<(String, String)>, key: &str, value: &str) -> bool {
    match block.iter_mut().find(|(k, _)| k == key) {
        Some(slot) if slot.1 == value => false,
        Some(slot) => {
            slot.1 = value.to_string();
            true
        }
        None => {
            block.push((key.to_string(), value.to_string()));
            true
        }
    }
}

/// Re-render `[customExecutables]` with the blocks in `keep`, numbered from 1 when
/// `renumber` is set and by their own indices otherwise.
fn write_rebuilt(ini_path: &Path, mut p: CeParse, keep: &[usize], renumber: bool) -> Result<()> {
    let mut rendered = Vec::new();
    for (pos, old_idx) in keep.iter().enumerate() {
        let n = if renumber { pos + 1 } else { *old_idx };
        for (k, v) in &p.blocks[old_idx] {
            rendered.push(format!("{n}\\{k}={v}"));
        }
    }
    rendered.append(&mut p.tail);
    rendered.push(String::new());
    match p.size_line {
        Some(i) => {
            p.out[i] = format!("size={}", keep.len());
            p.out.splice(i + 1..i + 1, rendered);
        }
        None => {
            p.out.push(format!("size={}", keep.len()));
            p.out.extend(rendered);
        }
    }
    write_text(ini_path, &join_lines(&p.out))
}

/// Rewrite entries matched by title (binary, arguments, working directory) and append
/// the ones that are missing. Returns the titles changed or added; empty when the file
/// has no `[customExecutables]` section.
pub fn replace_executables(ini_path: &Path, new_blocks: &[ExeBlock]) -> Result<Vec<String>> {
    if new_blocks.is_empty() || !ini_path.exists() {
        return Ok(vec![]);
    }
    let mut p = parse_custom_executables(split_lines(&read_text_lossy(ini_path)?));
    if !p.has_ce {
        return Ok(vec![]);
    }
    let mut changed: Vec<String> = Vec::new();
    for idx in p.order.clone() {
        let block = p.blocks.get_mut(&idx).expect("parsed block");
        let title = block_get(block, "title").to_string();
        let Some(new) = new_blocks.iter().find(|b| b.title == title) else { continue };
        let mut any = false;
        any |= block_set(block, "binary", &new.binary);
        any |= block_set(block, "arguments", &new.arguments);
        any |= block_set(block, "workingDirectory", &new.working_directory);
        if any && !changed.contains(&title) {
            changed.push(title);
        }
    }
    let existing: HashSet<String> = p.order.iter().map(|i| block_get(&p.blocks[i], "title").to_string()).collect();
    let mut idx = p.order.iter().copied().max().unwrap_or(0);
    for b in new_blocks.iter().filter(|b| !existing.contains(&b.title)) {
        idx += 1;
        let rows = b.lines(idx);
        let kv = rows
            .iter()
            .filter_map(|r| r.split_once('\\').and_then(|(_, kv)| kv.split_once('=')))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        p.blocks.insert(idx, kv);
        p.order.push(idx);
        changed.push(b.title.clone());
    }
    if changed.is_empty() {
        return Ok(vec![]);
    }
    let order = p.order.clone();
    write_rebuilt(ini_path, p, &order, false)?;
    Ok(changed)
}

/// Remove entries whose `binary` (case-insensitive) is in `binaries`, renumbering the
/// rest. Returns the titles removed.
pub fn drop_executables_by_binary(ini_path: &Path, binaries: &HashSet<String>) -> Result<Vec<String>> {
    let lower: HashSet<String> = binaries.iter().map(|b| b.trim().to_lowercase()).collect();
    if lower.is_empty() || !ini_path.exists() {
        return Ok(vec![]);
    }
    let p = parse_custom_executables(split_lines(&read_text_lossy(ini_path)?));
    if !p.has_ce {
        return Ok(vec![]);
    }
    let (kept, removed): (Vec<usize>, Vec<usize>) = p
        .order
        .iter()
        .partition(|i| !lower.contains(&block_get(&p.blocks[i], "binary").trim().to_lowercase()));
    if removed.is_empty() {
        return Ok(vec![]);
    }
    let titles = removed.iter().map(|i| block_get(&p.blocks[i], "title").to_string()).collect();
    write_rebuilt(ini_path, p, &kept, true)?;
    Ok(titles)
}

/// Remove entries whose exact `(binary, arguments)` pair is in `keys` (binary compared
/// case-insensitively), renumbering the rest. Returns the titles removed.
pub fn drop_executables(ini_path: &Path, keys: &HashSet<(String, String)>) -> Result<Vec<String>> {
    if keys.is_empty() || !ini_path.exists() {
        return Ok(vec![]);
    }
    let keys: HashSet<(String, String)> = keys.iter().map(|(b, a)| (b.trim().to_lowercase(), a.trim().to_string())).collect();
    let p = parse_custom_executables(split_lines(&read_text_lossy(ini_path)?));
    if !p.has_ce {
        return Ok(vec![]);
    }
    let key_of = |i: &usize| {
        let b = &p.blocks[i];
        (block_get(b, "binary").trim().to_lowercase(), block_get(b, "arguments").trim().to_string())
    };
    let (kept, removed): (Vec<usize>, Vec<usize>) = p.order.iter().partition(|i| !keys.contains(&key_of(i)));
    if removed.is_empty() {
        return Ok(vec![]);
    }
    let titles = removed.iter().map(|i| block_get(&p.blocks[i], "title").to_string()).collect();
    let crlf = std::fs::read(ini_path).map(|b| b.windows(2).any(|w| w == b"\r\n")).unwrap_or(false);
    write_rebuilt(ini_path, p, &kept, true)?;
    if crlf {
        // MO2 writes this file with CRLF; keep it that way.
        let text = std::fs::read_to_string(ini_path)?.replace('\n', "\r\n");
        write_text(ini_path, &text)?;
    }
    Ok(titles)
}

/// Add `key=value` under `[section]` unless that section already has `key` (whatever its
/// value: the user may have changed it in MO2). Returns true when the file changed.
pub fn ensure_ini_key(ini_path: &Path, section: &str, key: &str, value: &str) -> Result<bool> {
    let mut lines = split_lines(&read_text_lossy(ini_path)?);
    let wanted = format!("[{section}]");
    let mut header: Option<usize> = None;
    let mut current = String::new();
    for (i, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        if stripped.starts_with('[') && stripped.ends_with(']') {
            current = stripped.to_string();
            if current == wanted {
                header = Some(i);
            }
            continue;
        }
        if current == wanted && stripped.split('=').next().unwrap_or("").trim() == key {
            return Ok(false);
        }
    }
    let new_line = format!("{key}={value}");
    match header {
        None => {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(wanted);
            lines.push(new_line);
        }
        Some(i) => lines.insert(i + 1, new_line),
    }
    write_text(ini_path, &join_lines(&lines))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INI: &str = "[General]\ngamePath=@ByteArray(C:\\\\Games\\\\Skyrim)\n\n[customExecutables]\nsize=1\n1\\title=SKSE\n1\\binary=C:/Games/Skyrim/skse64_loader.exe\n1\\arguments=\n1\\workingDirectory=\n1\\hide=false\n1\\ownicon=true\n1\\steamAppID=\n1\\toolbar=true\n\n[Settings]\nstyle=\n";

    #[test]
    fn game_path_decoded() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ModOrganizer.ini");
        std::fs::write(&p, INI).unwrap();
        assert_eq!(read_game_path(&p), "C:/Games/Skyrim");
    }

    #[test]
    fn merge_dedups_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ModOrganizer.ini");
        std::fs::write(&p, INI).unwrap();
        let dup = ExeBlock::new("SKSE again", "c:/games/skyrim/SKSE64_loader.exe", "", "");
        let new = ExeBlock::new("xEdit", "C:/Tools/SSEEdit.exe", "-sse", "");
        let added = merge_executables(&p, &[dup, new.clone()]).unwrap();
        assert_eq!(added, vec!["xEdit"]);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("size=2\n"));
        assert!(text.contains("2\\binary=C:/Tools/SSEEdit.exe\n2\\arguments=-sse"));
        assert!(text.contains("[Settings]\nstyle=\n"));
        assert!(merge_executables(&p, &[new]).unwrap().is_empty());
    }

    #[test]
    fn drop_renumbers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ModOrganizer.ini");
        std::fs::write(&p, INI).unwrap();
        merge_executables(&p, &[ExeBlock::new("xEdit", "C:/Tools/SSEEdit.exe", "", "")]).unwrap();
        let removed = drop_executables_by_binary(&p, &["C:/Games/Skyrim/skse64_loader.exe".to_string()].into()).unwrap();
        assert_eq!(removed, vec!["SKSE"]);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("size=1\n1\\title=xEdit"));
        assert!(!text.contains("2\\"));
    }

    #[test]
    fn ensure_key() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ModOrganizer.ini");
        std::fs::write(&p, INI).unwrap();
        assert!(ensure_ini_key(&p, "Settings", "download_directory", "D:/dl").unwrap());
        assert!(!ensure_ini_key(&p, "Settings", "download_directory", "E:/dl").unwrap());
        assert!(std::fs::read_to_string(&p).unwrap().contains("[Settings]\ndownload_directory=D:/dl\nstyle="));
    }
}
