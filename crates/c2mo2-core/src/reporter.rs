//! Progress reporting shared by every pipeline stage.
//!
//! Stages never print directly: they talk to a [`Reporter`], which the CLI renders to
//! the terminal and the GUI forwards over a channel. Every method takes `&self` and the
//! trait is `Send + Sync`, so parallel workers report straight from their own threads.

use std::io::{IsTerminal, Write};
use std::sync::Arc;

use parking_lot::Mutex;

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
    /// Whether the user asked to stop. Long stages check this between units of work
    /// and give up with an error, so a run unwinds cleanly at the next boundary.
    fn cancelled(&self) -> bool {
        false
    }
}

pub type SharedReporter = Arc<dyn Reporter>;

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
    fn stage(&self, name: &str, total: Option<usize>) {
        let suffix = total.map(|t| format!(" ({t})")).unwrap_or_default();
        self.write(&format!("\n== {name}{suffix}"));
    }

    fn progress(&self, done: usize, total: Option<usize>, label: &str, bytes: Option<Bytes>) {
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
        self.write(msg);
    }

    fn warn(&self, msg: &str) {
        let mut pending = self.pending.lock();
        self.finish_line(&mut pending);
        eprintln!("warning: {msg}");
    }

    fn done(&self, name: &str, summary: &str) {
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
