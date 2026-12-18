// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result};
use cursive::Cursive;
use cursive::event::{Event, Key};
use cursive::theme::{BaseColor, Color};
use cursive::utils::markup::StyledString;
use cursive::view::{Nameable, Resizable, ScrollStrategy, Scrollable, View};
use cursive::views::{
    LinearLayout, OnEventView, Panel, ProgressBar, ScrollView, SelectView, TextView,
};
use zeroize::Zeroizing;

use crate::config::Config;
use crate::image::ImageSource;
use crate::install::{self, Observer, Options, Step};
use crate::system::{Log, RUN};

use super::pages::terminal_text;
use super::widgets::{ACCENT, ERROR, MUTED, WARNING};
use super::{Action, Modal, Page, REBOOT_DELAY, Signals, Wizard};

const STATUS: &str = "install-status";
const HEADER: &str = "install-header";
const PROGRESS: &str = "install-progress";
const STEPS: &str = "install-steps";
const OUTPUT: &str = "install-output";
const SCROLL: &str = "install-scroll";
const LOG_LINES: usize = 2000;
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
    fn styled(self, number: usize, title: &str) -> StyledString {
        let (mark, color) = match self {
            Self::Waiting => ("[ ]", MUTED),
            Self::Running(_) => ("[>]", ACCENT),
            Self::Done => ("[+]", Color::Light(BaseColor::Green)),
            Self::Skipped => ("[-]", MUTED),
            Self::Failed => ("[!]", ERROR),
        };
        StyledString::styled(format!("{mark} {number:02} {title}"), color)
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
    status_changed: bool,
    elapsed_secs: u64,
    current: Option<usize>,
    started: Instant,
    error: Option<String>,
    notice: Option<&'static str>,
    output: Option<Output>,
}

impl Installation {
    fn new(config: &Config, options: &Options) -> Self {
        Self {
            worker: None,
            gate: Gate::Checking,
            steps: Step::ALL.map(|step| {
                if step.enabled(config, options) {
                    StepState::Waiting
                } else {
                    StepState::Skipped
                }
            }),
            status_changed: false,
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
        token: Arc<Zeroizing<String>>,
        options: Options,
    ) -> Result<()> {
        let mut log = Log::open().context("open installation log")?;
        let (file, offset) = log.follow().context("follow installation log")?;
        log.line("Starting installation")?;
        self.output = Some(Output::new(file, offset));
        let (send, updates) = mpsc::channel();
        let task = thread::Builder::new()
            .name("installation".into())
            .spawn(move || install::run(&config, &image, &token, options, log, Reporter(send)))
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
            self.status_changed = true;
        }
    }

    pub(super) fn notify_committed(&mut self) {
        if matches!(self.gate, Gate::Committed) {
            self.notice = Some("The target drive can no longer be safely cancelled.");
            self.status_changed = true;
        }
    }

