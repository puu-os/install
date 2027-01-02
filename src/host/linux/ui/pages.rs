// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::borrow::Cow;
use std::fs;
use std::io;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

use crate::host::linux::config::{
    Config, GIB, MIB, RootFs, validate_hostname, validate_timezone, validate_username,
};
use crate::host::linux::ui::installation::LogMotion;
use crate::host::linux::ui::widgets::{self, ACCENT, ERROR, Editor, HIGHLIGHT, MUTED, WARNING};
use crate::host::linux::ui::{Action, BootOption, Modal, Page, Wizard};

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Language,
    Hostname,
    Username,
    Password,
    Repeat,
    Shell,
}

impl Field {
    const ALL: [Self; 6] = [
        Self::Language,
        Self::Hostname,
        Self::Username,
        Self::Password,
        Self::Repeat,
        Self::Shell,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Language => "Language",
            Self::Hostname => "Hostname",
            Self::Username => "User name",
            Self::Password => "Password",
            Self::Repeat => "Repeat password",
            Self::Shell => "Shell",
        }
    }
}

pub(super) struct IdentityDraft {
    pub(super) hostname: Editor,
    pub(super) username: Editor,
    pub(super) password: Editor,
    repeated: Editor,
    locale: Option<usize>,
    configured_locale: String,
    custom_locale: bool,
    pub(super) shell: &'static str,
    focus: usize,
    pub(super) error: Option<String>,
}

impl IdentityDraft {
    pub(super) fn new(config: &Config) -> Self {
        let configured_locale = config.identity.locale.clone();
        let locale = LOCALES
            .iter()
            .position(|&(_, locale)| locale == configured_locale);
        Self {
            hostname: Editor::new(config.identity.hostname.clone()),
            username: Editor::default(),
            password: Editor::default(),
            repeated: Editor::default(),
            locale,
            configured_locale,
            custom_locale: locale.is_none(),
            shell: "/bin/bash",
            focus: 0,
            error: None,
        }
    }

    pub(super) fn locale(&self) -> &str {
        self.locale
            .map_or(&self.configured_locale, |index| LOCALES[index].1)
    }

    fn locale_label(&self) -> Cow<'_, str> {
        self.locale.map_or_else(
            || Cow::Borrowed(self.configured_locale.as_str()),
            |index| {
                let (name, id) = LOCALES[index];
                Cow::Owned(format!("{name} ({id})"))
            },
        )
    }

    pub(super) fn validate(&self) -> Result<()> {
        validate_hostname(self.hostname.value().trim())?;
        validate_username(self.username.value().trim())?;
        ensure!(
            !self.password.value().is_empty(),
            "Password must not be empty"
        );
        ensure!(
            self.password.value() == self.repeated.value(),
            "Passwords do not match"
        );
        Ok(())
    }

    pub(super) fn clear_passwords(&mut self) {
        self.password = Editor::default();
        self.repeated = Editor::default();
        self.error = None;
    }

    fn key(&mut self, key: KeyEvent) -> Option<Action> {
        let field = Field::ALL[self.focus];
        match key.code {
            KeyCode::Enter if key.kind == KeyEventKind::Press => return Some(Action::Identity),
            KeyCode::Tab => self.focus = (self.focus + 1) % Field::ALL.len(),
            KeyCode::BackTab => self.focus = (self.focus + Field::ALL.len() - 1) % Field::ALL.len(),
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
                if field == Field::Language =>
            {
                let locale_offset = usize::from(self.custom_locale);
                let index = self.locale.map_or(0, |index| index + locale_offset);
                let index = cycle(index, LOCALES.len() + locale_offset, key.code);
                self.locale = index.checked_sub(locale_offset);
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
                if field == Field::Shell =>
            {
                self.shell = if self.shell == "/bin/bash" {
                    "/bin/zsh"
                } else {
                    "/bin/bash"
                };
            }
            _ => {
                let editor = match field {
                    Field::Hostname => &mut self.hostname,
                    Field::Username => &mut self.username,
                    Field::Password => &mut self.password,
                    Field::Repeat => &mut self.repeated,
                    _ => return None,
                };
                if editor.key(key) {
                    self.error = None;
                }
            }
        }
        None
    }

    fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        for (index, field) in Field::ALL.into_iter().enumerate() {
            let focused = index == self.focus;
            let rect = row(area, index as u16);
            let value = label(frame, rect, field.label(), focused);
            match field {
                Field::Language => {
                    frame.render_widget(Line::from(format!("‹ {} ›", self.locale_label())), value)
                }
                Field::Shell => {
                    frame.render_widget(Line::from(format!("‹ {} ›", self.shell)), value)
                }
                Field::Hostname => self.hostname.draw(frame, value, focused, false),
                Field::Username => self.username.draw(frame, value, focused, false),
                // The terminal's frame buffers must never contain a password.
                Field::Password => self.password.draw(frame, value, focused, true),
                Field::Repeat => self.repeated.draw(frame, value, focused, true),
            }
        }
        if let Some(error) = &self.error {
            paragraph(frame, below(area, 7), error.as_str(), ERROR);
        }
    }
}

