//! The progress panel shared by the Progress page (a full `create` run) and the Manage
//! page (one action at a time): a stage line, a bar, a counter, the current item, a
//! rate/ETA line for downloads or elapsed time otherwise, and a tinted log.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use iced::widget::{column, container, progress_bar, row, scrollable, text, Column};
use iced::{Element, Fill, Font};

use crate::bridge::Event;
use crate::style;

/// The `create` pipeline's stages, for "Stage N of M".
const STAGE_SEQUENCE: [&str; 6] = ["fetch", "download", "inspect", "install", "profile", "build"];
/// Log lines kept on screen; older ones scroll away for good.
const MAX_LOG_LINES: usize = 3000;

fn stage_title(name: &str) -> &str {
    match name {
        "fetch" => "Fetching the collection",
        "download" => "Downloading archives",
        "inspect" => "Inspecting archives",
        "install" => "Installing mods",
        "profile" => "Rendering the profile",
        "build" => "Installing Mod Organizer",
        "reuse-downloads" => "Reusing an existing download store",
        "ledger" => "Finalizing",
        "summary" => "Summary",
        "tools" => "Installing tools",
        "resolve" => "Resolving the target revision",
        "plan" => "Update plan",
        "wabbajack" => "Exporting to Wabbajack",
        "delete" => "Deleting the instance",
        other => other,
    }
}

fn counter_unit(stage: &str) -> &'static str {
    match stage {
        "download" | "reuse-downloads" => "files",
        "inspect" => "archives",
        "install" => "mods",
        "tools" => "tools",
        _ => "items",
    }
}

/// Bytes per second over a short trailing window, and an ETA to a known total.
#[derive(Debug, Default)]
pub struct RateEstimator {
    samples: VecDeque<(Instant, u64)>,
}

impl RateEstimator {
    const WINDOW: Duration = Duration::from_secs(5);

    pub fn reset(&mut self) {
        self.samples.clear();
    }

    pub fn update(&mut self, bytes_done: u64, now: Instant) {
        self.samples.push_back((now, bytes_done));
        while self.samples.len() > 1 && now.duration_since(self.samples[0].0) > Self::WINDOW {
            self.samples.pop_front();
        }
    }

    pub fn rate(&self) -> Option<f64> {
        let (first, last) = (self.samples.front()?, self.samples.back()?);
        let dt = last.0.duration_since(first.0).as_secs_f64();
        (self.samples.len() >= 2 && dt > 0.0).then(|| last.1.saturating_sub(first.1) as f64 / dt)
    }

    pub fn eta(&self, total: Option<u64>) -> Option<f64> {
        let total = total.filter(|t| *t > 0)?;
        let rate = self.rate().filter(|r| *r > 0.0)?;
        let done = self.samples.back()?.1;
        Some(if done >= total { 0.0 } else { (total - done) as f64 / rate })
    }
}

pub fn format_bytes(n: f64) -> String {
    c2mo2_core::api::format_bytes(n.max(0.0) as u64)
}

