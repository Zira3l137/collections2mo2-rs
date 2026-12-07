//! Mods the curator links to on another site instead of Nexus Mods (`browse` and
//! `manual` sources, such as a GitHub release page).
//!
//! Nothing can fetch these unattended: the user downloads the file in a browser. This
//! module finds that file in the downloads folder, a `--manual-dir` folder or the user's
//! own Downloads folder, asks the user through the [`Reporter`] when it is not there yet,
//! checks it against the curator's md5 and links it into the downloads folder, where the
//! rest of the pipeline treats it like any other archive.
//!
//! The same path catches a Nexus file the API would not serve (a 404 for a hidden or
//! moved file, a missing Premium download link): the user can fetch it from the files
//! page and the run picks it up. A file that cannot be verified, because its md5
//! differs or the collection gives none, is shown to the user, who can use it anyway.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use parking_lot::Mutex;

use crate::downloader::{meta_path, write_meta, DownloadEntry, DownloadStatus, MetaFields};
use crate::manifest::Mod;
use crate::reporter::Reporter;
use crate::util::{link_or_copy, md5_file};

/// Source types whose file the user has to download by hand.
pub const MANUAL_SOURCE_TYPES: [&str; 2] = ["browse", "manual"];

/// Extensions the install stage can open, used to tell an archive name in a URL from a
/// page name.
const ARCHIVE_EXTENSIONS: [&str; 4] = ["7z", "zip", "rar", "fomod"];

/// Files a browser leaves while a download is still running, and this tool's own
/// leftovers: never a finished archive.
const INCOMPLETE_SUFFIXES: [&str; 7] = [".part", ".crdownload", ".download", ".tmp", ".partial", ".meta", ".md5mismatch"];

pub fn is_manual(kind: &str) -> bool {
    MANUAL_SOURCE_TYPES.contains(&kind)
}

/// One mod the user is asked to fetch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ManualDownload {
    pub name: String,
    pub version: String,
    /// Where the curator says to get it.
    pub url: Option<String>,
    /// The curator's note, if any.
    pub instructions: String,
    /// The archive name the curator installed from, when the manifest records it.
    pub file_name: Option<String>,
    pub md5: Option<String>,
    pub size: Option<u64>,
    /// 1-based position among this run's manual downloads, and their count.
    pub position: usize,
    pub count: usize,
    /// Folders searched for the file without asking.
    pub searched: Vec<PathBuf>,
    /// Why the file offered last was refused, or why a rescan found nothing.
    pub problem: Option<String>,
    /// Set when this is a Nexus file the API would not serve, rather than a mod the
    /// curator links to elsewhere.
    pub nexus: Option<NexusFile>,
    /// A file that looks like this download but could not be verified; the user may
    /// use it anyway ([`ManualAnswer::UseAnyway`]).
    pub unverified: Option<Unverified>,
    /// A file the user accepted without verification on an earlier run, with its md5:
    /// used again without asking while it is unchanged.
    pub accepted: Option<(PathBuf, String)>,
}

/// The Nexus file behind a [`ManualDownload`] that the API would not serve.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NexusFile {
    pub domain: String,
    pub mod_id: i64,
    pub file_id: i64,
    /// The game name for the archive's `.meta` (`SkyrimSE`, or `site` for tools).
    pub meta_game: String,
    /// What the API answered.
    pub error: String,
}

/// A candidate file and why it could not be verified.
#[derive(Debug, Clone, PartialEq)]
pub struct Unverified {
    pub path: PathBuf,
    pub why: String,
}

/// The files tab of a mod page on Nexus Mods, scrolled to one file.
pub fn nexus_file_page(domain: &str, mod_id: i64, file_id: i64) -> String {
    format!("https://www.nexusmods.com/{domain}/mods/{mod_id}?tab=files&file_id={file_id}")
}

