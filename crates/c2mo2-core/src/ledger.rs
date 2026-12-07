//! `<instance>/c2mo2-instance.json`: who put what into this MO2 instance.
//!
//! * `layers` -- one entry per collection revision applied, in application order (the
//!   first is the base collection); each may carry `skipped` mods.
//! * `mods` -- folder -> `{owner, owners, tag, md5, install_mode, strategy, plugins}`.
//!   Owners are `collection:<slug>@<rev>`, `tool:<id>` or `user`; a folder the ledger has
//!   never heard of is a user mod. Two layers pinning the same archive share a folder.
//! * `ini_keys` -- owner -> ini -> section -> key -> `{value, previous}`, so `remove`
//!   can restore what a layer overwrote.
//! * `display` -- the last explicit resolution/vsync/window choice.
//! * `downloads_dir` -- the archive store when not `<instance>/downloads`.
//!
//! Writes are atomic (temp file + rename).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::{de_opt_string_lenient, de_string_lenient};

pub const LEDGER_NAME: &str = "c2mo2-instance.json";
/// Pre-rename name (`collections2wabbajack`); still read.
pub const LEGACY_LEDGER_NAME: &str = "c2wj-instance.json";
pub const VERSION: i64 = 2;
pub const USER_OWNER: &str = "user";
pub const DEFAULT_DOWNLOADS_NAME: &str = "downloads";

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

pub fn collection_owner(slug: &str, revision: i64) -> String {
    format!("collection:{slug}@{revision}")
}

pub fn tool_owner(tool_id: &str) -> String {
    format!("tool:{tool_id}")
}

/// The archive store for `instance_dir` given the ledger's `downloads_dir` value.
pub fn resolve_downloads_dir(instance_dir: &Path, value: Option<&str>) -> PathBuf {
    match value.filter(|v| !v.is_empty()) {
        None => instance_dir.join(DEFAULT_DOWNLOADS_NAME),
        Some(v) => {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                p
            } else {
                instance_dir.join(p)
            }
        }
    }
}

/// Where `instance_dir` keeps its archives, reading the ledger if there is one.
pub fn downloads_dir(instance_dir: &Path) -> PathBuf {
    for name in [LEDGER_NAME, LEGACY_LEDGER_NAME] {
        let p = instance_dir.join(name);
        if p.is_file() {
            let value: Option<String> = crate::util::read_json::<Value>(&p)
                .ok()
                .and_then(|d| d.get("downloads_dir").and_then(|v| v.as_str()).map(str::to_string));
            return resolve_downloads_dir(instance_dir, value.as_deref());
        }
    }
    resolve_downloads_dir(instance_dir, None)
}