pub(super) struct Zones {
    entries: Vec<(String, String)>,
    matches: Vec<usize>,
    selected: usize,
    filter: Editor,
    editing: bool,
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
            matches: (0..zones.len()).collect(),
            entries: zones
                .into_iter()
                .map(|zone| (zone.to_owned(), zone.to_ascii_lowercase()))
                .collect(),
            selected,
            filter: Editor::default(),
            editing: true,
        })
    }

    fn filter(&mut self) {
        let previous = self.matches.get(self.selected).copied();
        let query = self.filter.value().to_ascii_lowercase();
        self.matches.clear();
        self.matches.extend(
            self.entries
                .iter()
                .enumerate()
                .filter_map(|(index, (_, lower))| lower.contains(&query).then_some(index)),
        );
        self.selected = previous
            .and_then(|index| self.matches.binary_search(&index).ok())
            .unwrap_or_default();
    }

    pub(super) fn reset_filter(&mut self) {
        self.filter = Editor::default();
        self.filter();
        self.editing = true;
    }

    pub(super) fn selected(&self) -> Option<&str> {
        self.matches
            .get(self.selected)
            .map(|&index| self.entries[index].0.as_str())
    }

    fn key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Enter if key.kind == KeyEventKind::Press => return Some(Action::Zone),
            KeyCode::Tab | KeyCode::BackTab => self.editing = !self.editing,
            _ if self.editing && !matches!(key.code, KeyCode::Up | KeyCode::Down) => {
                if self.filter.key(key)
                    && matches!(
                        key.code,
                        KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                    )
                {
                    self.filter();
                }
            }
            _ => {
                if let Some(index) =
                    widgets::navigate(key.code, self.selected, self.matches.len(), |_| true)
                {
                    self.selected = index;
                }
            }
        }
        None
    }

    fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        let value = label(frame, row(area, 0), "Filter", self.editing);
        self.filter.draw(frame, value, self.editing, false);
        frame.render_widget(
            Line::from(format!("{} matching zones", self.matches.len())).fg(MUTED),
            row(area, 1),
        );
        widgets::rows(
            frame,
            below(area, 3),
            self.matches.len(),
            self.matches.get(self.selected).map(|_| self.selected),
            |index| Line::from(self.entries[self.matches[index]].0.as_str()),
        );
    }
}

const WELCOME: [(&str, Action); 3] = [
    (
        "Install system — erase a disk and deploy the image",
        Action::Start,
    ),
    (
        "Open recovery shell — work without installing",
        Action::Recovery,
    ),
    (
        "Reboot machine — restart without any changes",
        Action::RequestReboot,
    ),
];
const REVIEW: [(&str, Action); 2] = [
    ("Back — return to Options", Action::Back),
    (
        "Start installation — erases the target disk",
        Action::Install,
    ),
];
const REBOOT: [(&str, Action); 2] = [
    ("Reboot now — start the installed system", Action::Reboot),
    (
        "Open shell — inspect the result before rebooting",
        Action::Recovery,
    ),
];

