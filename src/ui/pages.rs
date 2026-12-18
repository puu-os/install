// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::borrow::Cow;
use std::fs;
use std::io;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use cursive::Cursive;
use cursive::event::{Event, EventResult, EventTrigger, Key};
use cursive::utils::markup::StyledString;
use cursive::view::{Nameable, Resizable, Scrollable, View};
use cursive::views::{
    Button, Checkbox, Dialog, EditView, LinearLayout, OnEventView, SelectView, TextView,
};
use zeroize::Zeroizing;

use crate::config::{Config, GIB, MIB, validate_hostname, validate_timezone, validate_username};

use super::widgets::{ACCENT, Chrome, ERROR, Menu, SecretEdit, WARNING};
use super::{Action, BootOption, Modal, Page, Wizard};

const LOCALES: [(&str, &str); 10] = [
    ("English (US)", "en_US.UTF-8"),
    ("English (UK)", "en_GB.UTF-8"),
    ("Finnish", "fi_FI.UTF-8"),
    ("Swedish", "sv_SE.UTF-8"),
    ("Norwegian", "nb_NO.UTF-8"),
    ("Danish", "da_DK.UTF-8"),
    ("German", "de_DE.UTF-8"),
    ("French", "fr_FR.UTF-8"),
    ("Italian", "it_IT.UTF-8"),
    ("Spanish", "es_ES.UTF-8"),
];

const HOSTNAME: &str = "hostname";
const USERNAME: &str = "user-name";
const PASSWORD: &str = "password";
const REPEAT: &str = "repeated-password";
const REVEAL: &str = "show-password";
const LOCALE: &str = "language";
const SHELL: &str = "shell";
const IDENTITY_ERROR: &str = "identity-error";
const FILTER: &str = "zone-filter";
const MATCHES: &str = "zone-matches";
const ZONES: &str = "zones";
const OPTIONS: &str = "boot-options";
const COUNTDOWN: &str = "countdown";

pub(super) struct IdentityDraft {
    pub(super) hostname: String,
    pub(super) username: String,
    pub(super) locale: String,
    pub(super) shell: &'static str,
    pub(super) password: Zeroizing<String>,
    repeated: Zeroizing<String>,
    reveal: bool,
}

impl IdentityDraft {
    pub(super) fn new(config: &Config) -> Self {
        Self {
            hostname: config.identity.hostname.clone(),
            username: String::new(),
            locale: config.identity.locale.clone(),
            shell: "/bin/bash",
            password: Zeroizing::default(),
            repeated: Zeroizing::default(),
            reveal: false,
        }
    }

    fn view(&mut self) -> impl View + use<> {
        let mut languages = SelectView::new();
        if !LOCALES.iter().any(|(_, id)| *id == self.locale) {
            languages.add_item(format!("Configured ({})", self.locale), self.locale.clone());
        }
        for (label, locale) in LOCALES {
            languages.add_item(format!("{label} ({locale})"), locale.to_owned());
        }
        let language = languages
            .iter()
            .position(|(_, value)| *value == self.locale);
        if let Some(index) = language {
            languages.set_selection(index);
        }
        let mut shells = SelectView::new()
            .item("Bash (/bin/bash)", "/bin/bash")
            .item("Zsh (/bin/zsh)", "/bin/zsh");
        shells.set_selection(usize::from(self.shell == "/bin/zsh"));
        let edit = |name, value: &str| {
            EditView::new()
                .content(value)
                .on_submit(|root, _| Action::Identity.post(root))
                .with_name(name)
                .full_width()
        };
        let passwords = [
            ("Password", PASSWORD, std::mem::take(&mut self.password)),
            (
                "Repeat password",
                REPEAT,
                std::mem::take(&mut self.repeated),
            ),
        ];
        let mut form = LinearLayout::vertical()
            .child(field(
                "Language",
                languages.with_name(LOCALE).scrollable().fixed_height(4),
            ))
            .child(field("Hostname", edit(HOSTNAME, &self.hostname)))
            .child(field("User name", edit(USERNAME, &self.username)));
        for (label, name, password) in passwords {
            form.add_child(field(
                label,
                SecretEdit::new(password, self.reveal)
                    .with_name(name)
                    .full_width(),
            ));
        }
        form.add_child(field(
            "Show password",
            Checkbox::new()
                .with_checked(self.reveal)
                .on_change(|root, show| {
                    for name in [PASSWORD, REPEAT] {
                        root.call_on_name(name, |edit: &mut SecretEdit| edit.reveal(show));
                    }
                })
                .with_name(REVEAL),
        ));
        form.add_child(field("Shell", shells.with_name(SHELL)));
        form.add_child(field(
            "",
            Button::new("Continue", |root| Action::Identity.post(root)),
        ));
        LinearLayout::vertical()
            .child(
                OnEventView::new(form.scrollable())
                    .on_event(Key::Enter, |root| Action::Identity.post(root))
                    .full_height(),
            )
            .child(TextView::new("").with_name(IDENTITY_ERROR))
    }

