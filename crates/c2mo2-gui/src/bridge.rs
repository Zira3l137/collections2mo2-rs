//! The engine runs on worker threads; this module carries its progress back to the UI.
//!
//! [`GuiReporter`] implements the engine's `Reporter`: every call queues an [`Event`],
//! which the UI drains on a ~10 Hz tick. Progress calls can arrive thousands of times
//! per stage (downloads report every couple of MiB), so only the latest one is kept
//! until the next drain; a stage boundary flushes it first so it is never reordered.
//! The same object carries the cancel flag the engine polls between units of work.

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::futures::channel::oneshot;
use parking_lot::Mutex;

use c2mo2_core::manual_downloads::{ManualAnswer, ManualDownload};
use c2mo2_core::optional_mods::OptionalMod;
use c2mo2_core::reporter::{trace, Bytes, Reporter};

/// One thing the engine said.
#[derive(Debug, Clone)]
pub enum Event {
    Stage {
        name: String,
        total: Option<usize>,
    },
    Progress {
        done: usize,
        total: Option<usize>,
        label: String,
        bytes: Option<Bytes>,
    },
    Log(String),
    Warn(String),
    Done {
        name: String,
        summary: String,
    },
}

pub struct OptionalPrompt {
    pub choices: Vec<OptionalMod>,
    reply: SyncSender<Vec<bool>>,
}

impl OptionalPrompt {
    pub fn submit(self) {
        let _ = self.reply.send(self.choices.into_iter().map(|choice| choice.selected).collect());
    }
}

/// How often a waiting manual-download prompt looks for the file by itself.
const MANUAL_PROBE_EVERY: Duration = Duration::from_millis(1500);

/// A mod the engine is waiting for the user to download by hand.
pub struct ManualPrompt {
    pub request: ManualDownload,
    reply: SyncSender<ManualAnswer>,
}

impl ManualPrompt {
    pub fn answer(self, answer: ManualAnswer) {
        let _ = self.reply.send(answer);
    }
}

#[derive(Default)]
pub struct GuiReporter {
    queue: Mutex<Vec<Event>>,
    pending: Mutex<Option<Event>>,
    cancel: AtomicBool,
    optional_prompt: Mutex<Option<OptionalPrompt>>,
    manual_prompt: Mutex<Option<ManualPrompt>>,
    /// Whether the engine is still waiting on a manual-download answer; it stops
    /// waiting by itself when it finds the file.
    manual_waiting: AtomicBool,
}

impl GuiReporter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn take_optional_prompt(&self) -> Option<OptionalPrompt> {
        self.optional_prompt.lock().take()
    }

    pub fn take_manual_prompt(&self) -> Option<ManualPrompt> {
        self.manual_prompt.lock().take()
    }

    /// Whether the engine still waits on the manual-download prompt it handed out last.
    pub fn manual_waiting(&self) -> bool {
        self.manual_waiting.load(Ordering::Relaxed)
    }

    fn flush_pending(&self, queue: &mut Vec<Event>) {
        if let Some(p) = self.pending.lock().take() {
            queue.push(p);
        }
    }

    fn push(&self, event: Event, flush: bool) {
        let mut q = self.queue.lock();
        if flush {
            self.flush_pending(&mut q);
        }
        q.push(event);
    }

    /// Everything queued since the last drain, in order.
    pub fn drain(&self) -> Vec<Event> {
        let mut q = self.queue.lock();
        self.flush_pending(&mut q);
        std::mem::take(&mut *q)
    }
}

impl Reporter for GuiReporter {
    fn stage(&self, name: &str, total: Option<usize>) {
        trace::stage(name, total);
        self.push(Event::Stage { name: name.into(), total }, true);
    }

    fn progress(&self, done: usize, total: Option<usize>, label: &str, bytes: Option<Bytes>) {
        trace::progress(done, total, label, bytes);
        *self.pending.lock() = Some(Event::Progress {
            done,
            total,
            label: label.into(),
            bytes,
        });
    }

