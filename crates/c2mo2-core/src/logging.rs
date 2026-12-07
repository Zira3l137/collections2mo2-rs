//! Verbose file logging for the CLI and the GUI.
//!
//! The terminal and the GUI's log panel show a summary; the log file has the whole story:
//! every stage, every failed archive with the reason the server or 7-Zip gave, every HTTP
//! error with its status and response, and any panic with a backtrace. It lives beside
//! the executable (`c2mo2.log`, `c2mo2-gui.log`), or in the data folder when the
//! executable's folder is not writable. The previous few runs' logs are kept as
//! `<name>.1.log` ... `<name>.4.log`.
//!
//! * `C2MO2_LOG` overrides the filter, in `tracing`'s `EnvFilter` syntax
//!   (`C2MO2_LOG=trace` logs per-chunk download progress too).
//! * `C2MO2_LOG_DIR` puts the file in another folder.
//!
//! Nothing secret is logged: the Nexus API key travels in a header that is never
//! recorded, and signed download URLs are logged without their query string.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::EnvFilter;

/// Logs kept per program: the current one plus this many older ones.
const KEEP_OLD: usize = 4;

/// Our crates at `debug`; everything else at `info`, minus the GPU stack's chatter.
const DEFAULT_FILTER: &str = "info,c2mo2_core=debug,c2mo2_gui=debug,c2mo2=debug,wgpu_core=warn,wgpu_hal=warn,naga=warn,cosmic_text=warn";

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// The log file this process writes, once [`init`] has run.
pub fn path() -> Option<&'static Path> {
    LOG_PATH.get().map(PathBuf::as_path)
}

/// Local wall-clock time with milliseconds.
struct LocalTime;

impl FormatTime for LocalTime {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"))
    }
}

/// Folders to try, in order: `C2MO2_LOG_DIR`, the executable's folder, the data folder.
fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("C2MO2_LOG_DIR").filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        dirs.push(d);
    }
    dirs.push(crate::api::default_data_dir().join("logs"));
    dirs.push(std::env::temp_dir().join("collections2mo2"));
    dirs
}

fn numbered(dir: &Path, name: &str, n: usize) -> PathBuf {
    if n == 0 {
        dir.join(format!("{name}.log"))
    } else {
        dir.join(format!("{name}.{n}.log"))
    }
}

/// Shift `name.log` to `name.1.log` and so on, dropping the oldest, then open a fresh
/// `name.log`.
fn open_rotated(dir: &Path, name: &str) -> std::io::Result<(PathBuf, File)> {
    fs::create_dir_all(dir)?;
    let current = numbered(dir, name, 0);
    // Fail before touching the old logs if the folder is not writable.
    let probe = dir.join(format!(".{name}.write-test"));
    File::create(&probe)?;
    let _ = fs::remove_file(&probe);
    for n in (0..KEEP_OLD).rev() {
        let from = numbered(dir, name, n);
        if from.exists() {
            let _ = fs::rename(&from, numbered(dir, name, n + 1));
        }
    }
    let file = File::create(&current)?;
    Ok((current, file))
}

/// Start logging to `<name>.log`. Returns the file's path, or `None` when no folder was
/// writable (the program carries on without a log). Call once, first thing in `main`.
pub fn init(name: &str) -> Option<PathBuf> {
    let (path, file) = candidate_dirs().into_iter().find_map(|d| open_rotated(&d, name).ok())?;
    let filter = EnvFilter::try_from_env("C2MO2_LOG").unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    // A plain locked file, written as each event happens: release builds abort on panic,
    // and a buffered writer would lose exactly the lines that explain it.
    let installed = tracing_subscriber::fmt()
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .with_timer(LocalTime)
        .with_thread_names(true)
        .with_target(true)
        .with_file(true)
        .with_line_number(true)
        .with_env_filter(filter)
        .try_init()
        .is_ok();
    if !installed {
        return None;
    }
    let _ = LOG_PATH.set(path.clone());
    install_panic_hook();
    tracing::info!(
        version = crate::VERSION,
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        exe = %std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
        cwd = %std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
        args = ?std::env::args().skip(1).collect::<Vec<_>>(),
        log = %path.display(),
        "{name} started"
    );
    Some(path)
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let thread = std::thread::current();
        tracing::error!(thread = thread.name().unwrap_or("unnamed"), "panic: {info}\n{backtrace}");
        previous(info);
    }));
}

/// `url` without its query string and fragment. Signed CDN links carry a token, an expiry
/// and the user id there; none of it belongs in a log or an error message.
pub fn redact_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            let had_query = u.query().is_some();
            u.set_query(None);
            u.set_fragment(None);
            let mut s = u.to_string();
            if had_query {
                s.push_str("?...");
            }
            s
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or("").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn signed_urls_lose_their_query() {
        assert_eq!(
            redact_url("https://cf-files.nexusmods.com/cdn/1704/1/a.7z?md5=abc&expires=1&user_id=42"),
            "https://cf-files.nexusmods.com/cdn/1704/1/a.7z?..."
        );
        assert_eq!(redact_url("https://api.nexusmods.com/v1/games.json"), "https://api.nexusmods.com/v1/games.json");
        assert_eq!(redact_url("not a url?token=1"), "not a url");
    }

    #[test]
    fn logs_rotate_and_keep_a_few_old_ones() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..(KEEP_OLD + 3) {
            let (p, mut f) = open_rotated(tmp.path(), "c2mo2").unwrap();
            writeln!(f, "run {i}").unwrap();
            assert_eq!(p, tmp.path().join("c2mo2.log"));
        }
        let newest = fs::read_to_string(tmp.path().join("c2mo2.log")).unwrap();
        assert_eq!(newest.trim(), format!("run {}", KEEP_OLD + 2));
        assert!(numbered(tmp.path(), "c2mo2", KEEP_OLD).exists());
        assert!(!numbered(tmp.path(), "c2mo2", KEEP_OLD + 1).exists());
    }
}
