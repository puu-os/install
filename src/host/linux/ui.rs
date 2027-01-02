// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

mod installation;
mod pages;
mod widgets;

use std::io::{self, IsTerminal, Stdout};
use std::num::NonZeroU64;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use nix::sys::reboot::{RebootMode, reboot};
use nix::unistd::sync;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::crossterm::{
    cursor::Show,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
};
use ratatui::layout::Rect;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::{SigId, low_level::unregister};

use crate::host::linux::config::{Cluster, Config, Edition, RootFs};
use crate::host::linux::disk::{self, Disk};
use crate::host::linux::image::ImageSource;
use crate::host::linux::ui::installation::Installation;
use crate::host::linux::ui::pages::{IdentityDraft, Zones};
use crate::host::linux::{firmware, system::Mounts};

const REBOOT_DELAY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Welcome,
    Edition,
    Target,
    Identity,
    Timezone,
    Options,
    Review,
    Install,
    Reboot,
}

#[derive(Clone, Copy)]
enum Action {
    Start,
    Recovery,
    RequestReboot,
    Reboot,
    Firmware,
    Back,
    Interrupt,
    Refresh,
    ChooseDisk(usize),
    Confirm,
    Identity,
    Zone,
    ChooseRootFs(RootFs),
    Toggle(BootOption),
    Review,
    Install,
    InstallDone,
    Scroll(installation::LogMotion),
}

#[derive(Clone, Copy)]
enum BootOption {
    SecureBoot,
    Hibernate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Modal {
    Erase,
    Reboot,
    Firmware,
    Cancel,
    Failure,
}

#[derive(PartialEq, Eq)]
enum Exit {
    Quit,
    Recovery,
    Reboot,
    Firmware,
}

#[derive(Default)]
struct DiskScan {
    worker: Option<JoinHandle<Result<Vec<Disk>>>>,
    disks: Vec<Disk>,
    error: Option<String>,
}

impl DiskScan {
    fn refresh(&mut self, image: &Arc<ImageSource>) {
        if self.worker.is_none() {
            self.disks.clear();
            self.error = None;
            let image = Arc::clone(image);
            match thread::Builder::new()
                .name("disk-scan".into())
                .spawn(move || disk::list(image.local_path()))
            {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    fn update(&mut self) -> bool {
        if let Some(worker) = self.worker.take_if(|worker| worker.is_finished()) {
            match worker.join() {
                Ok(Ok(disks)) => self.disks = disks,
                Ok(Err(error)) => self.error = Some(format!("{error:#}")),
                Err(_) => self.error = Some("disk scan worker failed".into()),
            }
            return true;
        }
        false
    }
}

impl Drop for DiskScan {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("puu-install: disk scan worker failed");
        }
    }
}

struct SwapPlan {
    bytes: NonZeroU64,
    required: u64,
    enabled: bool,
}

struct BootOptions {
    root_fs: Option<RootFs>,
    firmware: Result<Option<bool>>,
    swap: Result<SwapPlan>,
    enroll: bool,
    focus: usize,
}

impl BootOptions {
    fn new(minimum: u64, root_fs: Option<RootFs>) -> Self {
        let firmware = firmware::setup_mode();
        let enroll = matches!(firmware, Ok(Some(true)));
        let swap = disk::swap_bytes().and_then(|bytes| {
            let required = minimum
                .checked_add(bytes.get())
                .context("partition sizes overflow")?;
            Ok(SwapPlan {
                bytes,
                required,
                enabled: false,
            })
        });
        Self {
            root_fs,
            firmware,
            swap,
            enroll,
            focus: 0,
        }
    }

    fn setup_mode(&self) -> bool {
        matches!(self.firmware, Ok(Some(true)))
    }

    fn fits(&self, capacity: u64) -> bool {
        self.swap
            .as_ref()
            .is_ok_and(|plan| capacity >= plan.required)
    }

