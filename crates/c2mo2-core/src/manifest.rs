//! The collection manifest (`collection.json`): types, fetching, and summaries.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::nexus::{CollectionRef, NexusClient, RevisionInfo};
use crate::util::{de_bool_lenient, de_i64_default, de_opt_i64, de_opt_string_lenient, de_string_lenient};

pub const MANIFEST_NAME: &str = "collection.json";
const SEVENZIP_MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub info: Info,
    pub mods: Vec<Mod>,
    #[serde(rename = "modRules")]
    pub mod_rules: Vec<ModRule>,
    pub plugins: Vec<PluginEntry>,
    /// Everything else the manifest carries (kept for summaries and round trips).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Info {
    #[serde(deserialize_with = "de_string_lenient")]
    pub name: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub author: String,
    #[serde(rename = "domainName", deserialize_with = "de_string_lenient")]
    pub domain_name: String,
    #[serde(rename = "gameVersions")]
    pub game_versions: Vec<Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Info {
    pub fn game_versions(&self) -> Vec<String> {
        self.game_versions
            .iter()
            .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
            .collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Mod {
    #[serde(deserialize_with = "de_string_lenient")]
    pub name: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub version: String,
    #[serde(deserialize_with = "de_bool_lenient")]
    pub optional: bool,
    #[serde(deserialize_with = "de_i64_default")]
    pub phase: i64,
    #[serde(rename = "domainName", deserialize_with = "de_string_lenient")]
    pub domain_name: String,
    pub source: Source,
    pub details: Details,
    /// Vortex "replicate" mode: the exact installed file list.
    pub hashes: Vec<HashEntry>,
    /// FOMOD recorded answers (`{"type": ..., "options": [...]}`).
    pub choices: Option<Value>,
    pub patches: Option<Value>,
    #[serde(rename = "fileOverrides")]
    pub file_overrides: Option<Value>,
    #[serde(deserialize_with = "de_string_lenient")]
    pub instructions: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Mod {
    /// `source.tag`, falling back to the mod name (the key every stage indexes by).
    pub fn tag_or_name(&self) -> &str {
        match self.source.tag.as_deref() {
            Some(t) if !t.is_empty() => t,
            _ => &self.name,
        }
    }

    pub fn has_choices(&self) -> bool {
        match &self.choices {
            None | Some(Value::Null) => false,
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(_) => true,
        }
    }

    pub fn has_patches(&self) -> bool {
        match &self.patches {
            None | Some(Value::Null) => false,
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(_) => true,
        }
    }

    pub fn install_mode(&self) -> InstallMode {
        install_mode(self)
    }

    pub fn mod_type(&self) -> &str {
        &self.details.kind
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    #[serde(rename = "type", deserialize_with = "de_string_lenient")]
    pub kind: String,
    #[serde(rename = "modId", deserialize_with = "de_opt_i64", skip_serializing_if = "Option::is_none")]
    pub mod_id: Option<i64>,
    #[serde(rename = "fileId", deserialize_with = "de_opt_i64", skip_serializing_if = "Option::is_none")]
    pub file_id: Option<i64>,
    #[serde(deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(rename = "updatePolicy", deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub update_policy: Option<String>,
    #[serde(rename = "fileSize", deserialize_with = "de_opt_i64", skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
    #[serde(rename = "logicalFilename", deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub logical_filename: Option<String>,
    #[serde(rename = "fileExpression", deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub file_expression: Option<String>,
    #[serde(deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Details {
    #[serde(rename = "type", deserialize_with = "de_string_lenient")]
    pub kind: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub category: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HashEntry {
    #[serde(deserialize_with = "de_string_lenient")]
    pub path: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub md5: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModRule {
    #[serde(rename = "type", deserialize_with = "de_string_lenient")]
    pub kind: String,
    pub source: RuleRef,
    pub reference: RuleRef,
}

/// One end of a `modRules` entry. Only rules whose both ends resolve (by `fileMD5`, then
/// ids, then tag) matter.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleRef {
    #[serde(rename = "fileMD5", deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub file_md5: Option<String>,
    #[serde(rename = "logicalFileName", deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub logical_file_name: Option<String>,
    #[serde(rename = "fileExpression", deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub file_expression: Option<String>,
    #[serde(deserialize_with = "de_opt_string_lenient", skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginEntry {
    #[serde(deserialize_with = "de_string_lenient")]
    pub name: String,
    /// Vortex omits `enabled` for a plugin that is on, so a missing value means true.
    #[serde(deserialize_with = "de_bool_lenient", default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// How Vortex expects a mod to be installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum InstallMode {
    /// The curator exported the installed file list (+ patches).
    Replicate,
    /// FOMOD installer with the curator's recorded answers.
    Choices,
    /// Plain install; a FOMOD would run with defaults.
    Fresh,
}

impl InstallMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Replicate => "replicate",
            Self::Choices => "choices",
            Self::Fresh => "fresh",
        }
    }
}

impl std::fmt::Display for InstallMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn install_mode(m: &Mod) -> InstallMode {
    if !m.hashes.is_empty() {
        InstallMode::Replicate
    } else if m.has_choices() {
        InstallMode::Choices
    } else {
        InstallMode::Fresh
    }
}

pub fn load_manifest(path: &Path) -> Result<Manifest> {
    crate::util::read_json(path)
}

impl Manifest {
    /// The game's Nexus domain: `info.domainName`, else the first mod that names one.
    pub fn domain(&self) -> Option<String> {
        if !self.info.domain_name.is_empty() {
            return Some(self.info.domain_name.clone());
        }
        self.mods.iter().find(|m| !m.domain_name.is_empty()).map(|m| m.domain_name.clone())
    }
}

// ------------------------------------------------------------------------- fetching

fn find_manifest(dir: &Path) -> Option<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && e.file_name() == MANIFEST_NAME)
        .min_by_key(|e| e.depth())
        .map(|e| e.into_path())
}

