//! The engine runs on worker threads; this module carries its progress back to the UI.
//!
//! [`GuiReporter`] implements the engine's `Reporter`: every call queues an [`Event`],
//! which the UI drains on a ~10 Hz tick. Progress calls can arrive thousands of times
//! per stage (downloads report every couple of MiB), so only the latest one is kept
//! until the next drain; a stage boundary flushes it first so it is never reordered.
//! The same object carries the cancel flag the engine polls between units of work.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use iced::futures::channel::oneshot;
use parking_lot::Mutex;

use c2mo2_core::optional_mods::OptionalMod;
use c2mo2_core::reporter::{Bytes, Reporter};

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

#[derive(Default)]
pub struct GuiReporter {
    queue: Mutex<Vec<Event>>,
    pending: Mutex<Option<Event>>,
    cancel: AtomicBool,
    optional_prompt: Mutex<Option<OptionalPrompt>>,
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
        self.push(Event::Stage { name: name.into(), total }, true);
    }

    fn progress(&self, done: usize, total: Option<usize>, label: &str, bytes: Option<Bytes>) {
        *self.pending.lock() = Some(Event::Progress {
            done,
            total,
            label: label.into(),
            bytes,
        });
    }

    fn log(&self, msg: &str) {
        self.push(Event::Log(msg.into()), true);
    }

    fn warn(&self, msg: &str) {
        self.push(Event::Warn(msg.into()), true);
    }

    fn done(&self, name: &str, summary: &str) {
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
