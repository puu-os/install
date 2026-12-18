// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

mod installation;
mod pages;
mod widgets;

use std::io::{self, IsTerminal};
use std::num::NonZeroU64;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use cursive::event::{Event, Key};
use cursive::theme::{BaseColor, Color, PaletteColor, Theme};
use cursive::{Cursive, CursiveRunner};
use nix::sys::reboot::{RebootMode, reboot};
use nix::unistd::sync;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::{SigId, low_level::unregister};
use zeroize::Zeroizing;

use crate::config::Config;
use crate::disk::{self, Disk};
use crate::image::ImageSource;
use crate::{firmware, system::Mounts};
use installation::Installation;
use pages::{IdentityDraft, Zones};

const REBOOT_DELAY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Welcome,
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
    Toggle(BootOption),
    Review,
    Install,
    InstallDone,
    Scroll(bool),
    StopCountdown,
}

impl Action {
    fn post(self, root: &mut Cursive) {
        if let Some(queue) = root.user_data::<Vec<Action>>() {
            queue.push(self);
        }
    }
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
    fn refresh(&mut self) {
        if self.worker.is_none() {
            self.disks.clear();
            self.error = None;
            match thread::Builder::new()
                .name("disk-scan".into())
                .spawn(disk::list)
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
    firmware: Result<Option<bool>>,
    swap: Result<SwapPlan>,
    enroll: bool,
    focus: usize,
}

impl BootOptions {
    fn new(minimum: u64) -> Self {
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
    image: Arc<ImageSource>,
    token: Arc<Zeroizing<String>>,
    page: Page,
    modal: Option<Modal>,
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
    image: ImageSource,
    token: Zeroizing<String>,
    mounts: &mut Mounts,
) -> Result<()> {
    let mut wizard = Wizard::new(config, image, token)?;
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
    fn new(config: Config, image: ImageSource, token: Zeroizing<String>) -> Result<Self> {
        let minimum = config.minimum_bytes()?;
        let identity = IdentityDraft::new(&config);
        let zones = Zones::new(&config.identity.timezone)?;
        Ok(Self {
            config: Arc::new(config),
            image: Arc::new(image),
            token: Arc::new(token),
            page: Page::Welcome,
            modal: None,
            scan: DiskScan::default(),
            minimum,
            target: None,
            identity,
            zones,
            options: BootOptions::new(minimum),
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
        let mut root = Cursive::new();
        let mut theme = Theme {
            shadow: false,
            ..Theme::default()
        };
        theme.palette[PaletteColor::Background] = Color::Dark(BaseColor::Black);
        theme.palette[PaletteColor::View] = Color::Dark(BaseColor::Black);
        theme.palette[PaletteColor::Primary] = Color::TerminalDefault;
        theme.palette[PaletteColor::TitlePrimary] = widgets::ACCENT;
        theme.palette[PaletteColor::Highlight] = Color::Dark(BaseColor::Cyan);
        root.set_theme(theme);
        root.set_user_data(Vec::<Action>::new());
        root.set_fps(10);
        for event in [Event::CtrlChar('c'), Event::Exit] {
            root.clear_global_callbacks(event.clone());
            root.add_global_callback(event, |root| Action::Interrupt.post(root));
        }
        root.add_global_callback(Key::Esc, |root| Action::Back.post(root));
        root.add_global_callback(Event::CtrlChar('r'), |root| Action::Refresh.post(root));
        self.render(&mut root);
        let backend =
            cursive::backends::crossterm::Backend::init().context("open full-screen terminal")?;
        let mut runner = CursiveRunner::new(root, backend);
        loop {
            runner.step();
            let actions = runner
                .user_data::<Vec<Action>>()
                .map(std::mem::take)
                .unwrap_or_default();
            if signals.raised.load(Ordering::Relaxed) && !self.installation_running() {
                return Ok(Exit::Quit);
            }
            for action in actions {
                let size = runner.screen_size();
                if (size.x < widgets::MIN_SIZE.x || size.y < widgets::MIN_SIZE.y)
                    && !matches!(action, Action::Back | Action::Interrupt)
                {
                    continue;
                }
                let before = (self.page, self.modal);
                if let Some(exit) = self.handle(&mut runner, action)? {
                    return Ok(exit);
                }
                // Actions queued by the previous screen cannot apply to the next one.
                if before != (self.page, self.modal) {
                    break;
                }
            }
            self.poll_install(&mut runner, &signals);
            if self.scan.update() && self.page == Page::Target && self.modal.is_none() {
                self.render(&mut runner);
            }
            if self.page == Page::Reboot {
                if self
                    .reboot_at
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    return Ok(Exit::Reboot);
                }
                self.update_countdown(&mut runner);
            }
        }
    }

    fn handle(&mut self, root: &mut Cursive, action: Action) -> Result<Option<Exit>> {
        let action = if matches!(action, Action::Interrupt) && self.installation_running() {
            Action::Back
        } else {
            action
        };
        if let Some(modal) = self.modal {
            match action {
                Action::Back => self.close_modal(root),
                Action::Confirm => {
                    self.close_modal(root);
                    match modal {
                        Modal::Erase => self.goto(root, Page::Identity),
                        Modal::Reboot => return Ok(Some(Exit::Reboot)),
                        Modal::Firmware => return Ok(Some(Exit::Firmware)),
                        Modal::Failure => self.goto(root, Page::Welcome),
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
            Action::Interrupt => return Ok(Some(Exit::Quit)),
            Action::Recovery => return Ok(Some(Exit::Recovery)),
            Action::RequestReboot => self.show_modal(root, Modal::Reboot),
            Action::Reboot => return Ok(Some(Exit::Reboot)),
            Action::Firmware => self.show_modal(root, Modal::Firmware),
            Action::Start => {
                self.target = None;
                self.zones.reset_filter();
                self.options = BootOptions::new(self.minimum);
                self.scan.refresh();
                self.goto(root, Page::Target);
            }
            Action::Refresh if self.page == Page::Target => {
                self.target = None;
                self.scan.refresh();
                self.render(root);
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
                self.show_modal(root, Modal::Erase);
            }
            Action::Identity if self.page == Page::Identity => {
                if let Err(error) = self.identity.validate(root) {
                    self.identity.show_error(root, &error.to_string());
                } else {
                    self.goto(root, Page::Timezone);
                }
            }
            Action::Zone if self.page == Page::Timezone => {
                if let Some(zone) = self.zones.selected(root) {
                    Arc::make_mut(&mut self.config).identity.timezone = zone.to_owned();
                    self.goto(root, Page::Options);
                }
            }
            Action::Toggle(option) if self.page == Page::Options => {
                self.options.focus = pages::option_focus(root);
                match option {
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
                }
                self.render(root);
            }
            Action::Review if self.page == Page::Options => self.goto(root, Page::Review),
            Action::Install if self.page == Page::Review => self.start_install(root)?,
            Action::InstallDone if self.page == Page::Install && !self.installation_running() => {
                self.goto(root, Page::Welcome)
            }
            Action::Back => match self.page {
                Page::Welcome => return Ok(Some(Exit::Quit)),
                Page::Target => self.goto(root, Page::Welcome),
                Page::Install => match &mut self.installation {
                    Some(install) if install.running() && install.can_cancel() => {
                        self.show_modal(root, Modal::Cancel)
                    }
                    Some(install) if install.running() => install.notify_committed(),
                    _ => self.goto(root, Page::Welcome),
                },
                Page::Identity => self.goto(root, Page::Target),
                Page::Timezone => self.goto(root, Page::Identity),
                Page::Options => self.goto(root, Page::Timezone),
                Page::Review => self.goto(root, Page::Options),
                Page::Reboot => self.reboot_at = None,
            },
            Action::StopCountdown => self.reboot_at = None,
            Action::Scroll(up) if self.page == Page::Install => Installation::scroll(root, up),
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

    fn goto(&mut self, root: &mut Cursive, page: Page) {
        match self.page {
            Page::Identity => self.identity.save(root),
            Page::Timezone => self.zones.save(root),
            Page::Options => self.options.focus = pages::option_focus(root),
            _ => (),
        }
        if self.page == Page::Install {
            self.installation = None;
        }
        if page == Page::Welcome {
            self.identity.clear_passwords();
        }
        self.page = page;
        self.render(root);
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