impl ManualDownload {
    /// The request for `m`; `position` and `count` say where it stands among this run's
    /// manual downloads.
    pub fn for_mod(m: &Mod, position: usize, count: usize, searched: Vec<PathBuf>) -> Self {
        let url = m.source.url.clone().filter(|u| !u.trim().is_empty());
        let instructions = m
            .source
            .instructions
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| m.instructions.clone())
            .trim()
            .to_string();
        let file_name = m
            .source
            .logical_filename
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| url.as_deref().and_then(archive_name_in_url));
        Self {
            name: if m.name.is_empty() { m.tag_or_name().to_string() } else { m.name.clone() },
            version: m.version.clone(),
            url,
            instructions,
            file_name,
            md5: m.source.md5.clone().filter(|s| !s.trim().is_empty()),
            size: m.source.file_size.and_then(|s| u64::try_from(s).ok()).filter(|s| *s > 0),
            position,
            count,
            searched,
            problem: None,
            nexus: None,
            unverified: None,
            accepted: None,
        }
    }

    /// The request for a Nexus file the API would not serve: the user downloads it from
    /// the mod's files page instead.
    pub fn for_nexus_failure(m: &Mod, nexus: NexusFile, position: usize, count: usize, searched: Vec<PathBuf>) -> Self {
        let mut req = Self::for_mod(m, position, count, searched);
        req.url = Some(nexus_file_page(&nexus.domain, nexus.mod_id, nexus.file_id));
        req.nexus = Some(nexus);
        req
    }

    /// `name (version)`, for prompts and logs.
    pub fn label(&self) -> String {
        if self.version.is_empty() {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.version)
        }
    }

    /// Where to get it, for a prompt or a skip reason.
    pub fn source_hint(&self) -> String {
        match &self.url {
            Some(u) => u.clone(),
            None => "the collection's page on Nexus Mods (no link given)".into(),
        }
    }
}

/// The user's answer to a [`ManualDownload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualAnswer {
    /// Use this file.
    File(PathBuf),
    /// Look in the searched folders again.
    Rescan,
    /// Go on without this mod.
    Skip,
    /// Stop the whole run.
    Cancel,
    /// Nobody can be asked (no terminal, no window); the mod is left out and the run
    /// treats it as an archive that could not be downloaded.
    NotAsked,
    /// Use this file although it could not be verified ([`ManualDownload::unverified`]).
    UseAnyway(PathBuf),
}

/// The run stopped because the user cancelled at a manual-download prompt.
#[derive(Debug)]
pub struct Cancelled;

/// The last path segment of `url` when it names an archive (`.../Mod-1.2.7z`).
fn archive_name_in_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let last = parsed.path_segments()?.rfind(|s| !s.is_empty())?;
    let name = percent_encoding::percent_decode_str(last).decode_utf8_lossy().into_owned();
    let ext = Path::new(&name).extension()?.to_string_lossy().to_ascii_lowercase();
    ARCHIVE_EXTENSIONS.contains(&ext.as_str()).then_some(name)
}

fn is_archive_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|e| ARCHIVE_EXTENSIONS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str()))
}

/// Whether `name` follows the Nexus download naming, `<name>-<mod id>-<version>...`.
fn has_nexus_mod_id(name: &str, mod_id: i64) -> bool {
    name.contains(&format!("-{mod_id}-")) || name.contains(&format!(" {mod_id} "))
}