/// Extract the whole collection archive (7z or zip) into `dest`; return the manifest path.
/// The archive also carries bundled files and patches, so all of it is kept.
pub fn extract_collection_archive(archive: &Path, dest: &Path) -> Result<PathBuf> {
    let mut head = [0u8; 8];
    {
        use std::io::Read;
        let mut f = fs::File::open(archive)?;
        let n = f.read(&mut head)?;
        if n < head.len() {
            head[n..].fill(0);
        }
    }
    fs::create_dir_all(dest)?;
    if head.starts_with(SEVENZIP_MAGIC) || head.starts_with(b"PK") {
        crate::sevenzip::extract(archive, dest, None)?;
    } else if head.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
        fs::copy(archive, dest.join(MANIFEST_NAME))?;
    } else {
        bail!("unrecognised archive format for {}: {:?}", archive.display(), head);
    }
    find_manifest(dest).with_context(|| format!("{MANIFEST_NAME} not in {}", archive.display()))
}

/// Download the collection archive for a revision and extract `collection.json`.
///
/// Returns the revision info and the extracted manifest path under
/// `<work_dir>/<slug>/<revision>/archive/`. Pass `info` when the caller already resolved
/// the revision, to save a GraphQL round trip.
pub fn fetch_manifest(
    client: &NexusClient,
    cref: &CollectionRef,
    revision: Option<i64>,
    work_dir: &Path,
    info: Option<RevisionInfo>,
) -> Result<(RevisionInfo, PathBuf)> {
    let info = match info {
        Some(i) => i,
        None => client.revision_info(cref, revision)?,
    };
    let out_dir = work_dir.join(&cref.slug).join(info.revision_number.to_string());
    fs::create_dir_all(&out_dir)?;
    let extracted = out_dir.join("archive");
    if extracted.exists() {
        if let Some(p) = find_manifest(&extracted) {
            return Ok((info, p));
        }
    }
    let archive = out_dir.join("collection_archive.bin");
    if !archive.exists() {
        let url = client.collection_download_url(&info)?;
        client.download(&url, &archive)?;
    }
    let path = extract_collection_archive(&archive, &extracted)?;
    Ok((info, path))
}

// ------------------------------------------------------------------------ reporting

fn count<I: IntoIterator<Item = String>>(items: I) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    for k in items {
        *map.entry(k).or_insert(0) += 1;
    }
    map
}

