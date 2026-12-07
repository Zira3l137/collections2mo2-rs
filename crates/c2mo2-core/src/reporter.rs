//! Progress reporting shared by every pipeline stage.
//!
//! Stages never print directly: they talk to a [`Reporter`], which the CLI renders to
//! the terminal and the GUI forwards over a channel. Every method takes `&self` and the
//! trait is `Send + Sync`, so parallel workers report straight from their own threads.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::manual_downloads::{ManualAnswer, ManualDownload};
use crate::optional_mods::OptionalMod;
use crate::util::fmt_bytes;

/// Optional extras for [`Reporter::progress`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Bytes {
    pub done: u64,
    pub total: Option<u64>,
}

/// What a pipeline stage may tell the outside world about its progress.
pub trait Reporter: Send + Sync {
    /// A stage called `name` is starting, with `total` units of work if known.
    fn stage(&self, name: &str, total: Option<usize>);
    /// `done` of `total` units finished; `label` describes the unit just finished.
    fn progress(&self, done: usize, total: Option<usize>, label: &str, bytes: Option<Bytes>);
    /// A line of ordinary detail.
    fn log(&self, msg: &str);
    /// Something the user should see but that does not stop the stage.
    fn warn(&self, msg: &str);
    /// The stage called `name` finished; `summary` is a one-line result.
    fn done(&self, name: &str, summary: &str);
    /// Ask which optional mods to install. `None` cancels the operation.
    /// Noninteractive implementations keep the supplied defaults.
    fn choose_optional_mods(&self, choices: &[OptionalMod]) -> Option<Vec<bool>> {
        Some(choices.iter().map(|choice| choice.selected).collect())
    }
    /// Ask the user to download a mod from another site (`request.url`) and hand over
    /// the file. `probe` looks for it in the searched folders: an implementation that
    /// waits on the user may call it now and then and answer [`ManualAnswer::File`] as
    /// soon as it finds the file. Noninteractive implementations answer
    /// [`ManualAnswer::NotAsked`].
    fn manual_download(&self, request: &ManualDownload, probe: &dyn Fn() -> Option<PathBuf>) -> ManualAnswer {
        let _ = (request, probe);
        ManualAnswer::NotAsked
    }
    /// Whether the user asked to stop. Long stages check this between units of work
    /// and give up with an error, so a run unwinds cleanly at the next boundary.
    fn cancelled(&self) -> bool {
        false
    }
}

pub type SharedReporter = Arc<dyn Reporter>;

/// Copies of what a reporter shows, for the log file ([`crate::logging`]). The CLI and
/// GUI reporters call these so the log has every line the user saw, with a timestamp,
/// even the progress lines the GUI coalesces away.
pub mod trace {
    use super::Bytes;

    const TARGET: &str = "c2mo2_core::report";

    pub fn stage(name: &str, total: Option<usize>) {
        tracing::info!(target: TARGET, stage = name, total = ?total, "== {name}");
    }

    /// Per-item lines at `debug`; byte-count updates at `trace` (there are thousands).
    pub fn progress(done: usize, total: Option<usize>, label: &str, bytes: Option<Bytes>) {
        if let Some(b) = bytes {
            tracing::trace!(target: TARGET, done, total = ?total, bytes = b.done, bytes_total = ?b.total, "{label}");
        } else {
            tracing::debug!(target: TARGET, done, total = ?total, "{label}");
        }
    }

    pub fn log(msg: &str) {
        tracing::info!(target: TARGET, "{msg}");
    }

    pub fn warn(msg: &str) {
        tracing::warn!(target: TARGET, "{msg}");
    }

    pub fn done(name: &str, summary: &str) {
        tracing::info!(target: TARGET, stage = name, "-- {name}: {summary}");
    }
}

/// A reporter that discards everything.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullReporter;