    fn selected_swap(&self) -> Option<NonZeroU64> {
        self.swap
            .as_ref()
            .ok()
            .filter(|plan| plan.enabled)
            .map(|plan| plan.bytes)
    }
}

struct Wizard {
    config: Arc<Config>,
    image: Option<Arc<ImageSource>>,
    editions: Vec<Edition>,
    edition_index: usize,
    edition_error: Option<String>,
    cluster: Option<Arc<Cluster>>,
    page: Page,
    modal: Option<Modal>,
    modal_confirm: bool,
    cursor: usize,
    scan: DiskScan,
    minimum: u64,
    target: Option<usize>,
    identity: IdentityDraft,
    zones: Zones,
    options: BootOptions,
    installation: Option<Installation>,
    installed_drive: Option<String>,
    reboot_at: Option<Instant>,
}

pub(crate) fn run(
    config: Config,
    image: Option<ImageSource>,
    cluster: Option<Cluster>,
    mounts: &mut Mounts,
) -> Result<()> {
    let mut wizard = Wizard::new(config, image, cluster)?;
    loop {
        let exit = wizard.interact()?;
        match exit {
            Exit::Recovery => {
                let shell = if std::path::Path::new("/bin/bash").is_file() {
                    "/bin/bash"
                } else {
                    "/bin/sh"
                };
                let status = Command::new(shell)
                    .status()
                    .context("start recovery shell")?;
                if !status.success() {
                    eprintln!("Recovery shell exited with {status}");
                }
                if wizard.installed_drive.is_some() {
                    return mounts.cleanup();
                }
            }
            Exit::Quit => return mounts.cleanup(),
            Exit::Reboot | Exit::Firmware => {
                mounts.cleanup()?;
                if exit == Exit::Firmware {
                    firmware::reboot_to_setup()?;
                }
                sync();
                return reboot(RebootMode::RB_AUTOBOOT)
                    .map(|never| match never {})
                    .context("reboot");
            }
        }
    }
}

impl Wizard {
    fn new(
        mut config: Config,
        image: Option<ImageSource>,
        cluster: Option<Cluster>,
    ) -> Result<Self> {
        let minimum = config.minimum_bytes()?;
        let identity = IdentityDraft::new(&config);
        let zones = Zones::new(&config.identity.timezone)?;
        let options = BootOptions::new(minimum, config.partitions.root_fs);
        Ok(Self {
            editions: config.editions.take().unwrap_or_default(),
            edition_index: 0,
            edition_error: None,
            config: Arc::new(config),
            image: image.map(Arc::new),
            cluster: cluster.map(Arc::new),
            page: Page::Welcome,
            modal: None,
            modal_confirm: false,
            cursor: 0,
            scan: DiskScan::default(),
            minimum,
            target: None,
            identity,
            zones,
            options,
            installation: None,
            installed_drive: None,
            reboot_at: None,
        })
    }

    fn interact(&mut self) -> Result<Exit> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "the installer needs an interactive terminal"
        );
        let signals = Signals::register()?;
        let mut screen = Screen {
            needs_restore: false,
        };
        let result = {
            let mut terminal = screen.enter()?;
            self.event_loop(&mut terminal, &signals)
        };
        let restored = screen.leave();
        match result {
            Ok(exit) => restored.map(|()| exit),
            Err(error) => Err(error),
        }
    }