    pub(super) fn validate(&self, root: &mut Cursive) -> Result<()> {
        let hostname = edit_value(root, HOSTNAME);
        let username = edit_value(root, USERNAME);
        validate_hostname(hostname.trim())?;
        validate_username(username.trim())?;
        let password = root
            .find_name::<SecretEdit>(PASSWORD)
            .context("password field unavailable")?;
        let repeated = root
            .find_name::<SecretEdit>(REPEAT)
            .context("repeat password field unavailable")?;
        ensure!(!password.value().is_empty(), "Password must not be empty");
        ensure!(
            password.value() == repeated.value(),
            "Passwords do not match"
        );
        Ok(())
    }

    pub(super) fn save(&mut self, root: &mut Cursive) {
        self.hostname = edit_value(root, HOSTNAME).trim().to_owned();
        self.username = edit_value(root, USERNAME).trim().to_owned();
        if let Some(locale) = selection::<String>(root, LOCALE) {
            self.locale.clone_from(&locale);
        }
        if let Some(shell) = selection::<&'static str>(root, SHELL) {
            self.shell = *shell;
        }
        self.password = root
            .call_on_name(PASSWORD, SecretEdit::take)
            .unwrap_or_default();
        self.repeated = root
            .call_on_name(REPEAT, SecretEdit::take)
            .unwrap_or_default();
        self.reveal = root
            .call_on_name(REVEAL, |checkbox: &mut Checkbox| checkbox.is_checked())
            .unwrap_or_default();
    }

    pub(super) fn clear_passwords(&mut self) {
        self.password = Zeroizing::default();
        self.repeated = Zeroizing::default();
        self.reveal = false;
    }

    pub(super) fn show_error(&self, root: &mut Cursive, error: &str) {
        root.call_on_name(IDENTITY_ERROR, |view: &mut TextView| {
            view.set_content(StyledString::styled(error, ERROR));
        });
    }
}

pub(super) struct Zones {
    entries: Arc<[(String, String)]>,
    selected: usize,
    filter: String,
}