    fn updates(&mut self) {
        while let Some(event) = self
            .worker
            .as_ref()
            .and_then(|worker| worker.updates.try_recv().ok())
        {
            self.status_changed = true;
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

    fn poll(&mut self, root: &mut Cursive) -> Option<Outcome> {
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
        self.refresh_output(root);
        let elapsed = self.started.elapsed().as_secs();
        if self.status_changed || elapsed != self.elapsed_secs {
            self.elapsed_secs = elapsed;
            self.paint_header(root);
        }
        if self.status_changed {
            self.paint_status(root);
            self.status_changed = false;
        }
        outcome
    }

    fn refresh_output(&mut self, root: &mut Cursive) {
        if self.output.as_mut().is_some_and(Output::poll) {
            self.paint_output(root);
        }
    }

    fn commit(&mut self) -> Option<Sender<()>> {
        if matches!(self.gate, Gate::Ready(_))
            && let Gate::Ready(reply) = std::mem::replace(&mut self.gate, Gate::Committed)
        {
            return Some(reply);
        }
        None
    }

    fn finish(&mut self, result: Result<()>) -> Outcome {
        self.status_changed = true;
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

    pub(super) fn view(&self) -> impl View + use<> {
        let list = SelectView::<()>::new()
            .disabled()
            .with_name(STEPS)
            .scrollable()
            .fixed_width(38);
        let log = TextView::new("Waiting for the installer to start...")
            .with_name(OUTPUT)
            .scrollable()
            .scroll_strategy(ScrollStrategy::StickToBottom)
            .with_name(SCROLL);
        let body = LinearLayout::vertical()
            .child(TextView::new("").with_name(HEADER))
            .child(
                ProgressBar::new()
                    .with_color(Color::Dark(BaseColor::Cyan))
                    .with_name(PROGRESS),
            )
            .child(TextView::new("").with_name(STATUS))
            .child(
                LinearLayout::horizontal()
                    .child(Panel::new(list).title("Installation steps").full_height())
                    .child(Panel::new(log).title("Live installation log").full_screen())
                    .full_screen(),
            );
        OnEventView::new(body)
            .on_pre_event(Key::PageUp, |root| Action::Scroll(true).post(root))
            .on_pre_event(Key::PageDown, |root| Action::Scroll(false).post(root))
            .on_event(Key::Enter, |root| Action::InstallDone.post(root))
    }

    pub(super) fn paint(&self, root: &mut Cursive) {
        self.paint_header(root);
        self.paint_status(root);
        self.paint_output(root);
    }

    fn paint_header(&self, root: &mut Cursive) {
        let elapsed = self.elapsed_secs;
        let current = self
            .current
            .map_or("Preparing installation", |index| Step::ALL[index].title());
        let index = self.current.map_or(0, |index| index + 1);
        root.call_on_name(HEADER, |label: &mut TextView| {
            label.set_content(format!(
                "Step {index}/{}  {current}  ·  {:02}:{:02}",
                self.steps.len(),
                elapsed / 60,
                elapsed % 60
            ))
        });
    }

    fn paint_status(&self, root: &mut Cursive) {
        let (status, color) = if let Some(error) = &self.error {
            (
                format!(
                    "Installation failed: {error}\nLog: {RUN}/install.log — Enter or Esc returns to start."
                ),
                ERROR,
            )
        } else if let Some(notice) = self.notice {
            (notice.into(), WARNING)
        } else {
            let status = match self.gate {
                Gate::Committed => "Writing to the target drive; cancellation is disabled.",
                Gate::Cancelled => "Cancelling installation; waiting for preflight to stop...",
                _ => "Esc cancels while the drive is still untouched.",
            };
            (status.into(), ACCENT)
        };
        root.call_on_name(STATUS, |label: &mut TextView| {
            label.set_content(StyledString::styled(status, color))
        });
        let mut progress = 0;
        let mut total = 0;
        root.call_on_name(STEPS, |list: &mut SelectView<()>| {
            list.clear();
            for (index, (step, state)) in Step::ALL.iter().zip(&self.steps).enumerate() {
                list.add_item(state.styled(index + 1, step.title()), ());
                let fraction = match state {
                    StepState::Skipped => continue,
                    StepState::Done => 100,
                    StepState::Running(fraction) => *fraction,
                    _ => 0,
                };
                progress += step.weight() * fraction;
                total += step.weight();
            }
            list.set_selection(self.current.unwrap_or_default());
        });
        root.call_on_name(PROGRESS, |bar: &mut ProgressBar| {
            bar.set_value(progress.checked_div(total).unwrap_or_default() as usize)
        });
    }

    fn paint_output(&self, root: &mut Cursive) {
        if let Some(output) = &self.output {
            root.call_on_name(OUTPUT, |label: &mut TextView| {
                label.set_content(output.text())
            });
        }
    }

    pub(super) fn scroll(root: &mut Cursive, up: bool) {
        let event = root.call_on_name(
            SCROLL,
            |view: &mut ScrollView<cursive::views::NamedView<TextView>>| {
                view.on_event(Event::Key(if up { Key::PageUp } else { Key::PageDown }))
            },
        );
        if let Some(event) = event {
            event.process(root);
        }
    }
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
    pending: Vec<u8>,
    error: Option<String>,
}

impl Output {
    fn new(file: File, offset: u64) -> Self {
        Self {
            file,
            offset,
            lines: VecDeque::new(),
            pending: Vec::new(),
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
                for chunk in buf[..count].split_inclusive(|byte| *byte == b'\n') {
                    let end = chunk.ends_with(b"\n");
                    let line = if end {
                        &chunk[..chunk.len() - 1]
                    } else {
                        chunk
                    };
                    self.pending
                        .extend(line.iter().take(LINE_BYTES - self.pending.len()));
                    if end {
                        if self.lines.len() == LOG_LINES {
                            self.lines.pop_front();
                        }
                        self.lines.push_back(Self::line(&self.pending));
                        self.pending.clear();
                    }
                }
                true
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => false,
            Err(error) => {
                self.error = Some(format!("Could not read live log: {error}"));
                true
            }
        }
    }

    fn text(&self) -> String {
        let pending = Self::line(&self.pending);
        let bytes: usize = self.lines.iter().map(|line| line.len() + 1).sum();
        let mut text = String::with_capacity(
            bytes + pending.len() + self.error.as_ref().map_or(0, |error| error.len() + 1),
        );
        for line in &self.lines {
            text.push_str(line);
            text.push('\n');
        }
        text.push_str(&pending);
        if let Some(error) = &self.error {
            text.push('\n');
            text.push_str(error);
        }
        text
    }

    fn line(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        if !text.chars().any(char::is_control) {
            return text.into_owned();
        }
        cursive::utils::markup::ansi::parse(&*text)
            .spans()
            .flat_map(|span| span.content.chars())
            .filter(|ch| !ch.is_control())
            .collect()
    }
}

impl Wizard {
    pub(super) fn start_install(&mut self, root: &mut Cursive) -> Result<()> {
        let disk = self.disk().context("no install target selected")?.clone();
        let swap = if self.options.hibernate {
            self.options
                .swap
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error:#}"))?
                .0
        } else {
            0
        };
        let identity = &mut Arc::make_mut(&mut self.config).identity;
        identity.hostname.clone_from(&self.identity.hostname);
        identity.locale.clone_from(&self.identity.locale);
        let options = Options {
            disk,
            swap,
            secure_boot: self.options.enroll,
            username: self.identity.username.clone(),
            shell: self.identity.shell,
            password: std::mem::take(&mut self.identity.password),
        };
        self.identity.clear_passwords();
        let mut install = Installation::new(&self.config, &options);
        let failed = match install.spawn(
            Arc::clone(&self.config),
            Arc::clone(&self.image),
            Arc::clone(&self.token),
            options,
        ) {
            Ok(()) => false,
            Err(error) => {
                install.finish(Err(error));
                true
            }
        };
        self.installation = Some(install);
        self.goto(root, Page::Install);
        if failed {
            self.show_modal(root, Modal::Failure);
        }
        Ok(())
    }

    pub(super) fn poll_install(
        &mut self,
        root: &mut cursive::CursiveRunner<Cursive>,
        signals: &Signals,
    ) {
        let Some(install) = self.installation.as_mut() else {
            return;
        };
        if !install.running() {
            install.refresh_output(root);
            return;
        }
        if signals.raised.load(std::sync::atomic::Ordering::Relaxed) {
            install.cancel();
        }
        let outcome = install.poll(root);
        if self.modal.is_none()
            && let Some(reply) = install.commit()
        {
            install.paint_status(root);
            root.refresh();
            let _ = reply.send(());
        }
        if let Some(outcome) = outcome {
            self.close_modal(root);
            match outcome {
                Outcome::Succeeded => {
                    self.installed_drive = self
                        .disk()
                        .map(|disk| terminal_text(&disk.path.to_string_lossy()));
                    self.token = Arc::default();
                    self.reboot_at = Some(Instant::now() + REBOOT_DELAY);
                    self.goto(root, Page::Reboot);
                }
                Outcome::Cancelled => self.goto(root, Page::Welcome),
                Outcome::Failed => self.show_modal(root, Modal::Failure),
            }
        }
    }
}
