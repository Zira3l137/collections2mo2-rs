//! Normalise a plain (non-FOMOD) mod archive into an MO2 mod folder layout.
//!
//! Mirrors MO2's "simple installer": find the directory inside the archive that is the
//! game's `Data` folder and make *that* the mod root. Root-folder mods
//! (`details.type == "dinput"`: SKSE, Engine Fixes part 2, DLL shims) go under `Root/`
//! for Root Builder. An author's `vortex_override_instructions.json` wins when present.
//!
//! [`plan_layout`] is a pure function over a file listing.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::util::ext_lower;

/// Directories that only ever appear *inside* a game Data folder.
pub const DATA_DIRS: [&str; 26] = [
    "meshes",
    "textures",
    "scripts",
    "interface",
    "skse",
    "sound",
    "music",
    "strings",
    "seq",
    "shadersfx",
    "video",
    "grass",
    "lodsettings",
    "dialogueviews",
    "mcm",
    "nemesis_engine",
    "calientetools",
    "tools",
    "source",
    "docs",
    "platform",
    "skypatcher",
    "pandora_engine",
    "netscriptframework",
    "mapmarkers",
    "shaders",
];
const DATA_ISH_LOOSE_EXTS_NON_ROOT: [&str; 8] = [".esp", ".esm", ".esl", ".bsa", ".ini", ".json", ".pex", ".dll"];
const DATA_ISH_LOOSE_EXTS_ROOT_MOD: [&str; 4] = [".esp", ".esm", ".esl", ".bsa"];
const README_EXTS: [&str; 7] = [".txt", ".md", ".pdf", ".url", ".jpg", ".jpeg", ".png"];
const JUNK_DIR_NAMES: [&str; 1] = ["__macosx"];
const JUNK_FILE_NAMES: [&str; 3] = [".ds_store", "thumbs.db", "desktop.ini"];
pub const OVERRIDE_JSON: &str = "vortex_override_instructions.json";
const MAX_DESCEND: usize = 3;

/// How an archive was classified and what to copy where (`(archive path, mod path)`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LayoutPlan {
    pub strategy: String,
    pub files: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

impl LayoutPlan {
    fn new(strategy: &str) -> Self {
        Self {
            strategy: strategy.into(),
            ..Default::default()
        }
    }
}

fn norm(path: &str) -> String {
    path.replace('\\', "/").trim().trim_matches('/').to_string()
}

fn is_junk(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let (name, dirs) = parts.split_last().expect("non-empty");
    if dirs.iter().any(|p| JUNK_DIR_NAMES.contains(&p.to_lowercase().as_str())) {
        return true;
    }
    JUNK_FILE_NAMES.contains(&name.to_lowercase().as_str()) || name.starts_with("._")
}

fn under(path: &str, node: &str) -> bool {
    node.is_empty() || {
        let pl = path.as_bytes();
        let nl = node.len();
        pl.len() > nl && pl[nl] == b'/' && path.is_char_boundary(nl) && path[..nl].to_lowercase() == node.to_lowercase()
    }
}

fn relative<'a>(path: &'a str, node: &str) -> &'a str {
    if node.is_empty() {
        path
    } else {
        &path[node.len() + 1..]
    }
}

/// Direct children of `node`: `{lowercased dir name: dir name}` and file names.
fn children<'a>(files: &'a [String], node: &str) -> (BTreeMap<String, &'a str>, Vec<&'a str>) {
    let mut dirs: BTreeMap<String, &str> = BTreeMap::new();
    let mut plain = Vec::new();
    for path in files {
        if !under(path, node) {
            continue;
        }
        let rest = relative(path, node);
        match rest.split_once('/') {
            Some((head, _)) => {
                dirs.entry(head.to_lowercase()).or_insert(head);
            }
            None => plain.push(rest),
        }
    }
    (dirs, plain)
}

fn looks_like_data(files: &[String], node: &str, mod_type: &str) -> bool {
    let (dirs, plain) = children(files, node);
    if dirs.keys().any(|d| DATA_DIRS.contains(&d.as_str())) {
        return true;
    }
    let exts: &[&str] = if mod_type == "dinput" {
        &DATA_ISH_LOOSE_EXTS_ROOT_MOD
    } else {
        &DATA_ISH_LOOSE_EXTS_NON_ROOT
    };
    plain.iter().any(|n| exts.contains(&ext_lower(n).as_str()))
}

fn find_override(files: &[String]) -> Option<&String> {
    files
        .iter()
        .filter(|p| crate::util::basename(p).eq_ignore_ascii_case(OVERRIDE_JSON))
        .min_by_key(|p| (p.matches('/').count(), p.len()))
}