impl Wizard {
    pub(super) fn page_key(&mut self, key: KeyEvent) -> Option<Action> {
        let enter = key.code == KeyCode::Enter && key.kind == KeyEventKind::Press;
        match self.page {
            Page::Identity => self.identity.key(key),
            Page::Timezone => self.zones.key(key),
            Page::Edition => {
                if enter {
                    return Some(Action::Start);
                }
                if let Some(index) =
                    widgets::navigate(key.code, self.cursor, self.editions.len(), |_| true)
                {
                    self.cursor = index;
                    self.edition_error = None;
                }
                None
            }
            Page::Target => {
                let len = self.scan.disks.len();
                let available = |index| self.disk_available(index);
                if enter {
                    widgets::selection(self.cursor, len, available).map(Action::ChooseDisk)
                } else {
                    if let Some(index) = widgets::navigate(key.code, self.cursor, len, available) {
                        self.cursor = index;
                    }
                    None
                }
            }
            Page::Options => {
                let menu = self.option_menu();
                let available = |index: usize| menu[index].1.is_some();
                if enter || key.code == KeyCode::Char(' ') && key.kind == KeyEventKind::Press {
                    let action =
                        menu[widgets::selection(self.options.focus, menu.len(), available)?].1?;
                    match (enter, action) {
                        (true, Action::Toggle(_)) => Some(Action::Review),
                        (true, action)
                        | (false, action @ (Action::ChooseRootFs(_) | Action::Toggle(_))) => {
                            Some(action)
                        }
                        _ => None,
                    }
                } else {
                    if let Some(index) =
                        widgets::navigate(key.code, self.options.focus, menu.len(), available)
                    {
                        self.options.focus = index;
                    }
                    None
                }
            }
            Page::Install => match key.code {
                KeyCode::PageUp => Some(Action::Scroll(LogMotion::Older)),
                KeyCode::PageDown => Some(Action::Scroll(LogMotion::Newer)),
                KeyCode::Left => Some(Action::Scroll(LogMotion::Left)),
                KeyCode::Right => Some(Action::Scroll(LogMotion::Right)),
                KeyCode::Enter if enter => Some(Action::InstallDone),
                _ => None,
            },
            Page::Welcome => menu_key(&WELCOME, &mut self.cursor, key.code, enter),
            Page::Review => menu_key(&REVIEW, &mut self.cursor, key.code, enter),
            Page::Reboot => menu_key(&REBOOT, &mut self.cursor, key.code, enter),
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if !widgets::usable(area) {
            let area = below(area, area.height.saturating_sub(2) / 2);
            paragraph(
                frame,
                area,
                "Terminal too small. Enlarge it to at least 64 columns and 20 rows.",
                WARNING,
            );
            return;
        }
        let (title, footer, step): (Cow<'_, str>, _, _) = match self.page {
            Page::Welcome => (
                format!("{} Installer", self.config.branding.name).into(),
                "Up/Down move   Enter select   Esc quit",
                None,
            ),
            Page::Edition => (
                "Select Edition".into(),
                "Up/Down move   Enter select   Esc back",
                None,
            ),
            Page::Target => (
                self.edition_title("Target Drive"),
                "Up/Down move   Enter select   Ctrl-R rescan   Esc back",
                Some(0),
            ),
            Page::Identity => (
                "System Identity".into(),
                "Tab/Shift-Tab fields   Arrows edit   Enter continue   Esc back",
                Some(1),
            ),
            Page::Timezone => (
                "Time Zone".into(),
                "Type to filter   Tab switch focus   Enter select   Esc back",
                Some(2),
            ),
            Page::Options => (
                "System Options".into(),
                "Up/Down move   Space set option   Enter select   Esc back",
                Some(3),
            ),
            Page::Review => (
                self.edition_title("Review Installation"),
                "Up/Down move   Enter select   Esc back",
                Some(4),
            ),
            Page::Install => (
                format!("Installing {}", self.config.branding.name).into(),
                "PgUp/PgDn ↑↓   Left/Right ↔   Esc back/cancel",
                None,
            ),
            Page::Reboot => (
                "Installation Complete".into(),
                "Any key stops the countdown   Enter select",
                None,
            ),
        };
        let block = Block::bordered().title(Line::from(title).fg(ACCENT).bold());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [header, body, footer_area] = Layout::vertical([
            Constraint::Length(if step.is_some() { 2 } else { 1 }),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(inner);
        if let Some(active) = step {
            let mut rail = Vec::new();
            for (index, text) in ["Target", "Identity", "Time zone", "Options", "Review"]
                .into_iter()
                .enumerate()
            {
                if index != 0 {
                    rail.push(Span::raw("  ›  "));
                }
                rail.push(if index == active {
                    Span::from(text).fg(ACCENT).bold()
                } else if index < active {
                    Span::from(text).fg(Color::Green)
                } else {
                    Span::from(text).fg(MUTED)
                });
            }
            frame.render_widget(Line::from(rail), row(header, 0));
        }
        frame.render_widget(Line::from(footer).fg(MUTED), footer_area);
        match self.page {
            Page::Welcome => {
                let name = self.config.branding.name.as_str();
                let brand = match self
                    .image
                    .as_ref()
                    .and_then(|image| image.version.as_deref())
                {
                    Some(version) => Cow::Owned(format!("{name} {}", terminal_text(version))),
                    None => Cow::Borrowed(name),
                };
                frame.render_widget(Line::from(brand).fg(ACCENT), row(body, 0));
                frame.render_widget(
                    Line::from(match &self.image {
                        Some(image) => format!("Image: {}", image.display_reference()),
                        None => "Choose an edition before selecting a drive.".into(),
                    }),
                    row(body, 1),
                );
                menu(frame, below(body, 3), &WELCOME, self.cursor);
            }
            Page::Edition => {
                let (message, color) = match &self.edition_error {
                    Some(error) => (terminal_text(error), ERROR),
                    None => (self.editions[self.cursor].description.clone(), ACCENT),
                };
                paragraph(frame, Rect { height: 3, ..body }, message, color);
                widgets::rows(
                    frame,
                    below(body, 4),
                    self.editions.len(),
                    Some(self.cursor),
                    |index| Line::from(self.editions[index].name.as_str()),
                );
            }
            Page::Target => self.draw_target(frame, body),
            Page::Identity => self.identity.draw(frame, body),
            Page::Timezone => self.zones.draw(frame, body),
            Page::Options => self.draw_options(frame, body),
            Page::Review => self.draw_review(frame, body),
            Page::Install => {
                if let Some(install) = &self.installation {
                    install.draw(frame, body);
                }
            }
            Page::Reboot => {
                frame.render_widget(
                    Line::from(format!(
                        "{} is installed on {}.",
                        self.config.branding.name,
                        self.installed_drive.as_deref().unwrap_or("the target disk")
                    )),
                    row(body, 0),
                );
                frame.render_widget(
                    Line::from("Remove the installation media when rebooting."),
                    row(body, 1),
                );
                let countdown = self.reboot_at.map_or_else(
                    || "Automatic reboot cancelled.".into(),
                    |deadline| {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let seconds =
                            remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
                        format!("Automatic reboot in {seconds} seconds")
                    },
                );
                frame.render_widget(Line::from(countdown).fg(ACCENT), row(body, 2));
                menu(frame, below(body, 4), &REBOOT, self.cursor);
            }
        }
        if let Some(modal) = self.modal {
            self.draw_modal(frame, modal);
        }
    }

    fn edition_title(&self, title: &'static str) -> Cow<'_, str> {
        match self.editions.get(self.edition_index) {
            Some(edition) => format!("{title} — {}", edition.name).into(),
            None => title.into(),
        }
    }

    fn disk_available(&self, index: usize) -> bool {
        let disk = &self.scan.disks[index];
        disk.unavailable.is_none() && disk.size >= self.minimum
    }

    fn draw_target(&self, frame: &mut Frame<'_>, area: Rect) {
        if self.scan.worker.is_some() {
            frame.render_widget(Line::from("Scanning for target disks..."), row(area, 0));
        } else if let Some(error) = &self.scan.error {
            paragraph(
                frame,
                area,
                format!(
                    "Disk scan failed: {}. Press Ctrl-R to retry.",
                    terminal_text(error)
                ),
                ERROR,
            );
        } else if self.scan.disks.is_empty() {
            frame.render_widget(
                Line::from("No target disks found. Press Ctrl-R to rescan."),
                row(area, 0),
            );
        } else {
            paragraph(
                frame,
                Rect { height: 2, ..area },
                "Everything on the selected disk is erased. Disks in use cannot be selected.",
                WARNING,
            );
            let len = self.scan.disks.len();
            let selected = widgets::selection(self.cursor, len, |index| self.disk_available(index));
            widgets::rows(frame, below(area, 3), len, selected, |index| {
                let disk = &self.scan.disks[index];
                let mut text = format!(
                    "{}  {:>10}  {}  {}",
                    terminal_text(&disk.path.to_string_lossy()),
                    size(disk.size),
                    terminal_text(disk.transport.as_deref().unwrap_or("-")),
                    terminal_text(&disk.model)
                );
                if let Some(reason) = disk.unavailable.as_deref().map(terminal_text).or_else(|| {
                    (disk.size < self.minimum).then(|| format!("needs {}", size(self.minimum)))
                }) {
                    text.push_str(" — ");
                    text.push_str(&reason);
                    Line::from(text).fg(MUTED)
                } else {
                    Line::from(text)
                }
            });
        }
    }

    fn option_menu(&self) -> Vec<(Cow<'static, str>, Option<Action>)> {
        let options = &self.options;
        let fits = self.disk().is_some_and(|disk| options.fits(disk.size));
        let swap_note = match &options.swap {
            Ok(_) if fits => String::new(),
            Ok(plan) => format!(" (needs {} disk)", size(plan.required)),
            Err(_) => " (unavailable)".into(),
        };
        let mut rows = Vec::new();
        for root_fs in [RootFs::Ext4, RootFs::Xfs] {
            rows.push((
                format!(
                    "[{}] Root: {}",
                    check(options.root_fs == Some(root_fs)),
                    root_fs.name()
                )
                .into(),
                Some(Action::ChooseRootFs(root_fs)),
            ));
        }
        rows.extend([
            (
                format!(
                    "[{}] Secure Boot — enroll firmware keys{}",
                    check(options.enroll),
                    if options.setup_mode() {
                        ""
                    } else {
                        " (unavailable)"
                    }
                )
                .into(),
                options
                    .setup_mode()
                    .then_some(Action::Toggle(BootOption::SecureBoot)),
            ),
            (
                format!(
                    "[{}] Hibernate — enable disk-backed resume{swap_note}",
                    check(options.selected_swap().is_some())
                )
                .into(),
                fits.then_some(Action::Toggle(BootOption::Hibernate)),
            ),
            (
                "Continue — proceed to review".into(),
                options.root_fs.is_some().then_some(Action::Review),
            ),
        ]);
        if !options.setup_mode() {
            rows.push(("Reboot to firmware settings".into(), Some(Action::Firmware)));
        }
        rows.push(("Back — return to the time zone".into(), Some(Action::Back)));
        rows
    }

    fn draw_options(&self, frame: &mut Frame<'_>, area: Rect) {
        let note = match &self.options.firmware {
            Ok(Some(true)) if self.options.enroll => format!(
                "{} will enroll its own Secure Boot keys.",
                self.config.branding.name
            )
            .into(),
            Ok(Some(true)) => Cow::Borrowed("Secure Boot enrollment is off."),
            Ok(Some(false)) => "To enroll Secure Boot keys, put the firmware in Setup Mode.".into(),
            Ok(None) => "Firmware Setup Mode could not be detected.".into(),
            Err(error) => format!(
                "Firmware Setup Mode unavailable: {}",
                terminal_text(&format!("{error:#}"))
            )
            .into(),
        };
        paragraph(frame, Rect { height: 2, ..area }, note, WARNING);
        let menu = self.option_menu();
        let selected = widgets::selection(self.options.focus, menu.len(), |index| {
            menu[index].1.is_some()
        });
        widgets::rows(frame, below(area, 3), menu.len(), selected, |index| {
            let (text, action) = &menu[index];
            let line = Line::from(text.as_ref());
            if action.is_none() {
                line.fg(MUTED)
            } else {
                line
            }
        });
        if let Err(error) = &self.options.swap {
            paragraph(
                frame,
                below(area, 10),
                format!(
                    "Hibernate unavailable: {}",
                    terminal_text(&error.to_string())
                ),
                WARNING,
            );
        }
    }

    fn draw_review(&self, frame: &mut Frame<'_>, area: Rect) {
        frame.render_widget(
            Line::from("Nothing has been written yet. Starting erases the target disk.")
                .fg(WARNING),
            row(area, 0),
        );
        let identity = &self.config.identity;
        let hibernate = self.options.selected_swap().map_or_else(
            || "Disabled (zram)".into(),
            |bytes| format!("Enabled ({} swap)", size(bytes.get())),
        );
        let (target, model) = self.disk().map_or_else(
            || (String::new(), String::new()),
            |disk| {
                (
                    format!(
                        "{} ({})",
                        terminal_text(&disk.path.to_string_lossy()),
                        size(disk.size)
                    ),
                    terminal_text(&disk.model),
                )
            },
        );
        for (index, (name, value)) in [
            ("Target disk", target.as_str()),
            ("Disk model", &model),
            (
                "Root filesystem",
                self.options.root_fs.map_or("—", RootFs::name),
            ),
            ("Hostname", self.identity.hostname.value().trim()),
            ("User name", self.identity.username.value().trim()),
            ("Shell", self.identity.shell),
            ("Language", self.identity.locale_label().as_ref()),
            (
                "Keyboard / zone",
                &format!("{} / {}", identity.keymap, identity.timezone),
            ),
            (
                "Secure Boot",
                if self.options.enroll {
                    "Enroll keys"
                } else {
                    "Do not enroll keys"
                },
            ),
            ("Hibernate", &hibernate),
        ]
        .into_iter()
        .enumerate()
        {
            let rect = label(frame, row(area, index as u16 + 1), name, false);
            frame.render_widget(Line::from(value), rect);
        }
        widgets::rows(
            frame,
            below(area, 13),
            REVIEW.len(),
            Some(self.cursor),
            |index| {
                let line = Line::from(REVIEW[index].0);
                if index == 1 { line.fg(WARNING) } else { line }
            },
        );
    }

    fn draw_modal(&self, frame: &mut Frame<'_>, modal: Modal) {
        let (title, text, buttons) = match modal {
            Modal::Erase => {
                let disk = self.disk().map_or_else(
                    || "the target disk".into(),
                    |disk| terminal_text(&disk.path.to_string_lossy()),
                );
                ("Wipe target disk?", format!("All data on {disk} will be destroyed when you start installation. Nothing will be written yet.").into(), ["No", "Yes"])
            }
            Modal::Reboot => (
                "Reboot now?",
                "The machine will reboot immediately.".into(),
                ["No", "Yes"],
            ),
            Modal::Firmware => (
                "Reboot to firmware settings?",
                "The machine will reboot into the firmware setup menu.".into(),
                ["No", "Yes"],
            ),
            Modal::Cancel => (
                "Cancel installation?",
                "The installer will stop before writing to the target drive.".into(),
                ["No", "Yes"],
            ),
            Modal::Failure => (
                "Installation failed",
                Cow::Borrowed(
                    self.installation
                        .as_ref()
                        .and_then(|install| install.error())
                        .unwrap_or("Installation could not start."),
                ),
                ["View log", "Back to start"],
            ),
        };
        let area = frame
            .area()
            .centered(Constraint::Length(58), Constraint::Length(10));
        frame.render_widget(Clear, area);
        let block = Block::bordered().title(Line::from(title).fg(WARNING).bold());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [text_area, actions] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
        paragraph(frame, text_area, text, Color::Reset);
        let buttons = buttons
            .into_iter()
            .enumerate()
            .flat_map(|(index, button)| {
                [
                    Span::raw("  "),
                    if index == usize::from(self.modal_confirm) {
                        Span::styled(button, HIGHLIGHT)
                    } else {
                        Span::raw(button)
                    },
                ]
            })
            .collect::<Vec<_>>();
        frame.render_widget(Line::from(buttons), actions);
    }
}

fn cycle(index: usize, len: usize, key: KeyCode) -> usize {
    if matches!(key, KeyCode::Left | KeyCode::Up) {
        (index + len - 1) % len
    } else {
        (index + 1) % len
    }
}

fn menu_key(
    menu: &[(&str, Action)],
    cursor: &mut usize,
    key: KeyCode,
    enter: bool,
) -> Option<Action> {
    if enter {
        return menu.get(*cursor).map(|row| row.1);
    }
    if let Some(index) = widgets::navigate(key, *cursor, menu.len(), |_| true) {
        *cursor = index;
    }
    None
}

fn menu(frame: &mut Frame<'_>, area: Rect, menu: &[(&str, Action)], selected: usize) {
    widgets::rows(frame, area, menu.len(), Some(selected), |index| {
        Line::from(menu[index].0)
    });
}

fn label(frame: &mut Frame<'_>, area: Rect, name: &str, focused: bool) -> Rect {
    let [label, value] =
        Layout::horizontal([Constraint::Length(17), Constraint::Min(0)]).areas(area);
    let mut line = Line::from(name);
    if focused {
        line = line.fg(ACCENT).bold();
    }
    frame.render_widget(line, label);
    value
}

fn row(area: Rect, index: u16) -> Rect {
    let area = below(area, index);
    Rect {
        height: area.height.min(1),
        ..area
    }
}

fn below(area: Rect, rows: u16) -> Rect {
    let rows = rows.min(area.height);
    Rect {
        y: area.y + rows,
        height: area.height - rows,
        ..area
    }
}

fn paragraph<'a>(
    frame: &mut Frame<'_>,
    area: Rect,
    text: impl Into<ratatui::text::Text<'a>>,
    color: Color,
) {
    frame.render_widget(
        Paragraph::new(text).fg(color).wrap(Wrap { trim: true }),
        area,
    );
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
