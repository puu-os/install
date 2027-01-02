// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Gauge, Paragraph, Wrap};

use crate::host::linux::config::{Cluster, Config};
use crate::host::linux::image::ImageSource;
use crate::host::linux::install::{self, Observer, Options, Step};
use crate::host::linux::system::{Log, RUN};
use crate::host::linux::ui::pages::terminal_text;
use crate::host::linux::ui::widgets::{ACCENT, ERROR, MUTED, WARNING};
use crate::host::linux::ui::{Modal, Page, REBOOT_DELAY, Wizard};

const STATUS_ROWS: u16 = 3;
const LOG_OVERHEAD: u16 = 8 + STATUS_ROWS;
const LOG_LINES: usize = 2000;
const LOG_BYTES: usize = 128 * 1024;
const LINE_BYTES: usize = 1024;

pub(super) enum Outcome {
    Succeeded,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy)]
enum StepState {
    Waiting,
    Running(u64),
    Done,
    Skipped,
    Failed,
}

impl StepState {
    fn line(self, number: usize, title: &str) -> Line<'static> {
        let (mark, color) = match self {
            Self::Waiting => ("[ ]", MUTED),
            Self::Running(_) => ("[>]", ACCENT),
            Self::Done => ("[+]", Color::LightGreen),
            Self::Skipped => ("[-]", MUTED),
            Self::Failed => ("[!]", ERROR),
        };
        Line::from(format!("{mark} {number:02} {title}")).fg(color)
    }
}

enum Gate {
    Checking,
    Ready(Sender<()>),
    Cancelled,
    Committed,
}

enum Update {
    Step(Step),
    Fraction(u64),
    Ready(Sender<()>),
}

struct Reporter(Sender<Update>);

impl Observer for Reporter {
    fn started(&mut self, step: Step) {
        let _ = self.0.send(Update::Step(step));
    }

    fn progress(&mut self, percent: u64) {
        let _ = self.0.send(Update::Fraction(percent));
    }

    fn commit(&mut self) -> Result<()> {
        let (reply, decision) = mpsc::channel();
        self.0
            .send(Update::Ready(reply))
            .context("installer UI closed before writing to the disk")?;
        decision
            .recv()
            .context("Installation cancelled before writing to the disk")
    }
}

struct Worker {
    updates: Receiver<Update>,
    task: JoinHandle<Result<()>>,
}

pub(super) struct Installation {
    worker: Option<Worker>,
    gate: Gate,
    steps: [StepState; Step::ALL.len()],
    changed: bool,
    elapsed_secs: u64,
    current: Option<usize>,
    started: Instant,
    error: Option<String>,
    notice: Option<&'static str>,
    output: Option<Output>,
}

impl Installation {
    fn new(config: &Config, options: &Options, cluster: Option<&Cluster>) -> Self {
        Self {
            worker: None,
            gate: Gate::Checking,
            steps: Step::ALL.map(|step| {
                if step.enabled(config, options, cluster) {
                    StepState::Waiting
                } else {
                    StepState::Skipped
                }
            }),
            changed: false,
            elapsed_secs: 0,
            current: None,
            started: Instant::now(),
            error: None,
            notice: None,
            output: None,
        }
    }

    fn spawn(
        &mut self,
        config: Arc<Config>,
        image: Arc<ImageSource>,
        cluster: Option<Arc<Cluster>>,
        options: Options,
    ) -> Result<()> {
        let mut log = Log::open().context("open installation log")?;
        let (file, offset) = log.follow().context("follow installation log")?;
        log.line("Starting installation")?;
        self.output = Some(Output::new(file, offset));
        let (send, updates) = mpsc::channel();
        let task = thread::Builder::new()
            .name("installation".into())
            .spawn(move || {
                install::run(
                    &config,
                    &image,
                    cluster.as_deref(),
                    options,
                    log,
                    Reporter(send),
                )
            })
            .context("start installation worker")?;
        self.worker = Some(Worker { updates, task });
        Ok(())
    }

