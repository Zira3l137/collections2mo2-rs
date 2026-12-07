//! Nexus mod categories for MO2's mod list.
//!
//! MO2 shows a category only when each mod's `meta.ini` carries `category="<mo2 id>,"` /
//! `nexusCategory=<nexus id>` *and* the instance root has `categories.dat`
//! (`<mo2 id>|<name>|0`) and `nexuscatmap.dat` (`<mo2 id>|<name>|<nexus id>`). MO2's own
//! importer numbers categories 1..n in ascending Nexus id order; those files are only
//! created when the instance has neither, because every `category=` value is relative
//! to whatever numbering is already on disk.
//!
//! Categories are cosmetic: any fetch failure costs one warning and nothing else.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::manifest::{Manifest, Mod};
use crate::nexus::{NexusClient, NexusError, NexusResult};
use crate::reporter::Reporter;

pub const CATEGORIES_DAT: &str = "categories.dat";
pub const NEXUSCATMAP_DAT: &str = "nexuscatmap.dat";

const MOD_CATEGORY_QUERY: &str = r#"
query($slug: String!, $rev: Int!) {
  collectionRevision(slug: $slug, revision: $rev, viewAdultContent: true) {
    modFiles { file { modId mod { modId modCategory { id name } } } }
  }
}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameCategory {
    pub nexus_id: i64,
    pub name: String,
    pub parent_nexus_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryEntry {
    pub mo2_id: i64,
    pub nexus_id: i64,
    pub name: String,
}

fn norm(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The MO2 id <-> Nexus id mapping an instance is using.
#[derive(Debug, Clone, Default)]
pub struct CategoryTable {
    pub entries: Vec<CategoryEntry>,
    by_nexus: HashMap<i64, usize>,
    by_name: HashMap<String, usize>,
}

impl CategoryTable {
    pub fn new(entries: Vec<CategoryEntry>) -> Self {
        let mut by_nexus = HashMap::new();
        let mut by_name = HashMap::new();
        for (i, e) in entries.iter().enumerate() {
            by_nexus.entry(e.nexus_id).or_insert(i);
            by_name.entry(norm(&e.name)).or_insert(i);
        }
        Self { entries, by_nexus, by_name }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Number the game's categories the way MO2's importer does: 1..n by Nexus id.
    pub fn from_nexus(categories: &[GameCategory]) -> Self {
        let mut sorted: Vec<&GameCategory> = categories.iter().collect();
        sorted.sort_by_key(|c| c.nexus_id);
        Self::new(
            sorted
                .iter()
                .enumerate()
                .map(|(i, c)| CategoryEntry {
                    mo2_id: i as i64 + 1,
                    nexus_id: c.nexus_id,
                    name: c.name.clone(),
                })
                .collect(),
        )
    }

    /// The instance's own `nexuscatmap.dat`, or `None` when it has none.
    pub fn from_instance(instance_dir: &Path) -> Option<Self> {
        let bytes = fs::read(instance_dir.join(NEXUSCATMAP_DAT)).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let mut entries: Vec<CategoryEntry> = text
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('|').collect();
                if parts.len() != 3 {
                    return None;
                }
                Some(CategoryEntry {
                    mo2_id: parts[0].trim().parse().ok()?,
                    nexus_id: parts[2].trim().parse().ok()?,
                    name: parts[1].to_string(),
                })
            })
            .collect();
        if entries.is_empty() {
            return None;
        }
        entries.sort_by_key(|e| e.mo2_id);
        Some(Self::new(entries))
    }

    /// Rebuild from a stored game-category list (`[{nexus_id, name, parent}]`) or a
    /// `to_json` dump (with `mo2_id`).
    pub fn from_json(rows: &[Value]) -> Self {
        let rows: Vec<&Value> = rows.iter().filter(|r| r.is_object()).collect();
        let int = |v: Option<&Value>| v.and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()));
        if rows.iter().any(|r| r.get("mo2_id").is_some()) {
            let mut entries: Vec<CategoryEntry> = rows
                .iter()
                .filter_map(|r| {
                    Some(CategoryEntry {
                        mo2_id: int(r.get("mo2_id"))?,
                        nexus_id: int(r.get("nexus_id"))?,
                        name: r.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    })
                })
                .collect();
            entries.sort_by_key(|e| e.mo2_id);
            return Self::new(entries);
        }
        let cats: Vec<GameCategory> = rows
            .iter()
            .filter_map(|r| {
                Some(GameCategory {
                    nexus_id: int(r.get("nexus_id"))?,
                    name: r.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    parent_nexus_id: r.get("parent").and_then(|v| v.as_i64()),
                })
            })
            .collect();
        Self::from_nexus(&cats)
    }

    pub fn mo2_id_for_nexus(&self, nexus_id: i64) -> Option<i64> {
        self.by_nexus.get(&nexus_id).map(|i| self.entries[*i].mo2_id)
    }

    pub fn nexus_id_for_name(&self, name: &str) -> Option<i64> {
        self.by_name.get(&norm(name)).map(|i| self.entries[*i].nexus_id)
    }
}

