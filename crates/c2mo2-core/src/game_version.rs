//! Compare the game version a collection was built against with the one on disk.
//!
//! The manifest's `info.gameVersions` (and GraphQL's `gameVersions { reference }`) name
//! the target runtime. The installed version is the main exe's `VS_FIXEDFILEINFO`
//! (what Explorer's Details tab shows and what SKSE checks), read by scanning the PE's
//! version resource directly -- no Windows API, so it works (and is tested) everywhere.
//!
//! **Advisory only**: a mismatch is a warning, never a failure, because the Stock Game
//! copy can be downgraded or patched after the build.

use std::fs;
use std::path::Path;

/// Leading numeric components that must agree (Steam and Nexus disagree on the fourth).
const SIGNIFICANT_COMPONENTS: usize = 3;
const VS_FFI_SIGNATURE: u32 = 0xFEEF_04BD;

/// Nexus domain -> MO2 short name lives in `downloader`; MO2 short -> display name here.
pub const MO2_GAME_DISPLAY_NAMES: [(&str, &str); 10] = [
    ("SkyrimSE", "Skyrim Special Edition"),
    ("Skyrim", "Skyrim"),
    ("SkyrimVR", "Skyrim VR"),
    ("Fallout4", "Fallout 4"),
    ("FalloutNV", "New Vegas"),
    ("Fallout3", "Fallout 3"),
    ("Oblivion", "Oblivion"),
    ("Starfield", "Starfield"),
    ("Enderal", "Enderal"),
    ("EnderalSE", "Enderal Special Edition"),
];

/// ModOrganizer.ini `gameName=` (display name) -> the game's main executable.
pub const GAME_MAIN_EXE: [(&str, &str); 6] = [
    ("Skyrim Special Edition", "SkyrimSE.exe"),
    ("Skyrim", "TESV.exe"),
    ("Skyrim VR", "SkyrimVR.exe"),
    ("Fallout 4", "Fallout4.exe"),
    ("New Vegas", "FalloutNV.exe"),
    ("Starfield", "Starfield.exe"),
];

pub fn display_name_for_short(short: &str) -> &str {
    MO2_GAME_DISPLAY_NAMES.iter().find(|(s, _)| *s == short).map(|(_, d)| *d).unwrap_or(short)
}

pub fn main_exe_for_display(display: &str) -> Option<&'static str> {
    GAME_MAIN_EXE.iter().find(|(d, _)| *d == display).map(|(_, e)| *e)
}

/// Domain, MO2 short name or display name -> display name.
pub fn display_game_name(game_name: Option<&str>) -> String {
    let Some(g) = game_name.filter(|g| !g.is_empty()) else {
        return "the game".into();
    };
    let lower = g.to_lowercase();
    let short = crate::downloader::MO2_GAME_NAMES
        .iter()
        .find(|(d, _)| *d == lower)
        .map(|(_, s)| *s)
        .unwrap_or(g);
    display_name_for_short(short).to_string()
}

pub fn main_exe_name(game_name: Option<&str>) -> Option<&'static str> {
    main_exe_for_display(&display_game_name(game_name))
}

/// `major.minor.build.private` from the exe's version resource, or `None`.
pub fn file_version(exe: &Path) -> Option<String> {
    let bytes = fs::read(exe).ok()?;
    version_from_pe_bytes(&bytes)
}

/// Find `VS_VERSION_INFO` (UTF-16LE) and read the `VS_FIXEDFILEINFO` that follows it.
pub fn version_from_pe_bytes(bytes: &[u8]) -> Option<String> {
    let key: Vec<u8> = "VS_VERSION_INFO".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let sig = VS_FFI_SIGNATURE.to_le_bytes();
    let mut from = 0;
    while let Some(pos) = find(&bytes[from..], &key) {
        let start = from + pos + key.len();
        // The signature sits after the key's terminator and DWORD padding: search a
        // small window rather than computing the alignment.
        let window_end = (start + 16).min(bytes.len());
        if let Some(off) = find(&bytes[start..window_end], &sig) {
            let base = start + off;
            if base + 16 <= bytes.len() {
                let rd = |o: usize| u32::from_le_bytes(bytes[base + o..base + o + 4].try_into().unwrap());
                let (ms, ls) = (rd(8), rd(12));
                return Some(format!("{}.{}.{}.{}", ms >> 16, ms & 0xFFFF, ls >> 16, ls & 0xFFFF));
            }
        }
        from = start;
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        i += hay[i..hay.len() - needle.len() + 1].iter().position(|b| *b == first)?;
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The version of the game installed at `game_path`, or `None` if it can't be read.
pub fn installed_game_version(game_path: Option<&Path>, game_name: Option<&str>) -> Option<String> {
    let exe = game_path?.join(main_exe_name(game_name)?);
    if !exe.is_file() {
        return None;
    }
    file_version(&exe)
}

fn numeric_parts(version: &str) -> Vec<u64> {
    let mut parts = Vec::new();
    for chunk in version.trim().split('.') {
        let digits: String = chunk.chars().take_while(|c| c.is_ascii_digit()).collect();
        match digits.parse() {
            Ok(n) => parts.push(n),
            Err(_) => break,
        }
    }
    parts
}

/// True when both versions agree on their first three numeric components.
pub fn versions_match(left: &str, right: &str) -> bool {
    let (l, r) = (numeric_parts(left), numeric_parts(right));
    if l.is_empty() || r.is_empty() {
        return false;
    }
    let depth = l.len().min(r.len()).min(SIGNIFICANT_COMPONENTS);
    l[..depth] == r[..depth]
}

/// `1.6.1170.0` -> `1.6.1170`.
pub fn short_version(version: &str) -> String {
    let parts = numeric_parts(version);
    if parts.is_empty() {
        return version.trim().to_string();
    }
    parts.iter().take(SIGNIFICANT_COMPONENTS).map(u64::to_string).collect::<Vec<_>>().join(".")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionStatus {
    Match,
    Mismatch,
    Unknown,
}

impl VersionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Mismatch => "mismatch",
            Self::Unknown => "unknown",
        }
    }
}