    pub(super) fn running(&self) -> bool {
        self.worker.is_some()
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn can_cancel(&self) -> bool {
        matches!(self.gate, Gate::Checking | Gate::Ready(_))
    }

    pub(super) fn cancel(&mut self) {
        if self.can_cancel() {
            // Dropping a pending reply also denies permission to write.
            self.gate = Gate::Cancelled;
            self.changed = true;
        }
    }

    pub(super) fn notify_committed(&mut self) {
        if matches!(self.gate, Gate::Committed) {
            self.notice = Some("The target drive can no longer be safely cancelled.");
            self.changed = true;
        }
    }

    fn updates(&mut self) {
        while let Some(event) = self
            .worker
            .as_ref()
            .and_then(|worker| worker.updates.try_recv().ok())
        {
            self.changed = true;
            match event {
                Update::Step(step) => {
                    if let Some(current) = self.current {
                        self.steps[current] = StepState::Done;
                    }
                    self.current = Step::ALL.iter().position(|&id| id == step);
                    if let Some(current) = self.current {
                        self.steps[current] = StepState::Running(0);
                    }
                }
                Update::Fraction(percent) => {
                    if let Some(current) = self.current {
                        self.steps[current] = StepState::Running(percent.min(100));
                    }
                }
                Update::Ready(reply) if matches!(self.gate, Gate::Checking) => {
                    self.gate = Gate::Ready(reply)
                }
                Update::Ready(_) => (),
            }
        }
    }

    fn poll(&mut self) -> Option<Outcome> {
        // Check before draining so the final step is always included before join.
        let finished = self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.task.is_finished());
        self.updates();
        let outcome = self.worker.take_if(|_| finished).map(|worker| {
            let result = worker
                .task
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("installation worker failed")));
            if matches!(self.gate, Gate::Cancelled) {
                Outcome::Cancelled
            } else {
                self.finish(result)
            }
        });
        let elapsed = self.started.elapsed().as_secs();
        if self.elapsed_secs != elapsed {
            self.elapsed_secs = elapsed;
            self.changed = true;
        }
        outcome
    }

    pub(super) fn grant_write(&mut self) -> bool {
        if matches!(self.gate, Gate::Ready(_))
            && let Gate::Ready(reply) = std::mem::replace(&mut self.gate, Gate::Committed)
        {
            let _ = reply.send(());
            self.changed = true;
            return true;
        }
        false
    }

    fn finish(&mut self, result: Result<()>) -> Outcome {
        self.changed = true;
        self.notice = None;
        match result {
            Ok(()) => {
                for state in &mut self.steps {
                    if !matches!(state, StepState::Skipped) {
                        *state = StepState::Done;
                    }
                }
                Outcome::Succeeded
            }
            Err(error) => {
                if let Some(current) = self.current {
                    self.steps[current] = StepState::Failed;
                }
                self.error = Some(terminal_text(&format!("{error:#}")));
                Outcome::Failed
            }
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        let [header, progress, status, body] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(STATUS_ROWS),
            Constraint::Min(0),
        ])
        .areas(area);
        let [steps, log] =
            Layout::horizontal([Constraint::Max(38), Constraint::Min(24)]).areas(body);
        let elapsed = self.elapsed_secs;
        let current = self
            .current
            .map_or("Preparing installation", |index| Step::ALL[index].title());
        let index = self.current.map_or(0, |index| index + 1);
        frame.render_widget(
            Line::from(format!(
                "Step {index}/{}  {current}  ·  {:02}:{:02}",
                self.steps.len(),
                elapsed / 60,
                elapsed % 60
            )),
            header,
        );

        let mut weighted_progress = 0;
        let mut total_weight = 0;
        for (step, state) in Step::ALL.iter().zip(self.steps) {
            let fraction = match state {
                StepState::Skipped => continue,
                StepState::Done => 100,
                StepState::Running(fraction) => fraction,
                _ => 0,
            };
            let weight = step.weight();
            weighted_progress += weight * fraction;
            total_weight += weight;
        }
        let percent = weighted_progress
            .checked_div(total_weight)
            .unwrap_or_default();
        frame.render_widget(
            Gauge::default()
                .gauge_style(Style::new().fg(ACCENT))
                .percent(percent as u16),
            progress,
        );
        let (message, color) = if let Some(error) = &self.error {
            (format!("Installation failed: {error}\nLog: {RUN}/install.log — Enter or Esc returns to start.").into(), ERROR)
        } else if let Some(notice) = self.notice {
            (Cow::Borrowed(notice), WARNING)
        } else {
            let status = match self.gate {
                Gate::Committed => "Writing to the target drive; cancellation is disabled.",
                Gate::Cancelled => "Cancelling installation; waiting for preflight to stop...",
                Gate::Ready(_) => "Preflight passed. Preparing to write to the target drive.",
                Gate::Checking => "Esc cancels while the drive is still untouched.",
            };
            (status.into(), ACCENT)
        };
        frame.render_widget(
            Paragraph::new(message).fg(color).wrap(Wrap { trim: true }),
            status,
        );
        let block = Block::bordered().title(" Steps ");
        let inner = block.inner(steps);
        frame.render_widget(block, steps);
        let height = usize::from(inner.height);
        let start = self
            .current
            .unwrap_or_default()
            .saturating_sub(height / 2)
            .min(self.steps.len().saturating_sub(height));
        for (row, index) in (start..self.steps.len()).take(height).enumerate() {
            frame.render_widget(
                self.steps[index].line(index + 1, Step::ALL[index].title()),
                Rect {
                    y: inner.y + row as u16,
                    height: 1,
                    ..inner
                },
            );
        }
        let block = Block::bordered().title(" Live installation log ");
        let inner = block.inner(log);
        frame.render_widget(block, log);
        if let Some(output) = &self.output {
            output.draw(frame, inner);
        }
    }

    pub(super) fn scroll(&mut self, motion: LogMotion, height: u16) {
        if let Some(output) = &mut self.output {
            match motion {
                LogMotion::Older | LogMotion::Newer => {
                    let rows = usize::from(height.saturating_sub(LOG_OVERHEAD)).max(1);
                    let limit = output.row_count().saturating_sub(rows);
                    let back = output.back.min(limit);
                    output.back = if matches!(motion, LogMotion::Older) {
                        (back + rows).min(limit)
                    } else {
                        back.saturating_sub(rows)
                    };
                }
                LogMotion::Left => output.left = output.left.saturating_sub(16),
                LogMotion::Right => output.left = (output.left + 16).min(LINE_BYTES as u16 - 16),
            }
            self.changed = true;
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum LogMotion {
    Older,
    Newer,
    Left,
    Right,
}

impl Drop for Installation {
    fn drop(&mut self) {
        self.cancel();
        if let Some(Worker { task, updates }) = self.worker.take() {
            // An unprocessed commit request may still be queued.
            drop(updates);
            match task.join() {
                Ok(Ok(())) => (),
                Ok(Err(error)) if !matches!(self.gate, Gate::Cancelled) => {
                    eprintln!("puu-install: {error:#}")
                }
                Err(_) => eprintln!("puu-install: installation worker failed"),
                Ok(Err(_)) => (),
            }
        }
    }
}

struct Output {
    file: File,
    offset: u64,
    lines: VecDeque<String>,
    bytes: usize,
    back: usize,
    left: u16,
    pending: Vec<u8>,
    error: Option<String>,
}

impl Output {
    fn new(file: File, offset: u64) -> Self {
        Self {
            file,
            offset,
            lines: VecDeque::new(),
            bytes: 0,
            back: 0,
            left: 0,
            pending: Vec::with_capacity(LINE_BYTES),
            error: None,
        }
    }

    fn poll(&mut self) -> bool {
        if self.error.is_some() {
            return false;
        }
        let mut buf = [0; 8192];
        match self.file.read_at(&mut buf, self.offset) {
            Ok(0) => false,
            Ok(count) => {
                self.offset += count as u64;
                let mut changed = false;
                for chunk in buf[..count].split_inclusive(|byte| *byte == b'\n') {
                    let complete = chunk.strip_suffix(b"\n");
                    let line = complete.unwrap_or(chunk);
                    let count = line.len().min(LINE_BYTES - self.pending.len());
                    self.pending.extend_from_slice(&line[..count]);
                    if complete.is_some() {
                        self.push_line();
                    }
                    changed |= count != 0 || complete.is_some();
                }
                changed
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => false,
            Err(error) => {
                self.error = Some(format!("Could not read live log: {error}"));
                true
            }
        }
    }

    fn push_line(&mut self) {
        let line = Self::line(&self.pending);
        self.pending.clear();
        self.bytes += line.len() + 1;
        self.lines.push_back(line);
        if self.back != 0 {
            self.back = (self.back + 1).min(self.lines.len());
        }
        while self.lines.len() > LOG_LINES || self.bytes > LOG_BYTES {
            let Some(line) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= line.len() + 1;
        }
    }

    fn row_count(&self) -> usize {
        self.lines.len() + usize::from(!self.pending.is_empty()) + usize::from(self.error.is_some())
    }

    fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        let height = usize::from(area.height);
        let total = self.row_count();
        let start = total.saturating_sub(height + self.back);
        for (row, index) in (start..total).take(height).enumerate() {
            let text = if let Some(line) = self.lines.get(index) {
                Cow::Borrowed(line.as_str())
            } else if index == self.lines.len() && !self.pending.is_empty() {
                Self::line(&self.pending).into()
            } else {
                self.error.as_deref().unwrap_or_default().into()
            };
            frame.render_widget(
                Paragraph::new(text).scroll((0, self.left)),
                Rect {
                    y: area.y + row as u16,
                    height: 1,
                    ..area
                },
            );
        }
    }

    fn line(bytes: &[u8]) -> String {
        struct Plain(String);

        impl vte::Perform for Plain {
            fn print(&mut self, ch: char) {
                if !ch.is_control() {
                    self.0.push(ch);
                }
            }
        }

        let mut plain = Plain(String::new());
        vte::Parser::new().advance(&mut plain, bytes);
        plain.0
    }
}

impl Wizard {
    pub(super) fn start_install(&mut self) -> Result<()> {
        let disk = self.disk().context("no install target selected")?.clone();
        let root_fs = self
            .options
            .root_fs
            .context("no root filesystem selected")?;
        let swap = self.options.selected_swap();
        let identity = &mut Arc::make_mut(&mut self.config).identity;
        identity.hostname = self.identity.hostname.value().trim().to_owned();
        identity.locale = self.identity.locale().to_owned();
        let options = Options {
            disk,
            root_fs,
            swap,
            secure_boot: self.options.enroll,
            username: self.identity.username.value().trim().to_owned(),
            shell: self.identity.shell,
            password: self.identity.password.take(),
        };
        self.identity.clear_passwords();
        let mut install = Installation::new(&self.config, &options, self.cluster.as_deref());
        let failed = match install.spawn(
            Arc::clone(&self.config),
            Arc::clone(self.image.as_ref().context("no image selected")?),
            self.cluster.clone(),
            options,
        ) {
            Ok(()) => false,
            Err(error) => {
                install.finish(Err(error));
                true
            }
        };
        self.installation = Some(install);
        self.goto(Page::Install);
        if failed {
            self.show_modal(Modal::Failure);
        }
        Ok(())
    }

    pub(super) fn poll_install(&mut self, interrupted: bool) -> bool {
        let Some(install) = self.installation.as_mut() else {
            return false;
        };
        if interrupted {
            install.cancel();
        }
        let outcome = if install.running() {
            install.poll()
        } else {
            None
        };
        let output_changed = install.output.as_mut().is_some_and(Output::poll);
        let changed = std::mem::take(&mut install.changed) || output_changed;
        let Some(outcome) = outcome else {
            return changed;
        };
        self.modal = None;
        match outcome {
            Outcome::Succeeded => {
                self.installed_drive = self
                    .disk()
                    .map(|disk| terminal_text(&disk.path.to_string_lossy()));
                self.cluster = None;
                self.reboot_at = Some(Instant::now() + REBOOT_DELAY);
                self.goto(Page::Reboot);
            }
            Outcome::Cancelled => self.goto(Page::Welcome),
            Outcome::Failed => self.show_modal(Modal::Failure),
        }
        true
    }
}