fn de_revision<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    crate::util::de_i64_default(d)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SkippedMod {
    #[serde(deserialize_with = "de_string_lenient")]
    pub name: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub stage: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Layer {
    pub slug: String,
    #[serde(deserialize_with = "de_revision")]
    pub revision: i64,
    pub name: String,
    pub author: String,
    pub added: String,
    pub profile: String,
    pub separators: Vec<String>,
    pub manifest: String,
    pub files: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previous_revisions: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "de_opt_string_lenient")]
    pub updated: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<Vec<SkippedMod>>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Layer {
    pub fn owner(&self) -> String {
        collection_owner(&self.slug, self.revision)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModRecord {
    #[serde(deserialize_with = "de_string_lenient")]
    pub owner: String,
    pub owners: Vec<String>,
    #[serde(deserialize_with = "de_string_lenient")]
    pub tag: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub md5: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub install_mode: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub strategy: String,
    pub plugins: Vec<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl ModRecord {
    /// Owners, tolerating the schema-1 `owner` / `also_owned_by` pair; deduplicated.
    pub fn owner_list(&self) -> Vec<String> {
        let mut owners: Vec<String> = self.owners.iter().filter(|o| !o.is_empty()).cloned().collect();
        if owners.is_empty() {
            if !self.owner.is_empty() {
                owners.push(self.owner.clone());
            }
            if let Some(Value::Array(also)) = self.extra.get("also_owned_by") {
                owners.extend(
                    also.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|o| !o.is_empty() && *o != self.owner)
                        .map(str::to_string),
                );
            }
        }
        let mut seen = BTreeSet::new();
        owners.retain(|o| seen.insert(o.clone()));
        owners
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct IniKey {
    pub value: Option<String>,
    pub previous: Option<String>,
}

/// ini file -> section -> key -> `{value, previous}`.
pub type IniKeys = BTreeMap<String, BTreeMap<String, BTreeMap<String, IniKey>>>;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Display {
    pub resolution: Option<String>,
    pub vsync: Option<String>,
    pub window: Option<String>,
    pub updated: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GameInfo {
    pub domain: Option<String>,
    pub mo2_name: Option<String>,
    pub source_path: Option<String>,
    pub stock_game_dir: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Mo2Info {
    pub version: Option<String>,
    pub rootbuilder_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LedgerData {
    pub version: i64,
    pub created: String,
    pub updated: String,
    pub game: GameInfo,
    pub mo2: Mo2Info,
    pub layers: Vec<Layer>,
    pub mods: BTreeMap<String, ModRecord>,
    pub tools: BTreeMap<String, Value>,
    /// Raw JSON so schema-1 list-shaped sections survive until [`Ledger::upgrade`].
    pub ini_keys: BTreeMap<String, BTreeMap<String, BTreeMap<String, Value>>>,
    pub display: Display,
    pub downloads_dir: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for LedgerData {
    fn default() -> Self {
        let now = now_iso();
        Self {
            version: VERSION,
            created: now.clone(),
            updated: now,
            game: GameInfo::default(),
            mo2: Mo2Info::default(),
            layers: vec![],
            mods: BTreeMap::new(),
            tools: BTreeMap::new(),
            ini_keys: BTreeMap::new(),
            display: Display::default(),
            downloads_dir: None,
            extra: Default::default(),
        }
    }
}

fn normalise_section(entries: &Value) -> BTreeMap<String, IniKey> {
    match entries {
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                let key = match v {
                    Value::Object(o) => IniKey {
                        value: o.get("value").and_then(value_str),
                        previous: o.get("previous").and_then(value_str),
                    },
                    other => IniKey {
                        value: value_str(other),
                        previous: None,
                    },
                };
                (k.clone(), key)
            })
            .collect(),
        Value::Array(list) => list.iter().map(|k| (value_str(k).unwrap_or_default(), IniKey::default())).collect(),
        _ => BTreeMap::new(),
    }
}

fn value_str(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// The parsed ledger of one MO2 instance.
#[derive(Debug, Clone)]
pub struct Ledger {
    pub instance_dir: PathBuf,
    pub path: PathBuf,
    pub data: LedgerData,
}

impl Ledger {
    pub fn new(instance_dir: &Path) -> Self {
        Self {
            instance_dir: instance_dir.to_path_buf(),
            path: instance_dir.join(LEDGER_NAME),
            data: LedgerData::default(),
        }
    }

    /// Read `<instance_dir>/c2mo2-instance.json` (or the legacy name), or start fresh.
    pub fn load(instance_dir: &Path) -> Self {
        let mut path = instance_dir.join(LEDGER_NAME);
        if !path.exists() {
            path = instance_dir.join(LEGACY_LEDGER_NAME);
            if !path.exists() {
                return Self::new(instance_dir);
            }
        }
        let Ok(data) = crate::util::read_json::<LedgerData>(&path) else {
            return Self::new(instance_dir);
        };
        let mut led = Self {
            instance_dir: instance_dir.to_path_buf(),
            path: instance_dir.join(LEDGER_NAME),
            data,
        };
        if led.data.version < VERSION {
            led.upgrade();
        }
        led
    }

    pub fn exists(instance_dir: &Path) -> bool {
        instance_dir.join(LEDGER_NAME).is_file() || instance_dir.join(LEGACY_LEDGER_NAME).is_file()
    }

    pub fn save(&mut self) -> Result<PathBuf> {
        self.data.updated = now_iso();
        crate::util::write_json(&self.path, &self.data)?;
        Ok(self.path.clone())
    }

    pub fn set_game(&mut self, domain: Option<&str>, mo2_name: Option<&str>, source_path: Option<&str>, stock_game_dir: Option<&str>) {
        let g = &mut self.data.game;
        if let Some(d) = domain {
            g.domain = Some(d.into());
        }
        if let Some(n) = mo2_name {
            g.mo2_name = Some(n.into());
        }
        if let Some(s) = source_path {
            g.source_path = Some(s.into());
        }
        g.stock_game_dir = stock_game_dir.map(str::to_string);
    }

    pub fn downloads_dir(&self) -> PathBuf {
        resolve_downloads_dir(&self.instance_dir, self.data.downloads_dir.as_deref())
    }

    /// Record a custom archive store; the default location is stored as null.
    pub fn set_downloads_dir(&mut self, path: Option<&Path>) {
        self.data.downloads_dir = path.and_then(|p| {
            let resolved = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
            let default = std::path::absolute(self.instance_dir.join(DEFAULT_DOWNLOADS_NAME)).ok();
            (Some(&resolved) != default.as_ref()).then(|| resolved.to_string_lossy().into_owned())
        });
    }

    pub fn set_mo2(&mut self, version: Option<&str>, rootbuilder_version: Option<&str>) {
        if let Some(v) = version {
            self.data.mo2.version = Some(v.into());
        }
        if let Some(v) = rootbuilder_version {
            self.data.mo2.rootbuilder_version = Some(v.into());
        }
    }

    /// Add (or refresh) the layer for `slug@revision`, keeping its list position.
    #[allow(clippy::too_many_arguments)]
    pub fn register_layer(
        &mut self,
        slug: &str,
        revision: i64,
        name: &str,
        author: &str,
        profile: &str,
        separators: &[String],
        manifest: &str,
        files: BTreeMap<String, String>,
    ) -> &mut Layer {
        let mut layer = Layer {
            slug: slug.into(),
            revision,
            name: name.into(),
            author: author.into(),
            added: now_iso(),
            profile: profile.into(),
            separators: separators.to_vec(),
            manifest: manifest.into(),
            files,
            ..Default::default()
        };
        if let Some(i) = self.data.layers.iter().position(|l| l.slug == slug && l.revision == revision) {
            let existing = &self.data.layers[i];
            if !existing.added.is_empty() {
                layer.added = existing.added.clone();
            }
            if layer.files.is_empty() {
                layer.files = existing.files.clone();
            }
            layer.previous_revisions = existing.previous_revisions.clone();
            layer.updated = existing.updated.clone();
            layer.skipped = existing.skipped.clone();
            self.data.layers[i] = layer;
            return &mut self.data.layers[i];
        }
        self.data.layers.push(layer);
        self.data.layers.last_mut().expect("pushed")
    }

    /// Re-pin an existing layer to `new_revision`, in place.
    #[allow(clippy::too_many_arguments)]
    pub fn update_layer_revision(
        &mut self,
        slug: &str,
        old_revision: i64,
        new_revision: i64,
        name: &str,
        author: &str,
        manifest: &str,
        files: Option<BTreeMap<String, String>>,
    ) -> Option<&mut Layer> {
        let layer = self.layer_mut(slug, old_revision)?;
        if old_revision != new_revision {
            layer.previous_revisions.push(old_revision);
        }
        layer.revision = new_revision;
        layer.updated = Some(now_iso());
        if !name.is_empty() {
            layer.name = name.into();
        }
        if !author.is_empty() {
            layer.author = author.into();
        }
        if !manifest.is_empty() {
            layer.manifest = manifest.into();
        }
        if let Some(f) = files.filter(|f| !f.is_empty()) {
            layer.files = f;
        }
        Some(layer)
    }

    /// Record the mods a layer went in without; always written so a clean run clears it.
    pub fn set_layer_skipped(&mut self, slug: &str, revision: i64, skipped: Vec<SkippedMod>) {
        if let Some(l) = self.layer_mut(slug, revision) {
            l.skipped = Some(skipped);
        }
    }

    pub fn layer_skipped(layer: &Layer) -> Vec<SkippedMod> {
        layer.skipped.clone().unwrap_or_default()
    }

    pub fn layer(&self, slug: &str, revision: i64) -> Option<&Layer> {
        self.data.layers.iter().find(|l| l.slug == slug && l.revision == revision)
    }

    pub fn layer_mut(&mut self, slug: &str, revision: i64) -> Option<&mut Layer> {
        self.data.layers.iter_mut().find(|l| l.slug == slug && l.revision == revision)
    }

    pub fn layer_by_slug(&self, slug: &str) -> Option<&Layer> {
        self.data.layers.iter().rev().find(|l| l.slug == slug)
    }

    pub fn base_layer(&self) -> Option<&Layer> {
        self.data.layers.first()
    }

    pub fn drop_layer(&mut self, slug: &str, revision: i64) -> Option<Layer> {
        let i = self.data.layers.iter().position(|l| l.slug == slug && l.revision == revision)?;
        Some(self.data.layers.remove(i))
    }

    /// Record that `folder` belongs to `owner` (primary), keeping other owners.
    #[allow(clippy::too_many_arguments)]
    pub fn set_mod_owner(&mut self, folder: &str, owner: &str, tag: &str, md5: &str, install_mode: &str, strategy: &str, plugins: &[String]) {
        let others: Vec<String> = self
            .data
            .mods
            .get(folder)
            .map(|r| r.owner_list())
            .unwrap_or_default()
            .into_iter()
            .filter(|o| o != owner && o != USER_OWNER)
            .collect();
        let mut owners = vec![owner.to_string()];
        owners.extend(others);
        self.data.mods.insert(
            folder.into(),
            ModRecord {
                owner: owner.into(),
                owners,
                tag: tag.into(),
                md5: md5.into(),
                install_mode: install_mode.into(),
                strategy: strategy.into(),
                plugins: plugins.to_vec(),
                extra: Default::default(),
            },
        );
    }

    pub fn add_mod_owner(&mut self, folder: &str, owner: &str) -> Vec<String> {
        let Some(record) = self.data.mods.get_mut(folder) else {
            self.set_mod_owner(folder, owner, "", "", "", "", &[]);
            return vec![owner.to_string()];
        };
        let mut owners = record.owner_list();
        if !owners.iter().any(|o| o == owner) {
            owners.push(owner.into());
        }
        if record.owner.is_empty() {
            record.owner = owners[0].clone();
        }
        record.owners = owners.clone();
        record.extra.remove("also_owned_by");
        owners
    }

    /// Drop `owner` from a folder; returns who remains (empty: the caller may delete it).
    pub fn remove_mod_owner(&mut self, folder: &str, owner: &str) -> Vec<String> {
        let Some(record) = self.data.mods.get_mut(folder) else { return vec![] };
        let owners: Vec<String> = record.owner_list().into_iter().filter(|o| o != owner).collect();
        if owners.is_empty() {
            self.data.mods.remove(folder);
            return vec![];
        }
        record.owners = owners.clone();
        record.owner = owners[0].clone();
        record.extra.remove("also_owned_by");
        owners
    }

    /// Owners of a `mods/` folder; `["user"]` for anything the ledger does not know.
    pub fn owners_of(&self, folder: &str) -> Vec<String> {
        match self.data.mods.get(folder).map(|r| r.owner_list()) {
            Some(o) if !o.is_empty() => o,
            _ => vec![USER_OWNER.into()],
        }
    }

    /// Merge INI keys into `owner`'s set, keeping the first-recorded `previous`.
    pub fn record_ini_keys(&mut self, owner: &str, keys: &IniKeys) {
        let bucket = self.data.ini_keys.entry(owner.into()).or_default();
        for (ini, sections) in keys {
            let ini_bucket = bucket.entry(ini.clone()).or_default();
            for (section, entries) in sections {
                let mut sec = ini_bucket.get(section).map(normalise_section).unwrap_or_default();
                for (key, info) in entries {
                    let previous = match sec.get(key) {
                        Some(existing) => existing.previous.clone(),
                        None => info.previous.clone(),
                    };
                    sec.insert(
                        key.clone(),
                        IniKey {
                            value: info.value.clone(),
                            previous,
                        },
                    );
                }
                ini_bucket.insert(section.clone(), serde_json::to_value(sec).expect("ini keys"));
            }
        }
    }

    pub fn ini_keys_of(&self, owner: &str) -> IniKeys {
        self.data
            .ini_keys
            .get(owner)
            .map(|inis| {
                inis.iter()
                    .map(|(ini, sections)| (ini.clone(), sections.iter().map(|(s, e)| (s.clone(), normalise_section(e))).collect()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn drop_ini_keys(&mut self, owner: &str) {
        self.data.ini_keys.remove(owner);
    }

    /// Persist effective display fields; `None` leaves a field as it is.
    pub fn set_display(&mut self, resolution: Option<&str>, vsync: Option<&str>, window: Option<&str>) {
        if resolution.is_none() && vsync.is_none() && window.is_none() {
            return;
        }
        let d = &mut self.data.display;
        if let Some(r) = resolution {
            d.resolution = Some(r.into());
        }
        if let Some(v) = vsync {
            d.vsync = Some(v.into());
        }
        if let Some(w) = window {
            d.window = Some(w.into());
        }
        d.updated = Some(now_iso());
    }

    pub fn clear_display(&mut self) {
        self.data.display = Display::default();
    }

    /// Sort every folder's owners by layer application order.
    pub fn normalise_owner_order(&mut self) {
        let rank: std::collections::HashMap<String, usize> = self.data.layers.iter().enumerate().map(|(i, l)| (l.owner(), i)).collect();
        let n = rank.len();
        for record in self.data.mods.values_mut() {
            let mut owners = record.owner_list();
            if owners.len() < 2 {
                continue;
            }
            owners.sort_by_key(|o| rank.get(o).copied().unwrap_or(n));
            record.owner = owners[0].clone();
            record.owners = owners;
        }
    }

    pub fn mods_owned_by(&self, owner: &str, primary_only: bool) -> Vec<String> {
        self.data
            .mods
            .iter()
            .filter(|(_, r)| {
                if primary_only {
                    r.owner == owner
                } else {
                    r.owner_list().iter().any(|o| o == owner)
                }
            })
            .map(|(f, _)| f.clone())
            .collect()
    }

    /// Folders `owner` is the *sole* owner of: exactly what removing it may delete.
    pub fn mods_owned_only_by(&self, owner: &str) -> Vec<String> {
        self.data
            .mods
            .iter()
            .filter(|(_, r)| r.owner_list() == [owner])
            .map(|(f, _)| f.clone())
            .collect()
    }

    /// Normalise a schema-1 file in place.
    pub fn upgrade(&mut self) {
        for record in self.data.mods.values_mut() {
            let owners = record.owner_list();
            if !owners.is_empty() {
                record.owner = owners[0].clone();
                record.owners = owners;
            }
            record.extra.remove("also_owned_by");
        }
        for inis in self.data.ini_keys.values_mut() {
            for sections in inis.values_mut() {
                for entries in sections.values_mut() {
                    *entries = serde_json::to_value(normalise_section(entries)).expect("ini keys");
                }
            }
        }
        self.data.version = VERSION;
    }

    pub fn separator_folders(&self) -> BTreeSet<String> {
        self.data.layers.iter().flat_map(|l| l.separators.iter().cloned()).collect()
    }

    /// `mods/` folder -> owners for what is on disk; unknown folders are `["user"]`.
    pub fn scan_mods_dir(&self, mods_dir: Option<&Path>) -> BTreeMap<String, Vec<String>> {
        let mods_dir = mods_dir.map(Path::to_path_buf).unwrap_or_else(|| self.instance_dir.join("mods"));
        let Ok(rd) = std::fs::read_dir(&mods_dir) else { return BTreeMap::new() };
        let mut separators = BTreeMap::new();
        for l in &self.data.layers {
            for s in &l.separators {
                separators.insert(s.clone(), l.owner());
            }
        }
        rd.filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let owners = match separators.get(&name) {
                    Some(o) if !self.data.mods.contains_key(&name) => vec![o.clone()],
                    _ => self.owners_of(&name),
                };
                (name, owners)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_and_layers() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::new(dir.path());
        l.register_layer("base", 1, "Base", "a", "Default", &["Phase 1_separator".into()], "m", Default::default());
        l.register_layer("addon", 3, "Addon", "b", "Default", &[], "m2", Default::default());
        l.set_mod_owner("SKSE", "collection:addon@3", "t", "m", "fresh", "root", &[]);
        l.add_mod_owner("SKSE", "collection:base@1");
        l.normalise_owner_order();
        assert_eq!(l.owners_of("SKSE"), vec!["collection:base@1", "collection:addon@3"]);
        assert_eq!(l.owners_of("Mine"), vec!["user"]);
        assert!(l.mods_owned_only_by("collection:base@1").is_empty());
        assert_eq!(l.remove_mod_owner("SKSE", "collection:base@1"), vec!["collection:addon@3"]);
        assert_eq!(l.mods_owned_only_by("collection:addon@3"), vec!["SKSE"]);
        l.update_layer_revision("addon", 3, 4, "", "", "", None);
        assert_eq!(l.layer("addon", 4).unwrap().previous_revisions, vec![3]);
        l.save().unwrap();
        let back = Ledger::load(dir.path());
        assert_eq!(back.data.layers.len(), 2);
        assert_eq!(back.base_layer().unwrap().slug, "base");
    }

    #[test]
    fn schema1_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(LEGACY_LEDGER_NAME),
            r#"{"version": 1, "layers": [{"slug": "x", "revision": "5"}], "mods": {"A": {"owner": "collection:x@5", "also_owned_by": ["tool:y"]}},
                "ini_keys": {"collection:x@5": {"Skyrim.ini": {"Display": ["iSize H"]}}}}"#,
        )
        .unwrap();
        let l = Ledger::load(dir.path());
        assert_eq!(l.data.layers[0].revision, 5);
        assert_eq!(l.owners_of("A"), vec!["collection:x@5", "tool:y"]);
        let keys = l.ini_keys_of("collection:x@5");
        assert!(keys["Skyrim.ini"]["Display"].contains_key("iSize H"));
    }

    #[test]
    fn ini_previous_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::new(dir.path());
        let mut k: IniKeys = BTreeMap::new();
        k.entry("a.ini".into()).or_default().entry("S".into()).or_default().insert(
            "k".into(),
            IniKey {
                value: Some("1".into()),
                previous: Some("0".into()),
            },
        );
        l.record_ini_keys("o", &k);
        k.get_mut("a.ini").unwrap().get_mut("S").unwrap().insert(
            "k".into(),
            IniKey {
                value: Some("2".into()),
                previous: Some("1".into()),
            },
        );
        l.record_ini_keys("o", &k);
        assert_eq!(
            l.ini_keys_of("o")["a.ini"]["S"]["k"],
            IniKey {
                value: Some("2".into()),
                previous: Some("0".into())
            }
        );
    }
}