/// `(status, message)`, or `None` when the collection lists no versions.
pub fn compare_versions(wanted: &[String], installed: Option<&str>, game_name: Option<&str>, game_path: Option<&Path>) -> Option<(VersionStatus, String)> {
    let wanted: Vec<&String> = wanted.iter().filter(|v| !v.trim().is_empty()).collect();
    if wanted.is_empty() {
        return None;
    }
    let game = display_game_name(game_name);
    let targets = wanted.iter().map(|v| short_version(v)).collect::<Vec<_>>().join(", ");
    let place = game_path.map(|p| p.display().to_string()).unwrap_or_else(|| "your game folder".into());
    let Some(installed) = installed.filter(|s| !s.is_empty()) else {
        return Some((
            VersionStatus::Unknown,
            format!("Could not read the installed {game} version from {place}; this collection targets {targets}."),
        ));
    };
    if wanted.iter().any(|v| versions_match(v, installed)) {
        return Some((
            VersionStatus::Match,
            format!("Game version {} matches the collection.", short_version(installed)),
        ));
    }
    Some((
        VersionStatus::Mismatch,
        format!(
            "This collection targets {game} {targets}; the game at {place} is {}. SKSE and DLL mods are built \
             for an exact version and will not load until the Stock Game copy is the version the collection \
             expects (see the FAQ on game versions).",
            short_version(installed)
        ),
    ))
}

/// [`compare_versions`] against whatever is installed at `game_path`.
pub fn check_game_version(wanted: &[String], game_path: Option<&Path>, game_name: Option<&str>) -> Option<(VersionStatus, String)> {
    let installed = installed_game_version(game_path, game_name);
    compare_versions(wanted, installed.as_deref(), game_name, game_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching() {
        assert!(versions_match("1.6.1170.0", "1.6.1170"));
        assert!(!versions_match("1.6.640", "1.6.1170"));
        assert!(versions_match("1.6", "1.6.1170"));
        assert_eq!(short_version("1.6.1170.0"), "1.6.1170");
        assert_eq!(display_game_name(Some("skyrimspecialedition")), "Skyrim Special Edition");
        assert_eq!(main_exe_name(Some("SkyrimSE")), Some("SkyrimSE.exe"));
    }

    #[test]
    fn compare() {
        let w = vec!["1.6.1170.0".to_string()];
        assert_eq!(compare_versions(&w, Some("1.6.1170.0"), None, None).unwrap().0, VersionStatus::Match);
        assert_eq!(compare_versions(&w, Some("1.5.97.0"), None, None).unwrap().0, VersionStatus::Mismatch);
        assert_eq!(compare_versions(&w, None, None, None).unwrap().0, VersionStatus::Unknown);
        assert!(compare_versions(&[], None, None, None).is_none());
    }

    #[test]
    fn pe_resource_scan() {
        let mut blob = vec![0u8; 64];
        blob.extend("VS_VERSION_INFO".encode_utf16().flat_map(|u| u.to_le_bytes()));
        blob.extend([0, 0, 0, 0]);
        blob.extend(VS_FFI_SIGNATURE.to_le_bytes());
        blob.extend(0x0001_0000u32.to_le_bytes());
        blob.extend(((1u32 << 16) | 6).to_le_bytes());
        blob.extend((1170u32 << 16).to_le_bytes()); // build 1170, private 0
        blob.extend([0u8; 40]);
        assert_eq!(version_from_pe_bytes(&blob).as_deref(), Some("1.6.1170.0"));
    }
}