impl Zones {
    pub(super) fn new(current: &str) -> Result<Self> {
        let table = match fs::read_to_string("/usr/share/zoneinfo/zone1970.tab") {
            Ok(table) => Cow::Owned(table),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Cow::Borrowed(include_str!("../zone1970.tab"))
            }
            Err(error) => return Err(error).context("read zoneinfo table"),
        };
        let mut zones = vec!["UTC", current];
        zones.extend(
            table
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter_map(|line| line.split('\t').nth(2)),
        );
        zones.sort_unstable();
        zones.dedup();
        for zone in &zones {
            validate_timezone(zone).context("invalid zoneinfo table entry")?;
        }
        let selected = zones
            .binary_search(&current)
            .map_err(|_| anyhow::anyhow!("configured zone missing"))?;
        Ok(Self {
            entries: zones
                .into_iter()
                .map(|zone| (zone.to_owned(), zone.to_ascii_lowercase()))
                .collect(),
            selected,
            filter: String::new(),
        })
    }

    fn view(&self) -> impl View + use<> {
        let mut list = SelectView::new().on_submit(|root, _: &usize| Action::Zone.post(root));
        Self::filter(&mut list, &self.entries, &self.filter, self.selected);
        let count = list.len();
        let entries = Arc::clone(&self.entries);
        let default = self.selected;
        let filter = EditView::new()
            .content(&self.filter)
            .on_edit(move |root, query, _| {
                let selected = selection::<usize>(root, ZONES).map_or(default, |id| *id);
                let count = root.call_on_name(ZONES, |list: &mut SelectView<usize>| {
                    Self::filter(list, &entries, query, selected);
                    list.len()
                });
                if let Some(count) = count {
                    root.call_on_name(MATCHES, |label: &mut TextView| {
                        label.set_content(format!("{count} matching zones"));
                    });
                }
            })
            .on_submit(|root, _| Action::Zone.post(root))
            .with_name(FILTER);
        LinearLayout::vertical()
            .child(field("Filter", filter.full_width()))
            .child(TextView::new(format!("{count} matching zones")).with_name(MATCHES))
            .child(list.with_name(ZONES).scrollable().full_screen())
    }

    fn filter(
        list: &mut SelectView<usize>,
        entries: &[(String, String)],
        query: &str,
        selected: usize,
    ) {
        let query = query.to_ascii_lowercase();
        list.clear();
        let mut selected_index = 0;
        for (index, (zone, lowercase)) in entries.iter().enumerate() {
            if lowercase.contains(&query) {
                if index == selected {
                    selected_index = list.len();
                }
                list.add_item(zone, index);
            }
        }
        if !list.is_empty() {
            list.set_selection(selected_index);
        }
    }

    pub(super) fn selected(&self, root: &mut Cursive) -> Option<&str> {
        let index = selection::<usize>(root, ZONES)?;
        self.entries.get(*index).map(|(zone, _)| zone.as_str())
    }

    pub(super) fn save(&mut self, root: &mut Cursive) {
        self.filter = edit_value(root, FILTER);
        if let Some(index) = selection::<usize>(root, ZONES) {
            self.selected = *index;
        }
    }

    pub(super) fn reset_filter(&mut self) {
        self.filter.clear();
    }
}