impl Reporter for NullReporter {
    fn stage(&self, _: &str, _: Option<usize>) {}
    fn progress(&self, _: usize, _: Option<usize>, _: &str, _: Option<Bytes>) {}
    fn log(&self, _: &str) {}
    fn warn(&self, _: &str) {}
    fn done(&self, _: &str, _: &str) {}
}

/// Prints to the terminal: stage banners, one-line progress, warnings to stderr.
pub struct ConsoleReporter {
    one_line: bool,
    pending: Mutex<bool>,
}

impl Default for ConsoleReporter {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsoleReporter {
    pub fn new() -> Self {
        // Rewriting a single line only works on a terminal; when piped, print one line
        // per unit so nothing is lost.
        Self {
            one_line: std::io::stdout().is_terminal(),
            pending: Mutex::new(false),
        }
    }

    fn finish_line(&self, pending: &mut bool) {
        if *pending {
            println!();
            *pending = false;
        }
    }

    fn write(&self, text: &str) {
        let mut pending = self.pending.lock();
        self.finish_line(&mut pending);
        println!("{text}");
    }
}

impl Reporter for ConsoleReporter {
    fn manual_download(&self, req: &ManualDownload, _probe: &dyn Fn() -> Option<PathBuf>) -> ManualAnswer {
        if !io::stdin().is_terminal() {
            return ManualAnswer::NotAsked;
        }
        match &req.nexus {
            Some(n) => {
                self.write(&format!(
                    "\nNexus Mods would not serve a file ({} of {}): {}",
                    req.position,
                    req.count,
                    req.label()
                ));
                self.write(&format!("  Nexus said:    {}", n.error));
            }
            None => self.write(&format!("\nManual download {} of {}: {}", req.position, req.count, req.label())),
        }
        self.write(&format!("  Get it from:   {}", req.source_hint()));
        if !req.instructions.is_empty() {
            self.write(&format!("  Curator's note: {}", req.instructions));
        }
        let mut file = Vec::new();
        if let Some(n) = &req.file_name {
            file.push(n.clone());
        }
        if let Some(size) = req.size {
            file.push(fmt_bytes(size));
        }
        if let Some(md5) = &req.md5 {
            file.push(format!("md5 {md5}"));
        }
        if !file.is_empty() {
            self.write(&format!("  Expected file: {}", file.join(", ")));
        }
        let dirs: Vec<String> = req.searched.iter().map(|d| d.display().to_string()).collect();
        self.write(&format!("  Looked in:     {}", dirs.join(", ")));
        if let Some(problem) = &req.problem {
            eprintln!("  ! {problem}");
        }
        if let Some(u) = &req.unverified {
            eprintln!("  ! Found {}, but it could not be verified: {}", u.path.display(), u.why);
            eprintln!("    Type 'y' to use it anyway.");
        }
        print!("Download it, then press Enter to look again, or type the file's path; 's' skips this mod, 'q' cancels: ");
        if io::stdout().flush().is_err() {
            return ManualAnswer::NotAsked;
        }
        let mut input = String::new();
        match io::stdin().read_line(&mut input) {
            Ok(0) | Err(_) => return ManualAnswer::Cancel,
            Ok(_) => {}
        }
        // "Copy as path" in Explorer wraps the path in quotes.
        let answer = input.trim().trim_matches('"').trim();
        match answer.to_ascii_lowercase().as_str() {
            "" => ManualAnswer::Rescan,
            "s" => ManualAnswer::Skip,
            "q" => ManualAnswer::Cancel,
            "y" if req.unverified.is_some() => ManualAnswer::UseAnyway(req.unverified.as_ref().map(|u| u.path.clone()).unwrap_or_default()),
            _ => ManualAnswer::File(PathBuf::from(answer)),
        }
    }