/// The numbers `c2mo2 fetch` prints about a manifest.
pub fn summarise(m: &Manifest) -> Value {
    let mods = &m.mods;
    let with_patches: Vec<&Mod> = mods.iter().filter(|x| x.has_patches()).collect();
    let patch_files: usize = with_patches
        .iter()
        .map(|x| match &x.patches {
            Some(Value::Object(o)) => o.len(),
            Some(Value::Array(a)) => a.len(),
            _ => 0,
        })
        .sum();
    let extra: serde_json::Map<String, Value> = m
        .extra
        .iter()
        .map(|(k, v)| {
            let shown = match v {
                Value::Array(a) => Value::from(a.len()),
                Value::Object(o) => Value::from(o.len()),
                other => other.clone(),
            };
            (k.clone(), shown)
        })
        .collect();
    serde_json::json!({
        "name": m.info.name,
        "author": m.info.author,
        "game": m.info.domain_name,
        "game_versions": m.info.game_versions(),
        "mods": mods.len(),
        "optional": mods.iter().filter(|x| x.optional).count(),
        "by_source": count(mods.iter().map(|x| if x.source.kind.is_empty() { "?".into() } else { x.source.kind.clone() })),
        "by_install_mode": count(mods.iter().map(|x| x.install_mode().as_str().to_string())),
        "by_update_policy": count(mods.iter().map(|x| x.source.update_policy.clone().unwrap_or_else(|| "?".into()))),
        "replicate_file_entries": mods.iter().map(|x| x.hashes.len()).sum::<usize>(),
        "mods_with_patches": with_patches.len(),
        "patch_files": patch_files,
        "mods_with_file_overrides": mods.iter().filter(|x| matches!(&x.file_overrides, Some(Value::Array(a)) if !a.is_empty())).count(),
        "mods_with_instructions": mods.iter().filter(|x| !x.instructions.trim().is_empty()).count(),
        "mod_types": count(mods.iter().map(|x| x.details.kind.clone())),
        "phases": count(mods.iter().map(|x| x.phase.to_string())),
        "mod_rules": m.mod_rules.len(),
        "mod_rule_types": count(m.mod_rules.iter().map(|r| if r.kind.is_empty() { "?".into() } else { r.kind.clone() })),
        "other_top_level_keys": extra,
    })
}

/// Mods whose source is not Nexus (they need a direct URL, the bundle, or manual work).
pub fn non_nexus_sources(m: &Manifest) -> Vec<Value> {
    m.mods
        .iter()
        .filter(|x| x.source.kind != "nexus")
        .map(|x| {
            let instr = x
                .source
                .instructions
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| x.instructions.clone());
            serde_json::json!({
                "name": x.name,
                "type": x.source.kind,
                "url": x.source.url,
                "instructions": instr.chars().take(120).collect::<String>(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lenient_manifest() {
        let m: Manifest = serde_json::from_str(
            r#"{"info": {"name": "X", "domainName": "skyrimspecialedition", "gameVersions": ["1.6.1170.0"]},
                "mods": [{"name": "A", "phase": "1", "optional": 0, "source": {"type": "nexus", "modId": "12", "fileId": 34, "md5": "ab", "tag": "t"}},
                         {"name": "B", "hashes": [{"path": "a.esp", "md5": "x"}], "source": {"type": "direct"}},
                         {"name": "C", "choices": {"options": [{}]}, "source": {"type": "nexus"}}],
                "modRules": [{"type": "after", "source": {"fileMD5": "a"}, "reference": {"fileMD5": "b"}}],
                "somethingElse": [1,2,3]}"#,
        )
        .unwrap();
        assert_eq!(m.mods[0].source.mod_id, Some(12));
        assert_eq!(m.mods[0].phase, 1);
        assert_eq!(m.mods[0].install_mode(), InstallMode::Fresh);
        assert_eq!(m.mods[1].install_mode(), InstallMode::Replicate);
        assert_eq!(m.mods[2].install_mode(), InstallMode::Choices);
        let s = summarise(&m);
        assert_eq!(s["other_top_level_keys"]["somethingElse"], 3);
        assert_eq!(s["game_versions"][0], "1.6.1170.0");
    }
}
