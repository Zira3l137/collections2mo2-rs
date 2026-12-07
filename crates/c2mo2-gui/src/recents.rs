//! Recently opened instances, kept in `<config dir>/collections2mo2/recents.json`.
//!
//! An entry is valid while its folder still holds a ledger (`api::instance_exists`, an
//! offline file check), so pruning on every read is cheap. On Windows, the list the
//! Python GUI kept in the registry (`HKCU\Software\collections2mo2\c2mo2-gui`, Qt's
//! `QSettings` array layout) is imported once, the first time the file is missing.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use c2mo2_core::api;

pub const MAX_RECENTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentInstance {
    pub path: String,
    pub collection_name: String,
    /// RFC 3339, UTC.
    pub last_opened: String,
}

impl RecentInstance {
    pub fn label(&self) -> String {
        let name = if self.collection_name.is_empty() {
            Path::new(&self.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            self.collection_name.clone()
        };
        format!("{name} -- {}", self.path)
    }
}

impl std::fmt::Display for RecentInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

fn store_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("C2MO2_GUI_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("recents.json"));
    }
    dirs::config_dir().map(|d| d.join("collections2mo2").join("recents.json"))
}

#[cfg(windows)]
fn legacy_registry() -> Vec<RecentInstance> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for app in [r"Software\collections2mo2\c2mo2-gui", r"Software\collections2wabbajack\c2wj-gui"] {
        let Ok(root) = hkcu.open_subkey(format!(r"{app}\recent_instances")) else {
            continue;
        };
        let size: u32 = root
            .get_value::<String, _>("size")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| root.get_value("size").ok())
            .unwrap_or(0);
        let mut out = Vec::new();
        for i in 1..=size {
            let Ok(item) = root.open_subkey(i.to_string()) else { continue };
            let get = |k: &str| item.get_value::<String, _>(k).unwrap_or_default();
            let path = get("path");
            if !path.is_empty() {
                out.push(RecentInstance {
                    path,
                    collection_name: get("collection_name"),
                    last_opened: get("last_opened"),
                });
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    Vec::new()
}

#[cfg(not(windows))]
fn legacy_registry() -> Vec<RecentInstance> {
    Vec::new()
}

fn read_raw() -> Vec<RecentInstance> {
    let Some(path) = store_path() else { return vec![] };
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => {
            let legacy = legacy_registry();
            if !legacy.is_empty() {
                save(&legacy);
            }
            legacy
        }
    }
}

pub fn save(recents: &[RecentInstance]) {
    let Some(path) = store_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let items = &recents[..recents.len().min(MAX_RECENTS)];
    if let Ok(json) = serde_json::to_vec_pretty(items) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

/// Recent instances, most recent first, with vanished ones pruned (and the pruned
/// list written back).
pub fn load() -> Vec<RecentInstance> {
    let items = read_raw();
    let valid: Vec<RecentInstance> = items.iter().filter(|r| api::instance_exists(Path::new(&r.path))).cloned().collect();
    if valid.len() != items.len() {
        save(&valid);
    }
    valid
}

/// Move `path` to the front of the list, adding it if new.
pub fn remember(path: &Path, collection_name: &str) {
    let key = path.to_string_lossy().into_owned();
    let mut items: Vec<RecentInstance> = read_raw().into_iter().filter(|r| r.path != key).collect();
    items.insert(
        0,
        RecentInstance {
            path: key,
            collection_name: collection_name.into(),
            last_opened: chrono::Utc::now().to_rfc3339(),
        },
    );
    save(&items);
}

/// Drop `path` from the list (after the instance was deleted).
pub fn forget(path: &Path) {
    let key = path.to_string_lossy();
    let items: Vec<RecentInstance> = read_raw().into_iter().filter(|r| r.path != key).collect();
    save(&items);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_prune_forget() {
        let cfg = tempfile::tempdir().unwrap();
        std::env::set_var("C2MO2_GUI_CONFIG_DIR", cfg.path());
        let inst = tempfile::tempdir().unwrap();
        fs::write(inst.path().join(c2mo2_core::ledger::LEDGER_NAME), "{}").unwrap();
        remember(inst.path(), "List");
        remember(Path::new("/definitely/not/here"), "Gone");
        let items = load();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].collection_name, "List");
        forget(inst.path());
        assert!(load().is_empty());
    }
}
