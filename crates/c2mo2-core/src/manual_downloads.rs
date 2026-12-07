//! Mods the curator links to on another site instead of Nexus Mods (`browse` and
//! `manual` sources, such as a GitHub release page).
//!
//! Nothing can fetch these unattended: the user downloads the file in a browser. This
//! module finds that file in the downloads folder, a `--manual-dir` folder or the user's
//! own Downloads folder, asks the user through the [`Reporter`] when it is not there yet,
//! checks it against the curator's md5 and links it into the downloads folder, where the
//! rest of the pipeline treats it like any other archive.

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
        }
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
    /// candidate. Without an md5 a file counts when its name matches the curator's
    /// archive name and its size matches too, if known.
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
                        let is_archive = Path::new(&file_name)
                            .extension()
                            .is_some_and(|e| ARCHIVE_EXTENSIONS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str()));
                        let candidate = size_matches.unwrap_or(name_matches || (thorough && is_archive));
                        if candidate && self.md5(&path).is_ok_and(|h| h.eq_ignore_ascii_case(expected)) {
                            return Some(path);
                        }
                    }
                    None => {
                        if name_matches && size_matches.unwrap_or(true) {
                            return Some(path);
                        }
                    }
                }
            }
        }
        None
    }

    /// Check a file the user picked. Returns its md5, or why it is refused.
    pub fn verify(&self, req: &ManualDownload, path: &Path) -> Result<String, String> {
        let meta = fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a file", path.display()));
        }
        let actual = self.md5(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if let Some(expected) = &req.md5 {
            if !expected.eq_ignore_ascii_case(&actual) {
                return Err(format!(
                    "{} is not the file the collection was built with (md5 {actual}, expected {expected}). \
                     Download the exact file from the link, not a newer or older release.",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
        } else if let Some(size) = req.size.filter(|s| *s != meta.len()) {
            return Err(format!(
                "{} is {} bytes; the collection's file is {size} bytes. Download the exact file from the link.",
                path.file_name().unwrap_or_default().to_string_lossy(),
                meta.len()
            ));
        }
        Ok(actual)
    }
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
/// user, and verified either way. A skipped or unanswerable mod comes back with status
/// [`DownloadStatus::Manual`].
pub fn obtain(m: &Mod, mut req: ManualDownload, downloads: &Path, game_name: &str, finder: &Finder, rep: &dyn Reporter) -> Result<DownloadEntry, Cancelled> {
    let mut entry = DownloadEntry::for_mod(m);
    entry.url = req.url.clone();
    let mut offered = finder.find(&req);
    tracing::info!(
        mod_name = %req.label(),
        url = ?req.url.as_deref().map(crate::logging::redact_url),
        file = ?req.file_name,
        md5 = ?req.md5,
        size = ?req.size,
        searched = ?finder.dirs(),
        found = ?offered,
        "manual download needed"
    );
    loop {
        if rep.cancelled() {
            return Err(Cancelled);
        }
        let path = match offered.take() {
            Some(p) => p,
            None => match rep.manual_download(&req, &|| finder.find(&req)) {
                ManualAnswer::File(p) => p,
                ManualAnswer::Rescan => {
                    offered = finder.find(&req);
                    if offered.is_none() {
                        req.problem = Some("The file is not in the searched folders yet.".into());
                    }
                    continue;
                }
                ManualAnswer::Skip => {
                    tracing::warn!(mod_name = %req.label(), "manual download skipped by the user");
                    entry.status = DownloadStatus::Manual;
                    entry.user_skipped = true;
                    entry.error = Some(format!("manual download skipped; get it from {}", req.source_hint()));
                    return Ok(entry);
                }
                ManualAnswer::NotAsked => {
                    tracing::warn!(mod_name = %req.label(), "manual download not found and nobody could be asked");
                    entry.status = DownloadStatus::Manual;
                    entry.error = Some(format!(
                        "manual download not provided; get it from {} and put it in {} (or pass --manual-dir), then run again",
                        req.source_hint(),
                        downloads.display()
                    ));
                    return Ok(entry);
                }
                ManualAnswer::Cancel => {
                    tracing::warn!(mod_name = %req.label(), "run cancelled at the manual download prompt");
                    return Err(Cancelled);
                }
            },
        };
        let md5 = match finder.verify(&req, &path) {
            Ok(h) => h,
            Err(why) => {
                tracing::warn!(mod_name = %req.label(), path = %path.display(), "manual download rejected: {why}");
                req.problem = Some(why);
                continue;
            }
        };
        rep.log(&format!("{}: using {}", req.label(), path.display()));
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
        entry.file_name = dest.file_name().map(|n| n.to_string_lossy().into_owned());
        entry.path = Some(dest.to_string_lossy().into_owned());
        entry.size = fs::metadata(&dest).ok().map(|m| m.len());
        let _ = write_meta(
            &meta_path(&dest),
            &MetaFields {
                game_name,
                mod_id: 0,
                file_id: 0,
                name: &m.name,
                mod_name: &m.name,
                version: &m.version,
                file_category: "",
                direct_url: req.url.as_deref(),
                repository: "",
            },
        );
        return Ok(entry);
    }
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
        assert!(asked[1].problem.as_deref().unwrap_or("").contains("not the file"));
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