impl Wizard<'_> {
    pub(super) fn render(&mut self, root: &mut Cursive) {
        root.pop_layer();
        match self.page {
            Page::Welcome => {
                let mut menu = action_menu();
                menu.add(
                    "Install system — erase a disk and deploy the image",
                    Some(Action::Start),
                );
                menu.add(
                    "Open recovery shell — work without installing",
                    Some(Action::Recovery),
                );
                menu.add(
                    "Reboot machine — restart without any changes",
                    Some(Action::RequestReboot),
                );
                let brand = self.image.version.as_ref().map_or_else(
                    || self.config.branding.name.clone(),
                    |version| format!("{} {}", self.config.branding.name, terminal_text(version)),
                );
                let body = LinearLayout::vertical()
                    .child(TextView::new(StyledString::styled(brand, ACCENT)))
                    .child(TextView::new(format!("Image: {}", self.image.target)))
                    .child(TextView::new(""))
                    .child(TextView::new("Set up the disk layout, first user, time zone and system options, then deploy the system image."))
                    .child(TextView::new(""))
                    .child(menu);
                self.show(root, body);
            }
            Page::Target => self.show(root, self.target_view()),
            Page::Identity => {
                let body = self.identity.view();
                self.show(root, body);
            }
            Page::Timezone => self.show(root, self.zones.view()),
            Page::Options => self.show(root, self.options_view()),
            Page::Review => self.show(root, self.review_view()),
            Page::Install => {
                if let Some(install) = &self.installation {
                    self.show(root, install.view());
                    install.paint(root);
                }
            }
            Page::Reboot => {
                let mut menu = action_menu();
                menu.add(
                    "Reboot now — start the installed system",
                    Some(Action::Reboot),
                );
                menu.add(
                    "Open shell — inspect the result before rebooting",
                    Some(Action::Recovery),
                );
                let body = LinearLayout::vertical()
                    .child(TextView::new(format!(
                        "{} is installed on {}.",
                        self.config.branding.name,
                        self.installed_drive.as_deref().unwrap_or("the target disk")
                    )))
                    .child(TextView::new(
                        "Remove the installation media when rebooting.",
                    ))
                    .child(TextView::new("").with_name(COUNTDOWN))
                    .child(TextView::new(""))
                    .child(menu);
                let body = OnEventView::new(body).on_pre_event_inner(
                    EventTrigger::from_fn(|event| {
                        matches!(
                            event,
                            Event::Char(_)
                                | Event::CtrlChar(_)
                                | Event::AltChar(_)
                                | Event::Key(_)
                                | Event::Shift(_)
                                | Event::Mouse { .. }
                        )
                    }),
                    |view, event| {
                        Some(
                            EventResult::with_cb(|root| Action::StopCountdown.post(root))
                                .and(view.on_event(event.clone())),
                        )
                    },
                );
                self.show(root, body);
                self.update_countdown(root);
            }
        }
    }

    fn show(&self, root: &mut Cursive, body: impl View) {
        let (title, subtitle, footer, step) = match self.page {
            Page::Welcome => (
                format!("{} Installer", self.config.branding.name),
                "Guided installation",
                "Up/Down move   Enter select   Esc quit",
                None,
            ),
            Page::Target => (
                "Select Target Drive".into(),
                "Choose the disk to erase",
                "Up/Down move   Enter select   Ctrl-R rescan   Esc back",
                Some(0),
            ),
            Page::Identity => (
                "System Identity".into(),
                "Create the first user",
                "Tab next field   Up/Down move   Enter continue   Esc back",
                Some(1),
            ),
            Page::Timezone => (
                "Select Time Zone".into(),
                "Set the system time zone",
                "Type to filter   Tab to list   Enter select   Esc back",
                Some(2),
            ),
            Page::Options => (
                "System Options".into(),
                "Security and power",
                "Up/Down move   Space toggle   Enter continue   Esc back",
                Some(3),
            ),
            Page::Review => (
                "Does this look right?".into(),
                "Confirm before writing",
                "Up/Down move   Enter select   Esc back",
                Some(4),
            ),
            Page::Install => (
                format!("Installing {}", self.config.branding.name),
                "Installation progress",
                "PgUp/PgDn scroll log   Esc back/cancel",
                None,
            ),
            Page::Reboot => (
                "Install Complete".into(),
                "Installation complete",
                "Any key cancels the countdown   Enter select",
                None,
            ),
        };
        root.add_fullscreen_layer(Chrome::new(&title, subtitle, footer, step, body));
    }

    fn target_view(&self) -> LinearLayout {
        let mut layout = LinearLayout::vertical();
        if self.scan.worker.is_some() {
            layout.add_child(TextView::new("Scanning for target disks..."));
        } else if let Some(error) = &self.scan.error {
            layout.add_child(TextView::new(StyledString::styled(
                format!(
                    "Disk scan failed: {}. Press Ctrl-R to retry.",
                    terminal_text(error)
                ),
                ERROR,
            )));
        } else if self.scan.disks.is_empty() {
            layout.add_child(TextView::new(
                "No target disks found. Press Ctrl-R to rescan.",
            ));
        } else {
            layout.add_child(TextView::new("Everything on the selected disk is erased. Disks in use are shown but cannot be selected."));
            layout.add_child(TextView::new(""));
            let mut menu = action_menu();
            for (index, disk) in self.scan.disks.iter().enumerate() {
                let reason = disk.unavailable.as_deref().map(terminal_text).or_else(|| {
                    (disk.size < self.minimum).then(|| format!("needs {}", size(self.minimum)))
                });
                let mut row = format!(
                    "{}   {:>10}   {:<5} {}",
                    terminal_text(&disk.path.to_string_lossy()),
                    size(disk.size),
                    terminal_text(disk.transport.as_deref().unwrap_or("-")),
                    terminal_text(&disk.model)
                );
                if let Some(ref reason) = reason {
                    row.push_str(&format!(" — {reason}"));
                }
                menu.add(row, reason.is_none().then_some(Action::ChooseDisk(index)));
            }
            if let Some(index) = self.target {
                menu.select(index);
            }
            layout.add_child(menu.scrollable().full_screen());
        }
        layout
    }

    fn options_view(&self) -> LinearLayout {
        let mut menu = Menu::new(|root, action: &Action| match action {
            Action::Toggle(_) => Action::Review.post(root),
            action => action.post(root),
        });
        let options = &self.options;
        let secure = match &options.firmware {
            Ok(Some(true)) => {
                if options.enroll {
                    format!(
                        "{} will enroll its own Secure Boot keys.",
                        self.config.branding.name
                    )
                } else {
                    String::new()
                }
            }
            Ok(Some(false)) => "Setup Mode is off; Secure Boot keys cannot be enrolled.".into(),
            Ok(None) => "Firmware Setup Mode could not be detected.".into(),
            Err(error) => format!(
                "Firmware Setup Mode unavailable: {}",
                terminal_text(&format!("{error:#}"))
            ),
        };
        menu.add(
            format!(
                "[{}] Secure Boot — enroll firmware keys{}",
                check(options.enroll),
                if options.setup_mode() {
                    ""
                } else {
                    " (unavailable)"
                }
            ),
            options
                .setup_mode()
                .then_some(Action::Toggle(BootOption::SecureBoot)),
        );
        let fits = self.disk().is_some_and(|disk| options.fits(disk.size));
        let swap_note = match &options.swap {
            Ok(_) if fits => String::new(),
            Ok((_, required)) => format!(" (needs {} disk)", size(*required)),
            Err(error) => format!(" (unavailable: {})", terminal_text(&error.to_string())),
        };
        menu.add(
            format!(
                "[{}] Hibernate — enable disk-backed resume{swap_note}",
                check(options.hibernate)
            ),
            fits.then_some(Action::Toggle(BootOption::Hibernate)),
        );
        menu.add("Continue — proceed to review", Some(Action::Review));
        if !options.setup_mode() {
            menu.add(
                "Reboot to firmware settings — enter Setup Mode",
                Some(Action::Firmware),
            );
        }
        menu.add("Back — return to the time zone", Some(Action::Back));
        menu.select(options.focus);
        let menu =
            OnEventView::new(menu.with_name(OPTIONS)).on_pre_event(Event::Char(' '), |root| {
                if let Some(Action::Toggle(option)) = root
                    .call_on_name(OPTIONS, |menu: &mut Menu<Action>| {
                        menu.value().as_deref().copied().flatten()
                    })
                    .flatten()
                {
                    Action::Toggle(option).post(root);
                }
            });
        LinearLayout::vertical()
            .child(TextView::new(
                "Toggle options with Space, then press Enter to continue.",
            ))
            .child(TextView::new(StyledString::styled(secure, WARNING)))
            .child(TextView::new(""))
            .child(menu.scrollable().full_height())
    }

    fn review_view(&self) -> impl View + use<> {
        let mut menu = action_menu();
        menu.add("Back — return to Options", Some(Action::Back));
        menu.add(
            StyledString::styled("Start installation — erases the target disk", WARNING),
            Some(Action::Install),
        );
        let mut layout = LinearLayout::vertical()
            .child(TextView::new(StyledString::styled(
                "Nothing has been written yet. Starting the installation erases the target disk.",
                WARNING,
            )))
            .child(TextView::new(""));
        if let Some(disk) = self.disk() {
            layout.add_child(field(
                "Target disk",
                TextView::new(terminal_text(&disk.path.to_string_lossy())),
            ));
            layout.add_child(field(
                "Disk model",
                TextView::new(terminal_text(&disk.model)),
            ));
            layout.add_child(field("Capacity", TextView::new(size(disk.size))));
        }
        let hibernate = match self.options.swap.as_ref() {
            Ok((bytes, _)) if self.options.hibernate => {
                format!("Enabled ({} swap partition)", size(*bytes))
            }
            _ => "Disabled (zram)".into(),
        };
        let language = LOCALES
            .iter()
            .find(|(_, id)| *id == self.identity.locale)
            .map_or_else(
                || self.identity.locale.clone(),
                |(name, id)| format!("{name} ({id})"),
            );
        for (label, value) in [
            ("Hostname", self.identity.hostname.as_str()),
            ("User name", self.identity.username.as_str()),
            ("Shell", self.identity.shell),
            ("Language", &language),
            ("Keyboard", &self.config.identity.keymap),
            ("Time zone", &self.config.identity.timezone),
            (
                "Secure Boot",
                if self.options.enroll {
                    "Enabled"
                } else {
                    "Disabled"
                },
            ),
            ("Hibernate", &hibernate),
        ] {
            layout.add_child(field(label, TextView::new(value)));
        }
        layout.child(TextView::new("")).child(menu).scrollable()
    }

    pub(super) fn show_modal(&mut self, root: &mut Cursive, modal: Modal) {
        if self.modal.is_some() {
            return;
        }
        let (title, body, no, yes) = match modal {
            Modal::Erase => {
                let Some(disk) = self.disk() else { return };
                (
                    "Wipe target disk?",
                    format!(
                        "All data on {} will be destroyed when you start installation. Nothing will be written yet.",
                        terminal_text(&disk.path.to_string_lossy())
                    ),
                    "No",
                    "Yes",
                )
            }
            Modal::Reboot => (
                "Reboot now?",
                "The machine will reboot immediately.".into(),
                "No",
                "Yes",
            ),
            Modal::Firmware => (
                "Reboot to firmware settings?",
                "The machine will reboot into the firmware setup menu.".into(),
                "No",
                "Yes",
            ),
            Modal::Cancel => (
                "Cancel installation?",
                "The installer will stop before writing to the target drive.".into(),
                "No",
                "Yes",
            ),
            Modal::Failure => (
                "Installation failed",
                self.installation
                    .as_ref()
                    .and_then(|install| install.error())
                    .unwrap_or("Installation could not start.")
                    .to_owned(),
                "View log",
                "Back to start",
            ),
        };
        self.modal = Some(modal);
        root.add_layer(
            Dialog::around(
                TextView::new(body)
                    .scrollable()
                    .max_height(7)
                    .fixed_width(52),
            )
            .title(title)
            .button(no, |root| Action::Back.post(root))
            .button(yes, |root| Action::Confirm.post(root)),
        );
    }

    pub(super) fn close_modal(&mut self, root: &mut Cursive) {
        if self.modal.take().is_some() {
            root.pop_layer();
        }
    }

    pub(super) fn update_countdown(&self, root: &mut Cursive) {
        let message = self.reboot_at.map_or_else(
            || "Automatic reboot cancelled.".into(),
            |deadline| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
                format!("Automatic reboot in {seconds} seconds")
            },
        );
        root.call_on_name(COUNTDOWN, |label: &mut TextView| {
            label.set_content(StyledString::styled(message, ACCENT));
        });
    }
}

pub(super) fn option_focus(root: &mut Cursive) -> usize {
    root.call_on_name(OPTIONS, |menu: &mut Menu<Action>| menu.selected())
        .flatten()
        .unwrap_or_default()
}

fn action_menu() -> Menu<Action> {
    Menu::new(|root, action: &Action| action.post(root))
}

fn field(label: &str, contents: impl View) -> LinearLayout {
    LinearLayout::horizontal()
        .child(TextView::new(label).fixed_width(17))
        .child(contents)
}

fn selection<T: Send + Sync + 'static>(root: &mut Cursive, name: &str) -> Option<Arc<T>> {
    root.call_on_name(name, |view: &mut SelectView<T>| view.selection())
        .flatten()
}

fn edit_value(root: &mut Cursive, name: &str) -> String {
    root.call_on_name(name, |view: &mut EditView| view.get_content().to_string())
        .unwrap_or_default()
}

fn check(checked: bool) -> char {
    if checked { 'x' } else { ' ' }
}

fn size(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

pub(super) fn terminal_text(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}