fn looks_incomplete(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    INCOMPLETE_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

/// Finds a manual download in a fixed list of folders. Hashes are cached by path, size
/// and modification time, so waiting on a prompt and rescanning every second or two
/// does not hash the same file over and over.
pub struct Finder {
    dirs: Vec<PathBuf>,
    /// The folder the user named for these files (`--manual-dir`): every archive in it
    /// may be hashed, even when nothing but the md5 is known.
    thorough: Option<PathBuf>,
    hashes: Mutex<HashMap<FileStamp, String>>,
}

/// A file as it was when hashed: path, size and modification time.
type FileStamp = (PathBuf, u64, Option<SystemTime>);

impl Finder {
    /// Search `downloads` (the instance's archive store), then `extra` (`--manual-dir`),
    /// then the user's Downloads folder.
    pub fn new(downloads: &Path, extra: Option<&Path>) -> Self {
        let mut f = Self::with_dirs(
            [Some(downloads.to_path_buf()), extra.map(Path::to_path_buf), dirs::download_dir()]
                .into_iter()
                .flatten(),
        );
        f.thorough = extra.map(|d| std::path::absolute(d).unwrap_or_else(|_| d.to_path_buf()));
        f
    }

    pub fn with_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut out: Vec<PathBuf> = Vec::new();
        for d in dirs {
            let d = std::path::absolute(&d).unwrap_or(d);
            if !out.contains(&d) {
                out.push(d);
            }
        }
        Self {
            dirs: out,
            thorough: None,
            hashes: Mutex::new(HashMap::new()),
        }
    }

    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    /// MD5 of `path`, from the cache when the file has not changed.
    pub fn md5(&self, path: &Path) -> std::io::Result<String> {
        let meta = fs::metadata(path)?;
        let key = (path.to_path_buf(), meta.len(), meta.modified().ok());
        if let Some(h) = self.hashes.lock().get(&key) {
            return Ok(h.clone());
        }
        let h = md5_file(path)?;
        self.hashes.lock().insert(key, h.clone());
        Ok(h)
    }

    /// The first file in the searched folders (top level only) that is this download.
    ///
    /// With a known md5 only an exact match counts; files are hashed only when their
    /// size (or, if no size is known, their name) matches, so a large Downloads folder
    /// costs a directory listing. In the `--manual-dir` folder every archive is a
    /// candidate. Without an md5 a file counts when its name and size both match the
    /// curator's; a name alone is only a [`Finder::find_unverified`] candidate.
    pub fn find(&self, req: &ManualDownload) -> Option<PathBuf> {
        let want_name = req.file_name.as_deref();
        if req.md5.is_none() && want_name.is_none() {
            return None;
        }
        for dir in &self.dirs {
            let thorough = self.thorough.as_ref() == Some(dir);
            let Ok(read) = fs::read_dir(dir) else { continue };
            for entry in read.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let file_name = entry.file_name().to_string_lossy().into_owned();
                if looks_incomplete(&file_name) {
                    continue;
                }
                let name_matches = want_name.is_some_and(|w| w.eq_ignore_ascii_case(&file_name));
                let size_matches = req.size.map(|s| s == meta.len());
                let path = entry.path();
                match &req.md5 {
                    Some(expected) => {
                        let is_archive = is_archive_name(&file_name);
                        let candidate = size_matches.unwrap_or(name_matches || (thorough && is_archive));
                        if candidate && self.md5(&path).is_ok_and(|h| h.eq_ignore_ascii_case(expected)) {
                            return Some(path);
                        }
                    }
                    None => {
                        if name_matches && size_matches == Some(true) {
                            return Some(path);
                        }
                    }
                }
            }
        }
        None
    }

    /// A file in the searched folders that looks like this download but is not a
    /// verified match: its name is the curator's archive name or carries the Nexus mod
    /// id, or its size matches, but its md5 differs or there is none to compare.
    pub fn find_unverified(&self, req: &ManualDownload) -> Option<Unverified> {
        let want_name = req.file_name.as_deref();
        let mod_id = req.nexus.as_ref().map(|n| n.mod_id);
        for dir in &self.dirs {
            let Ok(read) = fs::read_dir(dir) else { continue };
            let mut names: Vec<_> = read.flatten().collect();
            names.sort_by_key(|e| e.file_name());
            for entry in names {
                let Ok(meta) = entry.metadata() else { continue };
                let file_name = entry.file_name().to_string_lossy().into_owned();
                if !meta.is_file() || looks_incomplete(&file_name) {
                    continue;
                }
                let name_matches = want_name.is_some_and(|w| w.eq_ignore_ascii_case(&file_name));
                let id_matches = mod_id.is_some_and(|id| is_archive_name(&file_name) && has_nexus_mod_id(&file_name, id));
                let size_matches = req.size.is_some_and(|s| s == meta.len()) && is_archive_name(&file_name);
                if !(name_matches || id_matches || size_matches) {
                    continue;
                }
                let path = entry.path();
                match self.verify(req, &path) {
                    Ok(_) if req.md5.is_some() || req.size.is_some() => continue, // `find` would have taken it
                    Ok(_) => {
                        return Some(Unverified {
                            path,
                            why: "the collection gives no md5 or size to check it against".into(),
                        })
                    }
                    Err(r) if r.overridable => return Some(Unverified { path, why: r.why }),
                    Err(_) => continue,
                }
            }
        }
        None
    }

    /// Check a file the user picked. Returns its md5, or why it is refused.
    pub fn verify(&self, req: &ManualDownload, path: &Path) -> Result<String, Rejection> {
        let unreadable = |why: String| Rejection { why, overridable: false };
        let meta = fs::metadata(path).map_err(|e| unreadable(format!("cannot read {}: {e}", path.display())))?;
        if !meta.is_file() {
            return Err(unreadable(format!("{} is not a file", path.display())));
        }
        let actual = self.md5(path).map_err(|e| unreadable(format!("cannot read {}: {e}", path.display())))?;
        let shown = path.file_name().unwrap_or_default().to_string_lossy();
        if let Some(expected) = &req.md5 {
            if !expected.eq_ignore_ascii_case(&actual) {
                return Err(Rejection {
                    why: format!(
                        "{shown} is not the file the collection was built with (md5 {actual}, expected {expected}); \
                         it may be a newer or older release."
                    ),
                    overridable: true,
                });
            }
        } else if let Some(size) = req.size.filter(|s| *s != meta.len()) {
            return Err(Rejection {
                why: format!(
                    "{shown} is {} bytes; the collection's file is {size} bytes, so it may be a newer or older release.",
                    meta.len()
                ),
                overridable: true,
            });
        }
        Ok(actual)
    }
}