    fn log(&self, msg: &str) {
        trace::log(msg);
        self.push(Event::Log(msg.into()), true);
    }

    fn warn(&self, msg: &str) {
        trace::warn(msg);
        self.push(Event::Warn(msg.into()), true);
    }

    fn done(&self, name: &str, summary: &str) {
        trace::done(name, summary);
        self.push(
            Event::Done {
                name: name.into(),
                summary: summary.into(),
            },
            true,
        );
    }

    fn choose_optional_mods(&self, choices: &[OptionalMod]) -> Option<Vec<bool>> {
        let (reply, answer) = mpsc::sync_channel(1);
        *self.optional_prompt.lock() = Some(OptionalPrompt {
            choices: choices.to_vec(),
            reply,
        });
        while !self.cancelled() {
            match answer.recv_timeout(Duration::from_millis(100)) {
                Ok(selected) => return (!self.cancelled()).then_some(selected),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        None
    }

    fn manual_download(&self, request: &ManualDownload, probe: &dyn Fn() -> Option<PathBuf>) -> ManualAnswer {
        let (reply, answer) = mpsc::sync_channel(1);
        *self.manual_prompt.lock() = Some(ManualPrompt {
            request: request.clone(),
            reply,
        });
        self.manual_waiting.store(true, Ordering::Relaxed);
        let mut next_probe = Instant::now() + MANUAL_PROBE_EVERY;
        let result = loop {
            if self.cancelled() {
                break ManualAnswer::Cancel;
            }
            match answer.recv_timeout(Duration::from_millis(100)) {
                Ok(a) => break a,
                Err(RecvTimeoutError::Disconnected) => break ManualAnswer::Cancel,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= next_probe {
                if let Some(found) = probe() {
                    break ManualAnswer::File(found);
                }
                next_probe = Instant::now() + MANUAL_PROBE_EVERY;
            }
        };
        // A prompt the window has not picked up yet is stale now.
        self.manual_prompt.lock().take();
        self.manual_waiting.store(false, Ordering::Relaxed);
        result
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Run blocking engine work on its own thread and await its result from an iced task.
pub fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> impl Future<Output = T> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("c2mo2-worker".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .expect("spawn worker thread");
    async move { rx.await.expect("worker thread ended without a result") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_prompt_answers_itself_when_the_file_turns_up() {
        let r = GuiReporter::new();
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let found = PathBuf::from("Downloads/ModernStaggerLock.7z");
        let probe = || (probes.fetch_add(1, Ordering::Relaxed) >= 1).then(|| found.clone());
        let answer = r.manual_download(&ManualDownload::default(), &probe);
        assert_eq!(answer, ManualAnswer::File(found.clone()));
        assert!(!r.manual_waiting());
        assert!(r.take_manual_prompt().is_none(), "a settled prompt is withdrawn");
    }

    #[test]
    fn a_manual_prompt_carries_the_window_answer() {
        let r = GuiReporter::new();
        let engine = {
            let r = r.clone();
            std::thread::spawn(move || r.manual_download(&ManualDownload::default(), &|| None))
        };
        let prompt = loop {
            if let Some(p) = r.take_manual_prompt() {
                break p;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(r.manual_waiting());
        prompt.answer(ManualAnswer::Skip);
        assert_eq!(engine.join().unwrap(), ManualAnswer::Skip);
    }

    #[test]
    fn progress_is_coalesced_and_ordered() {
        let r = GuiReporter::new();
        r.stage("download", Some(3));
        r.progress(1, Some(3), "a", None);
        r.progress(2, Some(3), "b", None);
        r.done("download", "ok");
        let events = r.drain();
        assert_eq!(events.len(), 3);
        assert!(matches!(&events[1], Event::Progress { done: 2, .. }));
        assert!(matches!(&events[2], Event::Done { .. }));
        r.progress(3, Some(3), "c", None);
        assert!(matches!(r.drain().as_slice(), [Event::Progress { done: 3, .. }]));
        assert!(!r.cancelled());
        r.cancel();
        assert!(r.cancelled());
    }
}