    fn event_loop(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
        signals: &Signals,
    ) -> Result<Exit> {
        let mut dirty = true;
        let mut area = Rect::default();
        let mut last_countdown = None;
        loop {
            let interrupted = signals.raised.load(Ordering::Relaxed);
            if interrupted && !self.installation_running() {
                return Ok(Exit::Quit);
            }
            dirty |= self.poll_install(interrupted);
            dirty |= self.scan.update() && self.page == Page::Target;
            if let Some(deadline) = self.reboot_at {
                let seconds = deadline.saturating_duration_since(Instant::now()).as_secs();
                dirty |= last_countdown.replace(seconds) != Some(seconds);
            }
            if dirty {
                terminal
                    .draw(|frame| {
                        area = frame.area();
                        self.draw(frame);
                    })
                    .context("draw installer")?;
                dirty = false;
            }
            let poll_interval = Duration::from_millis(100);
            let timeout = self.reboot_at.map_or(poll_interval, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(poll_interval)
            });
            if event::poll(timeout).context("poll installer terminal")? {
                match event::read().context("read installer terminal")? {
                    Event::Resize(..) => dirty = true,
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        if self.reboot_at.take().is_some() {
                            last_countdown = None;
                        }
                        if let Some(action) = self.key(key, area)
                            && let Some(exit) = self.handle(action, area.height)?
                        {
                            return Ok(exit);
                        }
                        dirty = true;
                    }
                    _ => (),
                }
            } else if self
                .reboot_at
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Ok(Exit::Reboot);
            }
            // Process pending input before releasing the disk-write gate.
            if !dirty
                && widgets::usable(area)
                && self.modal.is_none()
                && !signals.raised.load(Ordering::Relaxed)
                && let Some(install) = &mut self.installation
            {
                dirty = install.grant_write();
            }
        }
    }

    fn key(&mut self, key: KeyEvent, area: Rect) -> Option<Action> {
        if key.modifiers == KeyModifiers::CONTROL && key.kind == KeyEventKind::Press {
            return match key.code {
                KeyCode::Char('c') => Some(Action::Interrupt),
                KeyCode::Char('r') if widgets::usable(area) => Some(Action::Refresh),
                _ => None,
            };
        }
        if key.code == KeyCode::Esc && key.kind == KeyEventKind::Press {
            return Some(Action::Back);
        }
        if !widgets::usable(area) || !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        if self.modal.is_some() {
            if key.kind == KeyEventKind::Press {
                match key.code {
                    KeyCode::Left | KeyCode::Up => self.modal_confirm = false,
                    KeyCode::Right | KeyCode::Down => self.modal_confirm = true,
                    KeyCode::Tab | KeyCode::BackTab => self.modal_confirm = !self.modal_confirm,
                    KeyCode::Enter => {
                        return Some(if self.modal_confirm {
                            Action::Confirm
                        } else {
                            Action::Back
                        });
                    }
                    _ => (),
                }
            }
            None
        } else {
            self.page_key(key)
        }
    }

    fn handle(&mut self, action: Action, height: u16) -> Result<Option<Exit>> {
        let action = if matches!(action, Action::Interrupt) && self.installation_running() {
            Action::Back
        } else {
            action
        };
        if matches!(action, Action::Interrupt) {
            return Ok(Some(Exit::Quit));
        }
        if let Some(modal) = self.modal {
            match action {
                Action::Back => {
                    self.modal = None;
                    if modal == Modal::Erase {
                        self.target = None;
                    }
                }
                Action::Confirm => {
                    self.modal = None;
                    match modal {
                        Modal::Erase => self.goto(Page::Identity),
                        Modal::Reboot => return Ok(Some(Exit::Reboot)),
                        Modal::Firmware => return Ok(Some(Exit::Firmware)),
                        Modal::Failure => self.goto(Page::Welcome),
                        Modal::Cancel => {
                            if let Some(install) = &mut self.installation {
                                install.cancel();
                            }
                        }
                    }
                }
                _ => (),
            }
            return Ok(None);
        }
        match action {
            Action::Recovery => return Ok(Some(Exit::Recovery)),
            Action::RequestReboot => self.show_modal(Modal::Reboot),
            Action::Reboot => return Ok(Some(Exit::Reboot)),
            Action::Firmware => self.show_modal(Modal::Firmware),
            Action::Start => {
                if self.page == Page::Welcome && !self.editions.is_empty() {
                    self.goto(Page::Edition);
                    return Ok(None);
                }
                if self.page == Page::Edition {
                    let edition = &self.editions[self.cursor];
                    let image = match ImageSource::bundled(&self.config.image, edition) {
                        Ok(image) => image,
                        Err(error) => {
                            self.edition_error = Some(format!("{error:#}"));
                            return Ok(None);
                        }
                    };
                    edition.apply(Arc::make_mut(&mut self.config));
                    self.image = Some(Arc::new(image));
                    self.edition_index = self.cursor;
                }
                self.target = None;
                self.zones.reset_filter();
                self.options = BootOptions::new(self.minimum, self.config.partitions.root_fs);
                self.scan
                    .refresh(self.image.as_ref().context("no image selected")?);
                self.goto(Page::Target);
            }
            Action::Refresh if self.page == Page::Target => {
                self.target = None;
                self.cursor = 0;
                self.scan
                    .refresh(self.image.as_ref().context("no image selected")?);
            }
            Action::ChooseDisk(index) if self.page == Page::Target => {
                let Some(disk) = self.scan.disks.get(index) else {
                    return Ok(None);
                };
                if disk.unavailable.is_some() || disk.size < self.minimum {
                    return Ok(None);
                }
                self.target = Some(index);
                if let Ok(plan) = &mut self.options.swap
                    && disk.size < plan.required
                {
                    plan.enabled = false;
                }
                self.show_modal(Modal::Erase);
            }
            Action::Identity if self.page == Page::Identity => match self.identity.validate() {
                Ok(()) => self.goto(Page::Timezone),
                Err(error) => self.identity.error = Some(error.to_string()),
            },
            Action::Zone if self.page == Page::Timezone => {
                if let Some(zone) = self.zones.selected() {
                    Arc::make_mut(&mut self.config).identity.timezone = zone.to_owned();
                    self.goto(Page::Options);
                }
            }
            Action::ChooseRootFs(root_fs) if self.page == Page::Options => {
                self.options.root_fs = Some(root_fs);
            }
            Action::Toggle(option) if self.page == Page::Options => match option {
                BootOption::SecureBoot if self.options.setup_mode() => {
                    self.options.enroll = !self.options.enroll
                }
                BootOption::Hibernate => {
                    if let Some(capacity) = self.disk().map(|disk| disk.size)
                        && let Ok(plan) = &mut self.options.swap
                        && capacity >= plan.required
                    {
                        plan.enabled = !plan.enabled;
                    }
                }
                _ => (),
            },
            Action::Review if self.page == Page::Options && self.options.root_fs.is_some() => {
                self.goto(Page::Review);
            }
            Action::Install if self.page == Page::Review => self.start_install()?,
            Action::InstallDone if self.page == Page::Install && !self.installation_running() => {
                self.goto(Page::Welcome);
            }
            Action::Back => match self.page {
                Page::Welcome => return Ok(Some(Exit::Quit)),
                Page::Target if !self.editions.is_empty() => self.goto(Page::Edition),
                Page::Target | Page::Edition => self.goto(Page::Welcome),
                Page::Install => match &mut self.installation {
                    Some(install) if install.running() && install.can_cancel() => {
                        self.show_modal(Modal::Cancel)
                    }
                    Some(install) if install.running() => install.notify_committed(),
                    _ => self.goto(Page::Welcome),
                },
                Page::Identity => self.goto(Page::Target),
                Page::Timezone => self.goto(Page::Identity),
                Page::Options => self.goto(Page::Timezone),
                Page::Review => self.goto(Page::Options),
                Page::Reboot => self.reboot_at = None,
            },
            Action::Scroll(motion) if self.page == Page::Install => {
                if let Some(install) = &mut self.installation {
                    install.scroll(motion, height);
                }
            }
            _ => (),
        }
        Ok(None)
    }

    fn installation_running(&self) -> bool {
        self.installation
            .as_ref()
            .is_some_and(Installation::running)
    }

    fn disk(&self) -> Option<&Disk> {
        self.target.and_then(|index| self.scan.disks.get(index))
    }

    fn goto(&mut self, page: Page) {
        if self.page == Page::Install {
            self.installation = None;
        }
        if matches!(page, Page::Welcome | Page::Edition) {
            self.identity.clear_passwords();
            if !self.editions.is_empty() {
                self.scan = DiskScan::default();
                self.target = None;
                self.image = None;
                self.edition_error = None;
            }
        }
        self.cursor = match page {
            Page::Target => self.target.unwrap_or_default(),
            Page::Edition => self.edition_index,
            _ => 0,
        };
        self.page = page;
    }

    fn show_modal(&mut self, modal: Modal) {
        self.modal = Some(modal);
        self.modal_confirm = false;
    }
}