pub fn render_categories_dat(t: &CategoryTable) -> String {
    t.entries.iter().map(|e| format!("{}|{}|0\n", e.mo2_id, e.name)).collect()
}

pub fn render_nexuscatmap_dat(t: &CategoryTable) -> String {
    t.entries.iter().map(|e| format!("{}|{}|{}\n", e.mo2_id, e.name, e.nexus_id)).collect()
}

/// Create `categories.dat`/`nexuscatmap.dat`, but only if the instance has neither.
pub fn write_instance_files(instance_dir: &Path, table: &CategoryTable, rep: Option<&dyn Reporter>) -> Result<Vec<PathBuf>> {
    let cat = instance_dir.join(CATEGORIES_DAT);
    let map = instance_dir.join(NEXUSCATMAP_DAT);
    if table.is_empty() || cat.exists() || map.exists() {
        return Ok(vec![]);
    }
    fs::create_dir_all(instance_dir)?;
    fs::write(&cat, render_categories_dat(table))?;
    fs::write(&map, render_nexuscatmap_dat(table))?;
    if let Some(rep) = rep {
        rep.log(&format!("categories: wrote {} categories to categories.dat/nexuscatmap.dat", table.len()));
    }
    Ok(vec![cat, map])
}

/// The two `[General]` lines MO2 writes for a categorised mod.
pub fn meta_ini_lines(mo2_id: i64, nexus_id: i64) -> [String; 2] {
    let category = if mo2_id > 0 { format!("category=\"{mo2_id},\"") } else { "category=0".into() };
    [category, format!("nexusCategory={nexus_id}")]
}

fn split_key(line: &str) -> String {
    line.split_once('=').map(|(k, _)| k.trim().to_lowercase()).unwrap_or_default()
}

fn is_unset_category(value: &str) -> bool {
    matches!(value.trim().trim_matches('"').trim_matches(',').trim(), "" | "0")
}

/// Top up an existing mod's `meta.ini` with its category keys; true if it changed.
/// Line based, so MO2's quoted descriptions and `@Variant(...)` blobs survive. Without
/// `force` a category the user picked is left alone (only the placeholder 0 is filled).
pub fn apply_meta_ini(meta_path: &Path, mo2_id: i64, nexus_id: i64, force: bool) -> bool {
    let Ok(bytes) = fs::read(meta_path) else { return false };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing = text.ends_with('\n') || text.ends_with('\r');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let Some(start) = lines.iter().position(|l| l.trim().eq_ignore_ascii_case("[general]")) else {
        return false;
    };
    let mut end = lines.len();
    for (i, l) in lines.iter().enumerate().skip(start + 1) {
        let s = l.trim();
        if s.starts_with('[') && s.ends_with(']') {
            end = i;
            break;
        }
    }
    let cat_at = (start + 1..end).find(|i| split_key(&lines[*i]) == "category");
    let nex_at = (start + 1..end).find(|i| split_key(&lines[*i]) == "nexuscategory");
    let [want_cat, want_nex] = meta_ini_lines(mo2_id, nexus_id);
    let mut changed = false;
    let cat_at = match cat_at {
        None => {
            lines.insert(end, want_cat);
            changed = true;
            end
        }
        Some(i) => {
            let current = lines[i].split_once('=').map(|(_, v)| v).unwrap_or("").to_string();
            if lines[i] != want_cat && (force || is_unset_category(&current)) {
                lines[i] = want_cat;
                changed = true;
            }
            i
        }
    };
    // A category line inserted at `end` sits after every key of [General], so
    // `nex_at` (found before `end`) is unaffected.
    match nex_at {
        None => {
            lines.insert(cat_at + 1, want_nex);
            changed = true;
        }
        Some(i) => {
            let current = lines[i].split_once('=').map(|(_, v)| v.trim()).unwrap_or("").to_string();
            if lines[i] != want_nex && (force || current.is_empty() || current == "0") {
                lines[i] = want_nex;
                changed = true;
            }
        }
    }
    if !changed {
        return false;
    }
    let mut out = lines.join(newline);
    if trailing {
        out.push_str(newline);
    }
    fs::write(meta_path, out).is_ok()
}