/// Why [`Finder::verify`] refused a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejection {
    pub why: String,
    /// A readable file that is not a verified match: the user may use it anyway.
    pub overridable: bool,
}

/// Where the archive goes in `downloads`: its own name, unless another archive already
/// has that name (then the md5 is added to it).
fn destination(downloads: &Path, src: &Path, md5: &str, finder: &Finder) -> PathBuf {
    let name = src.file_name().unwrap_or_default();
    let dest = downloads.join(name);
    let taken = dest.is_file() && !same_file(&dest, src) && finder.md5(&dest).map_or(true, |h| !h.eq_ignore_ascii_case(md5));
    if !taken {
        return dest;
    }
    let p = Path::new(name);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let short = &md5[..md5.len().min(8)];
    match p.extension() {
        Some(ext) => downloads.join(format!("{stem}.{short}.{}", ext.to_string_lossy())),
        None => downloads.join(format!("{stem}.{short}")),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Get one manual download into `downloads`: found without asking, or picked by the
/// user, and verified either way unless the user chose to use an unverified file. A
/// skipped manual mod comes back with status [`DownloadStatus::Manual`]; an unanswered
/// one with [`DownloadStatus::Manual`], or [`DownloadStatus::Error`] for a Nexus file.
pub fn obtain(m: &Mod, mut req: ManualDownload, downloads: &Path, game_name: &str, finder: &Finder, rep: &dyn Reporter) -> Result<DownloadEntry, Cancelled> {
    let mut entry = DownloadEntry::for_mod(m);
    entry.url = req.url.clone();
    if let Some(n) = &req.nexus {
        entry.mod_id = Some(n.mod_id);
        entry.file_id = Some(n.file_id);
    }
    let mut offered = finder.find(&req).map(|p| (p, None));
    if offered.is_none() {
        offered = previously_accepted(&req, finder);
    }
    if offered.is_none() {
        req.unverified = finder.find_unverified(&req);
    }
    tracing::info!(
        mod_name = %req.label(),
        url = ?req.url.as_deref().map(crate::logging::redact_url),
        file = ?req.file_name,
        md5 = ?req.md5,
        size = ?req.size,
        nexus_error = ?req.nexus.as_ref().map(|n| n.error.as_str()),
        searched = ?finder.dirs(),
        found = ?offered.as_ref().map(|(p, _)| p),
        unverified = ?req.unverified,
        "manual download needed"
    );
    loop {
        if rep.cancelled() {
            return Err(Cancelled);
        }
        let (path, accepted_why) = match offered.take() {
            Some(found) => found,
            None => match rep.manual_download(&req, &|| finder.find(&req)) {
                ManualAnswer::File(p) => (p, None),
                ManualAnswer::UseAnyway(p) => {
                    let why = req
                        .unverified
                        .as_ref()
                        .filter(|u| u.path == p)
                        .map(|u| u.why.clone())
                        .unwrap_or_else(|| "used without verification".into());
                    (p, Some(why))
                }
                ManualAnswer::Rescan => {
                    offered = finder.find(&req).map(|p| (p, None));
                    if offered.is_none() {
                        req.unverified = finder.find_unverified(&req);
                        req.problem = req.unverified.is_none().then(|| "The file is not in the searched folders yet.".into());
                    }
                    continue;
                }
                ManualAnswer::Skip => {
                    tracing::warn!(mod_name = %req.label(), "manual download skipped by the user");
                    entry.status = DownloadStatus::Manual;
                    entry.user_skipped = true;
                    entry.error = Some(match &req.nexus {
                        Some(n) => format!("{}; skipped when asked to download it from {}", n.error, req.source_hint()),
                        None => format!("manual download skipped; get it from {}", req.source_hint()),
                    });
                    return Ok(entry);
                }
                ManualAnswer::NotAsked => {
                    tracing::warn!(mod_name = %req.label(), "manual download not found and nobody could be asked");
                    let hint = format!(
                        "get it from {} and put it in {} (or pass --manual-dir), then run again",
                        req.source_hint(),
                        downloads.display()
                    );
                    match &req.nexus {
                        Some(n) => {
                            entry.status = DownloadStatus::Error;
                            entry.error = Some(format!("{}; {hint}", n.error));
                        }
                        None => {
                            entry.status = DownloadStatus::Manual;
                            entry.error = Some(format!("manual download not provided; {hint}"));
                        }
                    }
                    return Ok(entry);
                }
                ManualAnswer::Cancel => {
                    tracing::warn!(mod_name = %req.label(), "run cancelled at the manual download prompt");
                    return Err(Cancelled);
                }
            },
        };
        let checked = match &accepted_why {
            Some(_) => finder.md5(&path).map_err(|e| Rejection {
                why: format!("cannot read {}: {e}", path.display()),
                overridable: false,
            }),
            None => finder.verify(&req, &path),
        };
        let md5 = match checked {
            Ok(h) => h,
            Err(r) => {
                tracing::warn!(mod_name = %req.label(), path = %path.display(), "manual download rejected: {}", r.why);
                if r.overridable {
                    req.problem = None;
                    req.unverified = Some(Unverified { path, why: r.why });
                } else {
                    req.problem = Some(r.why);
                }
                continue;
            }
        };
        let unverified =
            accepted_why.or_else(|| (req.md5.is_none() && req.size.is_none()).then(|| "the collection gives no md5 or size to check it against".to_string()));
        match &unverified {
            Some(why) => {
                tracing::warn!(mod_name = %req.label(), path = %path.display(), md5 = %md5, "using a file that could not be verified: {why}");
                rep.warn(&format!("{}: using {} without verification ({why})", req.label(), path.display()));
            }
            None => rep.log(&format!("{}: using {}", req.label(), path.display())),
        }
        let dest = destination(downloads, &path, &md5, finder);
        let already = same_file(&dest, &path);
        if !already {
            if let Err(e) = link_or_copy(&path, &dest) {
                tracing::error!(mod_name = %req.label(), from = %path.display(), to = %dest.display(), "could not copy manual download: {e}");
                req.problem = Some(format!("could not copy {} into {}: {e}", path.display(), downloads.display()));
                continue;
            }
        }
        entry.status = if already { DownloadStatus::Skipped } else { DownloadStatus::Ok };
        entry.md5 = Some(md5);
        entry.unverified = unverified;
        entry.file_name = dest.file_name().map(|n| n.to_string_lossy().into_owned());
        entry.path = Some(dest.to_string_lossy().into_owned());
        entry.size = fs::metadata(&dest).ok().map(|m| m.len());
        let (meta_game, mod_id, file_id, direct_url, repository) = match &req.nexus {
            Some(n) => (n.meta_game.as_str(), n.mod_id, n.file_id, None, "Nexus"),
            None => (game_name, 0, 0, req.url.as_deref(), ""),
        };
        let _ = write_meta(
            &meta_path(&dest),
            &MetaFields {
                game_name: meta_game,
                mod_id,
                file_id,
                name: &m.name,
                mod_name: &m.name,
                version: &m.version,
                file_category: "",
                direct_url,
                repository,
            },
        );
        return Ok(entry);
    }
}

/// The file the user accepted without verification on an earlier run, if it is still
/// there and unchanged.
fn previously_accepted(req: &ManualDownload, finder: &Finder) -> Option<(PathBuf, Option<String>)> {
    let (path, md5) = req.accepted.as_ref()?;
    let same = finder.md5(path).is_ok_and(|h| h.eq_ignore_ascii_case(md5));
    same.then(|| (path.clone(), Some("accepted without verification on an earlier run".to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporter::NullReporter;

    fn manual_mod(json: serde_json::Value) -> Mod {
        serde_json::from_value(json).unwrap()
    }

    /// Answers prompts from a script and records what it was asked.
    struct Scripted {
        answers: Mutex<Vec<ManualAnswer>>,
        asked: Mutex<Vec<ManualDownload>>,
    }

    impl Scripted {
        fn new(mut answers: Vec<ManualAnswer>) -> Self {
            answers.reverse();
            Self {
                answers: Mutex::new(answers),
                asked: Mutex::new(vec![]),
            }
        }
    }

    impl Reporter for Scripted {
        fn stage(&self, _: &str, _: Option<usize>) {}
        fn progress(&self, _: usize, _: Option<usize>, _: &str, _: Option<crate::reporter::Bytes>) {}
        fn log(&self, _: &str) {}
        fn warn(&self, _: &str) {}
        fn done(&self, _: &str, _: &str) {}
        fn manual_download(&self, req: &ManualDownload, _: &dyn Fn() -> Option<PathBuf>) -> ManualAnswer {
            self.asked.lock().push(req.clone());
            self.answers.lock().pop().unwrap_or(ManualAnswer::Cancel)
        }
    }

    fn setup(content: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf, Mod) {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = tmp.path().join("downloads");
        let inbox = tmp.path().join("inbox");
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&inbox).unwrap();
        let md5 = hex::encode(<md5::Md5 as md5::Digest>::digest(content));
        let m = manual_mod(serde_json::json!({
            "name": "Modern Stagger Lock AE",
            "version": "1.0.0",
            "source": {
                "type": "browse",
                "url": "https://github.com/example/ModernStaggerLock/releases/tag/v1.07a",
                "md5": md5,
                "fileSize": content.len(),
                "logicalFilename": "ModernStaggerLock.7z"
            }
        }));
        (tmp, downloads, inbox, m)
    }

    #[test]
    fn archive_names_come_from_urls_only_when_they_are_archives() {
        assert_eq!(
            archive_name_in_url("https://github.com/a/b/releases/download/v0.22/Maxsu%20Block-v0.22.7z").as_deref(),
            Some("Maxsu Block-v0.22.7z")
        );
        assert_eq!(archive_name_in_url("https://github.com/a/b/releases/tag/v1.07a"), None);
    }

    #[test]
    fn a_file_already_in_the_folder_is_used_without_asking() {
        let (_tmp, downloads, inbox, m) = setup(b"stagger");
        fs::write(inbox.join("whatever-name.7z"), b"stagger").unwrap();
        let finder = Finder::with_dirs([downloads.clone(), inbox]);
        let req = ManualDownload::for_mod(&m, 1, 1, finder.dirs().to_vec());
        let rep = Scripted::new(vec![]);
        let e = obtain(&m, req, &downloads, "SkyrimSE", &finder, &rep).unwrap();
        assert_eq!(e.status, DownloadStatus::Ok);
        assert!(rep.asked.lock().is_empty());
        assert!(downloads.join("whatever-name.7z").is_file());
        assert!(downloads.join("whatever-name.7z.meta").is_file());
    }

    #[test]
    fn a_wrong_file_is_refused_and_the_user_asked_again() {
        let (_tmp, downloads, inbox, m) = setup(b"stagger");
        let wrong = inbox.join("ModernStaggerLock-newer.7z");
        let right = inbox.join("ModernStaggerLock-old.7z");
        fs::write(&wrong, b"something else").unwrap();
        let finder = Finder::with_dirs([downloads.clone()]);
        let req = ManualDownload::for_mod(&m, 1, 1, finder.dirs().to_vec());
        let rep = Scripted::new(vec![ManualAnswer::File(wrong), ManualAnswer::File(right.clone())]);
        fs::write(&right, b"stagger").unwrap();
        let e = obtain(&m, req, &downloads, "SkyrimSE", &finder, &rep).unwrap();
        assert_eq!(e.status, DownloadStatus::Ok);
        let asked = rep.asked.lock();
        assert_eq!(asked.len(), 2);
        let refused = asked[1].unverified.as_ref().expect("the wrong file is offered for use anyway");
        assert!(refused.why.contains("not the file"));
        assert!(e.unverified.is_none());
    }

    #[test]
    fn skipping_and_not_asking_are_told_apart() {
        let (_tmp, downloads, _inbox, m) = setup(b"stagger");
        let finder = Finder::with_dirs([downloads.clone()]);
        let req = ManualDownload::for_mod(&m, 1, 1, finder.dirs().to_vec());
        let skipped = obtain(&m, req.clone(), &downloads, "SkyrimSE", &finder, &Scripted::new(vec![ManualAnswer::Skip])).unwrap();
        assert_eq!(skipped.status, DownloadStatus::Manual);
        assert!(skipped.user_skipped);
        let unattended = obtain(&m, req.clone(), &downloads, "SkyrimSE", &finder, &NullReporter).unwrap();
        assert_eq!(unattended.status, DownloadStatus::Manual);
        assert!(!unattended.user_skipped);
        assert!(unattended.error.unwrap().contains("github.com"));
        assert!(obtain(&m, req, &downloads, "SkyrimSE", &finder, &Scripted::new(vec![ManualAnswer::Cancel])).is_err());
    }

    #[test]
    fn a_name_clash_with_another_archive_gets_a_new_name() {
        let (_tmp, downloads, inbox, m) = setup(b"stagger");
        fs::write(downloads.join("Mod.7z"), b"another mod").unwrap();
        let picked = inbox.join("Mod.7z");
        fs::write(&picked, b"stagger").unwrap();
        let finder = Finder::with_dirs([downloads.clone()]);
        let req = ManualDownload::for_mod(&m, 1, 1, finder.dirs().to_vec());
        let e = obtain(&m, req, &downloads, "SkyrimSE", &finder, &Scripted::new(vec![ManualAnswer::File(picked)])).unwrap();
        assert_eq!(e.status, DownloadStatus::Ok);
        assert_ne!(e.file_name.as_deref(), Some("Mod.7z"));
        assert_eq!(fs::read(downloads.join("Mod.7z")).unwrap(), b"another mod");
    }

    fn bethini() -> (Mod, NexusFile) {
        let m = manual_mod(serde_json::json!({
            "name": "Bethini Pie",
            "version": "4.0",
            "domainName": "site",
            "source": {
                "type": "nexus",
                "modId": 631,
                "fileId": 6848,
                "md5": "0123456789abcdef0123456789abcdef",
                "logicalFilename": "Bethini Pie"
            }
        }));
        let n = NexusFile {
            domain: "site".into(),
            mod_id: 631,
            file_id: 6848,
            meta_game: "site".into(),
            error: "file info failed: Nexus API: HTTP 404 Not Found from ...: No Mod Found: 631".into(),
        };
        (m, n)
    }

    #[test]
    fn a_nexus_file_found_by_its_mod_id_but_not_verified_is_offered_and_can_be_used_anyway() {
        let (_tmp, downloads, inbox, _) = setup(b"x");
        let (m, nexus) = bethini();
        let newer = inbox.join("Bethini Pie-631-4-17-1735000000.7z");
        fs::write(&newer, b"a newer release").unwrap();
        let finder = Finder::with_dirs([downloads.clone(), inbox]);
        let req = ManualDownload::for_nexus_failure(&m, nexus, 1, 1, finder.dirs().to_vec());
        assert_eq!(req.url.as_deref(), Some("https://www.nexusmods.com/site/mods/631?tab=files&file_id=6848"));
        let newer = std::path::absolute(newer).unwrap();
        let rep = Scripted::new(vec![ManualAnswer::UseAnyway(newer.clone())]);
        let e = obtain(&m, req, &downloads, "SkyrimSE", &finder, &rep).unwrap();

        let asked = rep.asked.lock();
        let offered = asked[0].unverified.as_ref().expect("the near match is offered");
        assert_eq!(offered.path, newer);
        assert!(offered.why.contains("not the file the collection was built with"));
        assert_eq!(e.status, DownloadStatus::Ok);
        assert!(e.unverified.is_some());
        assert_eq!((e.mod_id, e.file_id), (Some(631), Some(6848)));
        let meta = crate::wabbajack::read_meta(&downloads.join("Bethini Pie-631-4-17-1735000000.7z.meta"));
        assert_eq!(meta.get("gameName").map(String::as_str), Some("site"));
        assert_eq!(meta.get("modID").map(String::as_str), Some("631"));
        assert_eq!(meta.get("fileID").map(String::as_str), Some("6848"));
    }

    #[test]
    fn an_exact_nexus_file_in_the_downloads_folder_is_used_without_asking() {
        let (_tmp, downloads, _inbox, _) = setup(b"x");
        let (mut m, nexus) = bethini();
        m.source.md5 = Some(hex::encode(<md5::Md5 as md5::Digest>::digest(b"bethini")));
        m.source.file_size = Some(7);
        fs::write(downloads.join("Bethini Pie-631-4-0.7z"), b"bethini").unwrap();
        let finder = Finder::with_dirs([downloads.clone()]);
        let req = ManualDownload::for_nexus_failure(&m, nexus, 1, 1, finder.dirs().to_vec());
        let rep = Scripted::new(vec![]);
        let e = obtain(&m, req, &downloads, "SkyrimSE", &finder, &rep).unwrap();
        assert!(rep.asked.lock().is_empty());
        assert!(e.status.is_present());
        assert!(e.unverified.is_none());
    }

    #[test]
    fn a_nexus_file_nobody_was_asked_about_stays_an_error_with_a_way_out() {
        let (_tmp, downloads, _inbox, _) = setup(b"x");
        let (m, nexus) = bethini();
        let finder = Finder::with_dirs([downloads.clone()]);
        let req = ManualDownload::for_nexus_failure(&m, nexus.clone(), 1, 1, finder.dirs().to_vec());
        let e = obtain(&m, req.clone(), &downloads, "SkyrimSE", &finder, &NullReporter).unwrap();
        assert_eq!(e.status, DownloadStatus::Error);
        let err = e.error.unwrap();
        assert!(err.contains("No Mod Found") && err.contains("nexusmods.com/site/mods/631"));
        let skipped = obtain(&m, req, &downloads, "SkyrimSE", &finder, &Scripted::new(vec![ManualAnswer::Skip])).unwrap();
        assert_eq!(skipped.status, DownloadStatus::Manual);
        assert!(skipped.user_skipped);
    }

    #[test]
    fn a_name_match_without_md5_or_size_is_not_taken_silently() {
        let (_tmp, downloads, inbox, _) = setup(b"x");
        fs::write(inbox.join("Thing.7z"), b"x").unwrap();
        let m = manual_mod(serde_json::json!({"name": "Thing", "source": {"type": "browse", "logicalFilename": "Thing.7z"}}));
        let finder = Finder::with_dirs([inbox.clone()]);
        let req = ManualDownload::for_mod(&m, 1, 1, finder.dirs().to_vec());
        assert_eq!(finder.find(&req), None);
        let found = finder.find_unverified(&req).unwrap();
        assert!(found.why.contains("no md5"));
        let rep = Scripted::new(vec![ManualAnswer::Skip]);
        let e = obtain(&m, req, &downloads, "SkyrimSE", &finder, &rep).unwrap();
        assert!(e.user_skipped);
        assert!(rep.asked.lock()[0].unverified.is_some());
    }

    #[test]
    fn a_file_accepted_on_an_earlier_run_is_used_again_without_asking() {
        let (_tmp, downloads, _inbox, _) = setup(b"x");
        let (m, nexus) = bethini();
        let kept = downloads.join("Bethini Pie-631-4-17.7z");
        fs::write(&kept, b"a newer release").unwrap();
        let finder = Finder::with_dirs([downloads.clone()]);
        let mut req = ManualDownload::for_nexus_failure(&m, nexus, 1, 1, finder.dirs().to_vec());
        req.accepted = Some((kept.clone(), md5_file(&kept).unwrap()));
        let rep = Scripted::new(vec![]);
        let e = obtain(&m, req.clone(), &downloads, "SkyrimSE", &finder, &rep).unwrap();
        assert!(rep.asked.lock().is_empty());
        assert_eq!(e.status, DownloadStatus::Skipped);
        assert!(e.unverified.is_some());
        // Changed since: asked again.
        fs::write(&kept, b"something else again").unwrap();
        let rep = Scripted::new(vec![ManualAnswer::Skip]);
        obtain(&m, req, &downloads, "SkyrimSE", &finder, &rep).unwrap();
        assert_eq!(rep.asked.lock().len(), 1);
    }

    #[test]
    fn without_md5_or_name_nothing_is_guessed() {
        let (_tmp, downloads, inbox, _) = setup(b"x");
        fs::write(inbox.join("random.7z"), b"x").unwrap();
        let m = manual_mod(serde_json::json!({"name": "X", "source": {"type": "manual"}}));
        let finder = Finder::with_dirs([inbox]);
        let req = ManualDownload::for_mod(&m, 1, 1, finder.dirs().to_vec());
        assert_eq!(finder.find(&req), None);
        let _ = downloads;
    }
}

#[cfg(test)]
mod finder_tests {
    use super::*;

    #[test]
    fn with_only_an_md5_only_the_manual_dir_is_searched_thoroughly() {
        let tmp = tempfile::tempdir().unwrap();
        let (downloads, inbox) = (tmp.path().join("downloads"), tmp.path().join("inbox"));
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&inbox).unwrap();
        fs::write(downloads.join("a.7z"), b"stagger").unwrap();
        let req = ManualDownload {
            md5: Some(hex::encode(<md5::Md5 as md5::Digest>::digest(b"stagger"))),
            ..Default::default()
        };
        // Only in the archive store: not hashed blindly.
        assert_eq!(Finder::new(&downloads, Some(&inbox)).find(&req), None);
        fs::write(inbox.join("b.7z"), b"stagger").unwrap();
        assert_eq!(
            Finder::new(&downloads, Some(&inbox)).find(&req),
            Some(std::path::absolute(inbox.join("b.7z")).unwrap())
        );
    }
}
