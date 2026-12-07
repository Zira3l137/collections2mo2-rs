//! Shared naming rules so the installer and the profile writer agree on folder names.

use std::collections::{HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;
use sha1::{Digest, Sha1};

use crate::manifest::Mod;

static ILLEGAL: Lazy<Regex> = Lazy::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap());

/// Windows MAX_PATH is 260 for the whole path. The instance path, the mod folder and the
/// mod's own (often deeply nested) files share that budget, so keep folder names short.
pub const MAX_FOLDER_NAME: usize = 80;

/// MO2 recognises a mod folder whose name ends in this as a separator row.
pub const SEP_SUFFIX: &str = "_separator";

fn is_reserved(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    if matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = up.strip_prefix(prefix) {
            if rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9') {
                return true;
            }
        }
    }
    false
}

fn char_prefix(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

fn trim_dots_spaces(s: &str) -> &str {
    s.trim_end_matches(['.', ' '])
}

/// Make a collection mod name safe as an MO2 mod folder name.
///
/// Mirrors MO2's `fixDirectoryName`: collapse whitespace, drop characters illegal on
/// Windows, strip trailing dots/spaces, avoid DOS device names. Never returns "".
/// Names longer than [`MAX_FOLDER_NAME`] are truncated and suffixed with a short hash of
/// the full name so they stay unique and deterministic.
pub fn sanitize_folder_name(name: &str) -> String {
    let collapsed = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cleaned = trim_dots_spaces(&ILLEGAL.replace_all(&collapsed, "")).to_string();
    if cleaned.is_empty() {
        cleaned = "unnamed_mod".into();
    } else if is_reserved(&cleaned) {
        cleaned = format!("{cleaned}_mod");
    }
    if cleaned.chars().count() > MAX_FOLDER_NAME {
        let digest = hex::encode(Sha1::digest(cleaned.as_bytes()));
        let head = trim_dots_spaces(char_prefix(&cleaned, MAX_FOLDER_NAME - 8));
        cleaned = format!("{head} ~{}", &digest[..6]);
    }
    cleaned
}

/// MO2 mod folder / `modlist.txt` name for a collection manifest mod entry.
pub fn mod_folder_name(m: &Mod) -> String {
    sanitize_folder_name(&m.name)
}

/// `base` with ` ~<suffix>` appended, staying within [`MAX_FOLDER_NAME`].
pub fn with_suffix(base: &str, suffix: &str) -> String {
    let tail = format!(" ~{suffix}");
    let keep = MAX_FOLDER_NAME.saturating_sub(tail.chars().count());
    format!("{}{tail}", trim_dots_spaces(char_prefix(base, keep)))
}

/// Map every manifest mod's `source.tag` to a unique MO2 folder name.
///
/// The first occurrence of a name keeps the plain name; later ones get a ` ~<tag>`
/// suffix. `taken` maps folder names already in the instance (from earlier layers) to
/// the md5 that produced them: a collision with the same md5 shares the folder, a
/// different md5 gets a ` ~<suffix>` folder of its own.
pub fn assign_folder_names(mods: &[Mod], taken: Option<&HashMap<String, String>>, suffix: &str) -> HashMap<String, String> {
    let external: HashMap<String, &str> = taken
        .map(|t| t.iter().map(|(k, v)| (k.to_lowercase(), v.as_str())).collect())
        .unwrap_or_default();
    let mut used: HashSet<String> = HashSet::new();
    let mut result = HashMap::with_capacity(mods.len());
    for m in mods {
        let tag = m.tag_or_name().to_string();
        let md5 = m.source.md5.as_deref().unwrap_or("");
        let base = mod_folder_name(m);
        let mut folder = base.clone();
        if !suffix.is_empty() {
            if let Some(existing) = external.get(&folder.to_lowercase()) {
                if *existing != md5 {
                    folder = with_suffix(&base, suffix);
                }
            }
        }
        if used.contains(&folder.to_lowercase()) {
            folder = with_suffix(&base, char_prefix(&tag, 6));
        }
        used.insert(folder.to_lowercase());
        result.insert(tag, folder);
    }
    result
}

/// MO2 separator folder name for a collection install phase (phase 666 = optional mods).
pub fn separator_name(phase: i64) -> String {
    if phase == 666 {
        "Optional_separator".into()
    } else {
        format!("Phase {phase}_separator")
    }
}

/// MO2 separator folder name for a whole add-on collection layer.
pub fn layer_separator_name(collection_name: &str, slug: &str) -> String {
    let src = if !collection_name.is_empty() {
        collection_name
    } else if !slug.is_empty() {
        slug
    } else {
        "Collection"
    };
    let label = sanitize_folder_name(src);
    if label.to_lowercase().ends_with(SEP_SUFFIX) {
        return label;
    }
    sanitize_folder_name(&format!("{label}{SEP_SUFFIX}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str, tag: &str, md5: &str) -> Mod {
        serde_json::from_value(serde_json::json!({
            "name": name, "source": {"type": "nexus", "tag": tag, "md5": md5}
        }))
        .unwrap()
    }

    #[test]
    fn sanitize_basics() {
        assert_eq!(sanitize_folder_name("  a   b  "), "a b");
        assert_eq!(sanitize_folder_name("a<b>:c."), "abc");
        assert_eq!(sanitize_folder_name(""), "unnamed_mod");
        assert_eq!(sanitize_folder_name("con"), "con_mod");
        assert_eq!(sanitize_folder_name("COM1"), "COM1_mod");
        let long = "x".repeat(200);
        let out = sanitize_folder_name(&long);
        assert!(out.chars().count() <= MAX_FOLDER_NAME);
        assert!(out.contains(" ~"));
    }

    #[test]
    fn duplicates_get_tag_suffix() {
        let mods = vec![m("Same", "abcdef123", "1"), m("Same", "zzzzzz999", "2")];
        let names = assign_folder_names(&mods, None, "");
        assert_eq!(names["abcdef123"], "Same");
        assert_eq!(names["zzzzzz999"], "Same ~zzzzzz");
    }

    #[test]
    fn layer_collision() {
        let mods = vec![m("Shared", "t1", "md5a"), m("Other", "t2", "md5b")];
        let mut taken = HashMap::new();
        taken.insert("shared".to_string(), "md5a".to_string());
        taken.insert("Other".to_string(), "different".to_string());
        let names = assign_folder_names(&mods, Some(&taken), "slug");
        assert_eq!(names["t1"], "Shared");
        assert_eq!(names["t2"], "Other ~slug");
    }

    #[test]
    fn separators() {
        assert_eq!(separator_name(666), "Optional_separator");
        assert_eq!(separator_name(2), "Phase 2_separator");
        assert_eq!(layer_separator_name("My Coll", ""), "My Coll_separator");
        assert_eq!(layer_separator_name("X_separator", ""), "X_separator");
    }

    #[test]
    fn sanitize_matches_python_cases() {
        assert_eq!(sanitize_folder_name("A<B>C:D\"E/F\\G|H?I*J"), "ABCDEFGHIJ");
        assert_eq!(sanitize_folder_name("Trailing Dots...   "), "Trailing Dots");
        assert_eq!(sanitize_folder_name("LPT1"), "LPT1_mod");
        assert_eq!(sanitize_folder_name("///"), "unnamed_mod");
        let long = "A".repeat(100);
        assert_eq!(sanitize_folder_name(&long), format!("{} ~7a4a9a", "A".repeat(72)));
        // A run of dots straddles the truncation cut, so the truncated head is trimmed too.
        let dotted = format!("{}{}{}", "A".repeat(70), ".".repeat(5), "B".repeat(30));
        assert_eq!(sanitize_folder_name(&dotted), format!("{} ~50e468", "A".repeat(70)));
    }

    #[test]
    fn three_way_duplicate_stays_unique() {
        let mods = vec![m("Trip Mod", "aaa", "1"), m("Trip Mod", "bbb", "2"), m("Trip Mod", "ccc", "3")];
        let names = assign_folder_names(&mods, None, "");
        assert_eq!(names["aaa"], "Trip Mod");
        assert_eq!(names["bbb"], "Trip Mod ~bbb");
        assert_eq!(names["ccc"], "Trip Mod ~ccc");
    }
}