/// The game's whole category list from the v1 game endpoint.
pub fn fetch_game_categories(client: &NexusClient, domain: &str) -> NexusResult<Vec<GameCategory>> {
    let body = client.game_info(domain)?;
    let raw = body
        .get("categories")
        .and_then(|c| c.as_array())
        .ok_or_else(|| NexusError::Api(format!("unexpected game info response for {domain}: no categories list")))?;
    Ok(raw
        .iter()
        .filter_map(|row| {
            let nexus_id = row.get("category_id").and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))?;
            Some(GameCategory {
                nexus_id,
                name: row.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                parent_nexus_id: row.get("parent_category").and_then(|v| v.as_i64()).filter(|p| *p != 0),
            })
        })
        .collect())
}

/// GraphQL's `modCategory.id` is `"<nexus category id>,<game id>"`; take the first.
pub fn parse_mod_category_id(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.split(',').next()?.trim().parse().ok(),
        _ => None,
    }
}

/// `modId -> (nexus category id, name)` for every mod file in a collection revision.
pub fn fetch_mod_categories(client: &NexusClient, slug: &str, revision: i64) -> NexusResult<HashMap<i64, (i64, String)>> {
    let data = client.graphql(MOD_CATEGORY_QUERY, json!({"slug": slug, "rev": revision}))?;
    let mut out = HashMap::new();
    let files = data
        .pointer("/collectionRevision/modFiles")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for mf in files {
        let file = mf.get("file").cloned().unwrap_or(Value::Null);
        let m = file.get("mod").cloned().unwrap_or(Value::Null);
        let cat = m.get("modCategory").cloned().unwrap_or(Value::Null);
        let Some(nexus_id) = cat.get("id").and_then(parse_mod_category_id) else {
            continue;
        };
        let raw = m.get("modId").filter(|v| !v.is_null()).or_else(|| file.get("modId"));
        let Some(mod_id) = raw.and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok())) else {
            continue;
        };
        out.entry(mod_id)
            .or_insert((nexus_id, cat.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string()));
    }
    Ok(out)
}

/// One collection layer's category data (`c2mo2/<slug>-<rev>.categories.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerCategories {
    pub domain: String,
    pub fetched: String,
    pub game_categories: Vec<Value>,
    pub mods: BTreeMap<String, Value>,
}

impl LayerCategories {
    /// `(mo2 id, nexus id)` for one manifest mod. The GraphQL id wins; the manifest's
    /// `details.category` name is an exact (case/space-insensitive) fallback. A known
    /// Nexus id the table lacks still returns mo2 id 0 so `nexusCategory` is recorded.
    pub fn resolve(&self, m: &Mod, table: &CategoryTable) -> Option<(i64, i64)> {
        let mut nexus_id = m
            .source
            .mod_id
            .and_then(|id| self.mods.get(&id.to_string()))
            .and_then(|r| r.get("nexus_id"))
            .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()));
        if nexus_id.is_none() && !m.details.category.is_empty() {
            nexus_id = table.nexus_id_for_name(&m.details.category);
        }
        let nexus_id = nexus_id?;
        Some((table.mo2_id_for_nexus(nexus_id).unwrap_or(0), nexus_id))
    }

    /// The instance's own table if it has one, else this layer's.
    pub fn table_for(&self, instance_dir: &Path) -> CategoryTable {
        CategoryTable::from_instance(instance_dir).unwrap_or_else(|| CategoryTable::from_json(&self.game_categories))
    }
}