/// `0:14`, `12:03`, `1:02:14`.
pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `48.3 MB/s - 1.21 GB of 1.88 GB - ETA 0:14`, dropping whatever is unknown.
pub fn format_rate_line(done: u64, total: Option<u64>, rate: Option<f64>, eta: Option<f64>) -> String {
    let mut parts = Vec::new();
    if let Some(r) = rate {
        parts.push(format!("{}/s", format_bytes(r)));
    }
    match total.filter(|t| *t > 0) {
        Some(t) => parts.push(format!("{} of {}", format_bytes(done as f64), format_bytes(t as f64))),
        None if done > 0 => parts.push(format_bytes(done as f64)),
        None => {}
    }
    if let Some(e) = eta {
        parts.push(format!("ETA {}", format_duration(e)));
    }
    parts.join(" - ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Default)]
pub struct ProgressPanel {
    pub stage_line: String,
    /// `(done, total)`; `None` while the current stage has no known total.
    bar: Option<(usize, usize)>,
    counter: String,
    current_item: String,
    rate_line: String,
    stage: String,
    stage_started: Option<Instant>,
    byte_progress: bool,
    running: bool,
    rate: RateEstimator,
    log: VecDeque<(Level, String)>,
}

impl ProgressPanel {
    /// Start an operation. With `separator`, earlier output stays and a timestamped
    /// rule marks the new one (Manage actions); without, the log is cleared.
    pub fn reset(&mut self, separator: Option<&str>) {
        match separator {
            Some(name) => {
                let now = chrono::Local::now().format("%H:%M:%S");
                self.log_line(Level::Info, format!("----- {name} - {now} -----"));
            }
            None => self.log.clear(),
        }
        self.stage_line = "Starting...".into();
        self.bar = None;
        self.counter.clear();
        self.current_item.clear();
        self.rate_line.clear();
        self.stage.clear();
        self.stage_started = Some(Instant::now());
        self.byte_progress = false;
        self.running = true;
        self.rate.reset();
    }

    /// The operation ended (done, failed or cancelled): freeze the elapsed line.
    pub fn finish(&mut self) {
        self.running = false;
        self.byte_progress = false;
    }

    pub fn set_complete(&mut self, complete: bool) {
        self.bar = Some((usize::from(complete), 1));
    }

    pub fn set_indeterminate(&mut self) {
        self.bar = None;
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn log_line(&mut self, level: Level, line: impl Into<String>) {
        if self.log.len() >= MAX_LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back((level, line.into()));
    }

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Stage { name, total } => {
                self.stage_started = Some(Instant::now());
                self.rate.reset();
                self.byte_progress = false;
                let title = stage_title(&name).to_string();
                self.stage_line = match STAGE_SEQUENCE.iter().position(|s| *s == name) {
                    Some(i) => format!("Stage {} of {} - {title}", i + 1, STAGE_SEQUENCE.len()),
                    None => title.clone(),
                };
                self.bar = total.filter(|t| *t > 0).map(|t| (0, t));
                self.counter.clear();
                self.current_item.clear();
                self.rate_line.clear();
                self.stage = name;
                self.log_line(Level::Info, format!("== {title}"));
            }
            Event::Progress { done, total, label, bytes } => {
                if let Some(t) = total.filter(|t| *t > 0) {
                    self.bar = Some((done.min(t), t));
                    self.counter = format!("{done} / {t} {}", counter_unit(&self.stage));
                }
                if !label.is_empty() {
                    self.current_item = label;
                }
                if let Some(b) = bytes {
                    self.byte_progress = true;
                    self.rate.update(b.done, Instant::now());
                    self.rate_line = format_rate_line(b.done, b.total, self.rate.rate(), self.rate.eta(b.total));
                }
            }
            Event::Log(m) => self.log_line(Level::Info, m),
            Event::Warn(m) => self.log_line(Level::Warn, format!("warning: {m}")),
            Event::Done { name, summary } => {
                let title = stage_title(&name).to_string();
                if let Some((_, t)) = self.bar {
                    self.bar = Some((t, t));
                }
                self.log_line(
                    Level::Info,
                    if summary.is_empty() {
                        format!("-- {title}: done")
                    } else {
                        format!("-- {title}: {summary}")
                    },
                );
            }
        }
    }

    pub fn view<'a, M: 'a>(&'a self) -> Element<'a, M> {
        let (value, max) = match self.bar {
            Some((d, t)) => (d as f32, t.max(1) as f32),
            None if self.running => {
                // No total: a slow sweep reads as "working" rather than "stuck".
                let phase = self.stage_started.map_or(0.0, |s| (s.elapsed().as_secs_f32() * 0.6) % 1.0);
                (phase, 1.0)
            }
            None => (0.0, 1.0),
        };
        let finished = !self.running && max > 0.0 && value >= max;
        let elapsed = if !self.byte_progress && self.running {
            self.stage_started
                .map(|s| format!("elapsed {}", format_duration(s.elapsed().as_secs_f64())))
                .unwrap_or_default()
        } else {
            self.rate_line.clone()
        };

        let log: Column<'a, M> = Column::with_children(self.log.iter().map(|(level, line)| {
            let t = text(line.as_str()).size(12).font(Font::MONOSPACE);
            match level {
                Level::Info if line.starts_with("== ") || line.starts_with("----- ") => t.style(style::accent).into(),
                Level::Info => t.style(style::muted).into(),
                Level::Warn => t.style(style::warning).into(),
                Level::Error => t.style(style::danger).into(),
            }
        }))
        .spacing(2)
        .padding([10, 12]);

        let mut head = column![text(self.stage_line.as_str()).size(17).font(style::BOLD)].spacing(10);
        if let Some(steps) = self.stepper() {
            head = head.push(steps);
        }
        let bar = progress_bar(0.0..=max, value)
            .girth(8)
            .style(if finished { style::bar_done } else { style::bar });
        let detail = row![
            column![
                text(self.counter.as_str()).size(13).style(style::muted),
                text(self.current_item.as_str()).size(13).style(style::muted),
            ]
            .spacing(2)
            .width(Fill),
            text(elapsed).size(13).style(style::muted),
        ]
        .spacing(12);

        column![
            container(column![head, bar, detail].spacing(10)).padding(16).width(Fill).style(style::card),
            container(
                scrollable(log)
                    .anchor_bottom()
                    .direction(style::scrollbar(0.0))
                    .style(style::scroll)
                    .width(Fill)
                    .height(Fill)
            )
            .style(style::well)
            .height(Fill),
        ]
        .spacing(10)
        .height(Fill)
        .into()
    }

    /// Six small step labels for a `create` run: done, current, still to come.
    fn stepper<'a, M: 'a>(&'a self) -> Option<Element<'a, M>> {
        let current = STAGE_SEQUENCE.iter().position(|s| *s == self.stage)?;
        let steps = STAGE_SEQUENCE.iter().enumerate().map(|(i, name)| {
            let state = match i.cmp(&current) {
                std::cmp::Ordering::Less => style::StepState::Done,
                std::cmp::Ordering::Equal => style::StepState::Current,
                std::cmp::Ordering::Greater => style::StepState::Todo,
            };
            container(text(*name).size(12)).padding([3, 10]).style(style::step_dot(state)).into()
        });
        Some(row(steps).spacing(6).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(format_duration(14.0), "0:14");
        assert_eq!(format_duration(3734.0), "1:02:14");
        assert_eq!(format_rate_line(0, None, None, None), "");
        assert_eq!(
            format_rate_line(1024, Some(2048), Some(1024.0), Some(1.0)),
            "1.00 KB/s - 1.00 KB of 2.00 KB - ETA 0:01"
        );
    }

    #[test]
    fn rate_estimate() {
        let mut r = RateEstimator::default();
        let t0 = Instant::now();
        assert_eq!(r.rate(), None);
        r.update(0, t0);
        r.update(1000, t0 + Duration::from_secs(1));
        assert_eq!(r.rate(), Some(1000.0));
        assert_eq!(r.eta(Some(3000)), Some(2.0));
        assert_eq!(r.eta(None), None);
    }

    #[test]
    fn stage_lines() {
        let mut p = ProgressPanel::default();
        p.reset(None);
        p.apply(Event::Stage {
            name: "download".into(),
            total: Some(4),
        });
        assert_eq!(p.stage_line, "Stage 2 of 6 - Downloading archives");
        p.apply(Event::Progress {
            done: 2,
            total: Some(4),
            label: "x.7z".into(),
            bytes: None,
        });
        assert_eq!(p.counter, "2 / 4 files");
        p.apply(Event::Stage {
            name: "tools".into(),
            total: None,
        });
        assert_eq!(p.stage_line, "Installing tools");
    }
}