fn override_plan(files: &[String], override_path: &str, read_text: &dyn Fn(&str) -> Option<String>) -> Option<LayoutPlan> {
    let base = override_path.rsplit_once('/').map(|(b, _)| b).unwrap_or("");
    let data: Value = match read_text(override_path).map(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}'))) {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return Some(LayoutPlan {
                strategy: "as_is".into(),
                files: vec![],
                warnings: vec![format!("unreadable {OVERRIDE_JSON}: {e}")],
            })
        }
        None => {
            return Some(LayoutPlan {
                strategy: "as_is".into(),
                files: vec![],
                warnings: vec![format!("unreadable {OVERRIDE_JSON}: could not read")],
            })
        }
    };
    let items = data.as_array()?;
    let index: HashMap<String, &String> = files.iter().map(|p| (p.to_lowercase(), p)).collect();
    let mut plan = LayoutPlan::new("override_json");
    for item in items {
        if item.get("type").and_then(|t| t.as_str()) != Some("copy") {
            continue;
        }
        let s = |k: &str| {
            item.get(k)
                .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                .unwrap_or_default()
        };
        let source = norm(&s("source"));
        if source.is_empty() {
            continue;
        }
        let mut destination = norm(&s("destination"));
        if destination.is_empty() {
            destination = source.clone();
        }
        let full = if base.is_empty() { source.clone() } else { format!("{base}/{source}") };
        let Some(actual) = index.get(&full.to_lowercase()) else {
            plan.warnings.push(format!("{OVERRIDE_JSON} source missing from archive: {source}"));
            continue;
        };
        let lowered = destination.to_lowercase();
        let dest = if lowered == "data" || lowered.starts_with("data/") {
            destination.get(5..).unwrap_or("").to_string()
        } else {
            format!("Root/{destination}")
        };
        if !dest.is_empty() {
            plan.files.push(((*actual).clone(), dest));
        }
    }
    Some(plan)
}