struct Screen {
    needs_restore: bool,
}

impl Screen {
    fn enter(&mut self) -> Result<Terminal<CrosstermBackend<Stdout>>> {
        enable_raw_mode().context("enable terminal raw mode")?;
        self.needs_restore = true;
        execute!(io::stdout(), EnterAlternateScreen, Clear(ClearType::All))
            .context("enter alternate screen")?;
        Terminal::new(CrosstermBackend::new(io::stdout())).context("open full-screen terminal")
    }

    fn leave(&mut self) -> Result<()> {
        let screen = execute!(io::stdout(), Show, LeaveAlternateScreen);
        let raw = disable_raw_mode();
        self.needs_restore = screen.is_err() || raw.is_err();
        screen.and(raw).context("restore installer terminal")
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.needs_restore {
            let _ = self.leave();
        }
    }
}

struct Signals {
    raised: Arc<AtomicBool>,
    registrations: Vec<SigId>,
}

impl Signals {
    fn register() -> Result<Self> {
        let mut signals = Self {
            raised: Arc::new(AtomicBool::new(false)),
            registrations: Vec::new(),
        };
        for signal in [SIGHUP, SIGINT, SIGTERM] {
            signals.registrations.push(signal_hook::flag::register(
                signal,
                Arc::clone(&signals.raised),
            )?);
        }
        Ok(signals)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for id in self.registrations.drain(..) {
            unregister(id);
        }
    }
}