    fn choose_optional_mods(&self, choices: &[OptionalMod]) -> Option<Vec<bool>> {
        let defaults = || choices.iter().map(|choice| choice.selected).collect();
        if !io::stdin().is_terminal() {
            return Some(defaults());
        }
        self.write("Optional mods:");
        for (i, choice) in choices.iter().enumerate() {
            let marker = if choice.selected { 'x' } else { ' ' };
            self.write(&format!("  {:>3}. [{marker}] {}", i + 1, choice.label));
        }
        loop {
            print!("Select mod numbers (comma-separated), 'all', 'none', or 'q' to cancel [Enter keeps shown choices]: ");
            io::stdout().flush().ok()?;
            let mut input = String::new();
            if io::stdin().read_line(&mut input).ok()? == 0 {
                return None;
            }
            match input.trim().to_ascii_lowercase().as_str() {
                "" => return Some(defaults()),
                "all" => return Some(vec![true; choices.len()]),
                "none" => return Some(vec![false; choices.len()]),
                "q" => return None,
                numbers => {
                    let mut selected = vec![false; choices.len()];
                    let valid = numbers.split(',').all(|entry| {
                        if let Ok(n) = entry.trim().parse::<usize>() {
                            if (1..=choices.len()).contains(&n) {
                                selected[n - 1] = true;
                                return true;
                            }
                        }
                        false
                    });
                    if valid {
                        return Some(selected);
                    }
                    self.write("Enter the numbers shown above, separated by commas.");
                }
            }
        }
    }

    fn stage(&self, name: &str, total: Option<usize>) {
        trace::stage(name, total);
        let suffix = total.map(|t| format!(" ({t})")).unwrap_or_default();
        self.write(&format!("\n== {name}{suffix}"));
    }

    fn progress(&self, done: usize, total: Option<usize>, label: &str, bytes: Option<Bytes>) {
        trace::progress(done, total, label, bytes);
        let counter = match total {
            Some(t) => format!("[{done}/{t}]"),
            None => format!("[{done}]"),
        };
        let mut line = format!("{counter} {label}").trim_end().to_string();
        if let Some(b) = bytes {
            line.push_str("  ");
            line.push_str(&fmt_bytes(b.done));
            if let Some(t) = b.total.filter(|t| *t > 0) {
                line.push_str(" of ");
                line.push_str(&fmt_bytes(t));
            }
        }
        if !self.one_line {
            self.write(&line);
            return;
        }
        let mut pending = self.pending.lock();
        let shown: String = line.chars().take(100).collect();
        print!("\r{shown:<100}");
        let _ = std::io::stdout().flush();
        *pending = true;
        if matches!(total, Some(t) if done >= t) {
            self.finish_line(&mut pending);
        }
    }

    fn log(&self, msg: &str) {
        trace::log(msg);
        self.write(msg);
    }

    fn warn(&self, msg: &str) {
        trace::warn(msg);
        let mut pending = self.pending.lock();
        self.finish_line(&mut pending);
        eprintln!("warning: {msg}");
    }

    fn done(&self, name: &str, summary: &str) {
        trace::done(name, summary);
        if summary.is_empty() {
            self.write(&format!("-- {name}"));
        } else {
            self.write(&format!("-- {name}: {summary}"));
        }
    }
}

/// Collects every message in memory; used by tests.
#[derive(Default)]
pub struct MemoryReporter {
    pub lines: Mutex<Vec<String>>,
}

impl Reporter for MemoryReporter {
    fn stage(&self, name: &str, total: Option<usize>) {
        self.lines.lock().push(format!("stage {name} {total:?}"));
    }
    fn progress(&self, done: usize, total: Option<usize>, label: &str, _: Option<Bytes>) {
        self.lines.lock().push(format!("progress {done}/{total:?} {label}"));
    }
    fn log(&self, msg: &str) {
        self.lines.lock().push(format!("log {msg}"));
    }
    fn warn(&self, msg: &str) {
        self.lines.lock().push(format!("warn {msg}"));
    }
    fn done(&self, name: &str, summary: &str) {
        self.lines.lock().push(format!("done {name} {summary}"));
    }
}