/// Reads an archive member's text by its archive-relative path.
pub type ReadText<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Decide where each file of a plain archive goes inside the MO2 mod folder.
///
/// `entries` are archive-relative file paths (directories excluded). `mod_type` is the
/// manifest's `details.type` (`"dinput"` = root-folder mod). `read_text` reads an
/// archive file's text; it is only used for `vortex_override_instructions.json`.
pub fn plan_layout<S: AsRef<str>>(entries: &[S], mod_type: &str, read_text: Option<ReadText<'_>>) -> LayoutPlan {
    let files: Vec<String> = entries.iter().map(|e| norm(e.as_ref())).filter(|p| !p.is_empty() && !is_junk(p)).collect();
    if files.is_empty() {
        return LayoutPlan {
            strategy: "as_is".into(),
            files: vec![],
            warnings: vec!["archive contains no files".into()],
        };
    }
    if let (Some(ov), Some(read)) = (find_override(&files), read_text) {
        if let Some(plan) = override_plan(&files, ov, read) {
            if !plan.files.is_empty() {
                return plan;
            }
        }
    }

    // Walk down to the directory that is (or contains) Data. Only descend into a single
    // subfolder while that still might land on Data; on a dead end roll back to the root.
    let mut node = String::new();
    let mut descended = 0usize;
    let (mut data_root, mut terminal): (Option<String>, &str);
    loop {
        if looks_like_data(&files, &node, mod_type) {
            data_root = Some(node.clone());
            terminal = "data";
            break;
        }
        let (dirs, _) = children(&files, &node);
        if let Some(wrapped) = dirs.get("data") {
            data_root = Some(if node.is_empty() { wrapped.to_string() } else { format!("{node}/{wrapped}") });
            terminal = "data_wrapped";
            break;
        }
        let candidates: Vec<&&str> = dirs.iter().filter(|(k, _)| k.as_str() != "fomod").map(|(_, v)| v).collect();
        if candidates.len() == 1 && descended < MAX_DESCEND {
            node = if node.is_empty() {
                candidates[0].to_string()
            } else {
                format!("{node}/{}", candidates[0])
            };
            descended += 1;
            continue;
        }
        node.clear();
        descended = 0;
        data_root = Some(String::new());
        terminal = "as_is";
        break;
    }

    let is_root_mod = mod_type == "dinput";
    if is_root_mod && terminal == "as_is" {
        data_root = None;
        terminal = "root";
    }
    let strategy = match terminal {
        "root" => "root",
        "data" if descended > 0 => "single_folder",
        t => t,
    };
    // Everything outside Data is measured from its parent, so SKSE's
    // skse64_2_02_06/skse64_loader.exe becomes Root/skse64_loader.exe.
    let container = match &data_root {
        None => node.clone(),
        Some(d) => d.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default(),
    };

    let mut plan = LayoutPlan::new(strategy);
    let mut dropped: Vec<&str> = Vec::new();
    for path in &files {
        if let Some(d) = &data_root {
            if under(path, d) {
                let rel = relative(path, d);
                if !rel.is_empty() {
                    plan.files.push((path.clone(), rel.to_string()));
                }
                continue;
            }
        }
        let outside = if under(path, &container) { relative(path, &container) } else { path.as_str() };
        let (head, has_sep) = match outside.split_once('/') {
            Some((h, _)) => (h, true),
            None => (outside, false),
        };
        if !has_sep && README_EXTS.contains(&ext_lower(head).as_str()) {
            continue;
        }
        let hl = head.to_lowercase();
        if hl == "fomod" || hl == OVERRIDE_JSON {
            continue;
        }
        if is_root_mod {
            if hl == "src" {
                continue;
            }
            plan.files.push((path.clone(), format!("Root/{outside}")));
        } else {
            dropped.push(path);
        }
    }

    if !dropped.is_empty() {
        let shown = dropped.iter().take(12).copied().collect::<Vec<_>>().join(", ");
        let more = if dropped.len() > 12 {
            format!(" (+{} more)", dropped.len() - 12)
        } else {
            String::new()
        };
        plan.warnings
            .push(format!("dropped {} file(s) outside the mod content: {shown}{more}", dropped.len()));
    }
    if strategy == "as_is" {
        let (dirs, plain) = children(&files, &node);
        let mut top: Vec<&str> = dirs.values().copied().chain(plain).collect();
        top.sort_unstable();
        top.truncate(12);
        plan.warnings
            .push(format!("could not identify a Data folder; installed as-is (top level: {})", top.join(", ")));
    }
    if plan.files.is_empty() {
        plan.warnings.push("nothing to install".into());
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dests(p: &LayoutPlan) -> Vec<String> {
        p.files.iter().map(|(_, d)| d.clone()).collect()
    }

    #[test]
    fn plain_data() {
        let p = plan_layout(&["textures/a.dds", "Mod.esp", "readme.txt"], "", None);
        assert_eq!(p.strategy, "data");
        assert_eq!(dests(&p), vec!["textures/a.dds", "Mod.esp", "readme.txt"]);
        assert!(p.warnings.is_empty());
    }

    #[test]
    fn single_wrapper_unwrapped() {
        let p = plan_layout(&["Wrapper/meshes/a.nif", "Wrapper/b.esp"], "", None);
        assert_eq!(p.strategy, "single_folder");
        assert_eq!(dests(&p), vec!["meshes/a.nif", "b.esp"]);
    }

    #[test]
    fn data_wrapped() {
        let p = plan_layout(&["Data/x.esp", "Docs.txt"], "", None);
        assert_eq!(p.strategy, "data_wrapped");
        assert_eq!(dests(&p), vec!["x.esp"]);
    }

    #[test]
    fn skse_root_mod() {
        let p = plan_layout(
            &[
                "skse64_2_02_06/skse64_loader.exe",
                "skse64_2_02_06/skse64_1_6.dll",
                "skse64_2_02_06/Data/Scripts/a.pex",
                "skse64_2_02_06/src/x.cpp",
            ],
            "dinput",
            None,
        );
        assert_eq!(p.strategy, "data_wrapped");
        let mut d = dests(&p);
        d.sort();
        assert_eq!(d, vec!["Root/skse64_1_6.dll", "Root/skse64_loader.exe", "Scripts/a.pex"]);
    }

    #[test]
    fn root_only_dll() {
        let p = plan_layout(&["d3dcompiler_47.dll"], "dinput", None);
        assert_eq!(p.strategy, "root");
        assert_eq!(dests(&p), vec!["Root/d3dcompiler_47.dll"]);
    }

    #[test]
    fn dead_end_as_is() {
        let p = plan_layout(&["MyStuff/Weird/thing.bin", "__MACOSX/._x"], "", None);
        assert_eq!(p.strategy, "as_is");
        assert!(p.warnings.iter().any(|w| w.contains("could not identify")));
    }

    #[test]
    fn override_json() {
        let read = |_: &str| {
            Some(r#"[{"type":"copy","source":"a.dll","destination":"a.dll"},{"type":"copy","source":"b.esp","destination":"Data/b.esp"}]"#.to_string())
        };
        let p = plan_layout(&["pkg/vortex_override_instructions.json", "pkg/a.dll", "pkg/b.esp"], "", Some(&read));
        assert_eq!(p.strategy, "override_json");
        assert_eq!(dests(&p), vec!["Root/a.dll", "b.esp"]);
    }
}