pub fn load_layer(path: &Path) -> Option<LayerCategories> {
    let mut l: LayerCategories = crate::util::read_json(path).ok()?;
    l.game_categories.retain(|r| r.is_object());
    l.mods.retain(|_, v| v.is_object());
    Some(l)
}

/// Fetch a layer's categories, write `out_json` and seed the instance's .dat files.
/// `None` (after one warning) on any failure.
#[allow(clippy::too_many_arguments)]
pub fn prepare_layer(
    client: &NexusClient,
    domain: &str,
    slug: &str,
    revision: i64,
    manifest: Option<&Manifest>,
    out_json: &Path,
    instance_dir: Option<&Path>,
    rep: &dyn Reporter,
) -> Option<LayerCategories> {
    let fetched = fetch_game_categories(client, domain).and_then(|g| Ok((g, fetch_mod_categories(client, slug, revision)?)));
    let (game, mods) = match fetched {
        Ok(v) => v,
        Err(e) => {
            rep.warn(&format!("categories: could not fetch Nexus categories ({e}); mods stay uncategorised"));
            return None;
        }
    };
    let table = CategoryTable::from_nexus(&game);
    if let Some(dir) = instance_dir {
        let _ = write_instance_files(dir, &table, Some(rep));
    }
    let layer = LayerCategories {
        domain: domain.into(),
        fetched: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        game_categories: game
            .iter()
            .map(|c| json!({"nexus_id": c.nexus_id, "name": c.name, "parent": c.parent_nexus_id}))
            .collect(),
        mods: mods
            .into_iter()
            .map(|(k, (id, name))| (k.to_string(), json!({"nexus_id": id, "name": name})))
            .collect(),
    };
    if let Err(e) = crate::util::write_json(out_json, &layer) {
        rep.warn(&format!("categories: could not write {} ({e}); mods stay uncategorised", out_json.display()));
        return None;
    }
    if let Some(m) = manifest.filter(|m| !m.mods.is_empty()) {
        let matched = m.mods.iter().filter(|x| layer.resolve(x, &table).is_some()).count();
        rep.log(&format!(
            "categories: {} game categories, {matched} of {} mod(s) matched",
            game.len(),
            m.mods.len()
        ));
    }
    Some(layer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbering_and_dat() {
        let t = CategoryTable::from_nexus(&[
            GameCategory {
                nexus_id: 30,
                name: "B".into(),
                parent_nexus_id: None,
            },
            GameCategory {
                nexus_id: 20,
                name: "A  x".into(),
                parent_nexus_id: None,
            },
        ]);
        assert_eq!(render_categories_dat(&t), "1|A  x|0\n2|B|0\n");
        assert_eq!(render_nexuscatmap_dat(&t), "1|A  x|20\n2|B|30\n");
        assert_eq!(t.nexus_id_for_name("a X"), Some(20));
    }

    #[test]
    fn meta_topup() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("meta.ini");
        fs::write(&p, "[General]\r\nmodid=1\r\ncategory=0\r\n\r\n[installedFiles]\r\nsize=1\r\n").unwrap();
        assert!(apply_meta_ini(&p, 9, 33, false));
        let t = fs::read_to_string(&p).unwrap();
        assert!(t.contains("category=\"9,\"\r\nnexusCategory=33\r\n"));
        // User's own choice survives without force.
        fs::write(&p, "[General]\ncategory=\"4,\"\nnexusCategory=33\n").unwrap();
        assert!(!apply_meta_ini(&p, 9, 33, false));
        assert!(apply_meta_ini(&p, 9, 33, true));
        // Missing keys get inserted at the end of [General].
        fs::write(&p, "[General]\nmodid=1\n[x]\n").unwrap();
        assert!(apply_meta_ini(&p, 2, 5, false));
        assert_eq!(fs::read_to_string(&p).unwrap(), "[General]\nmodid=1\ncategory=\"2,\"\nnexusCategory=5\n[x]\n");
    }

    #[test]
    fn parse_ids() {
        assert_eq!(parse_mod_category_id(&json!("24,1704")), Some(24));
        assert_eq!(parse_mod_category_id(&json!(7)), Some(7));
        assert_eq!(parse_mod_category_id(&json!(null)), None);
    }
}
