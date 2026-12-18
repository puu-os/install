// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use cursive::align::HAlign;
use cursive::direction::Direction;
use cursive::event::{Event, EventResult, Key};
use cursive::theme::{BaseColor, Color, ColorStyle, Effect, Style};
use cursive::utils::markup::StyledString;
use cursive::view::{CannotFocus, Resizable, View, ViewWrapper};
use cursive::views::{LinearLayout, Panel, SelectView, TextView};
use cursive::{Cursive, Printer, Vec2, wrap_impl};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zeroize::Zeroizing;

pub(super) const ACCENT: Color = Color::Light(BaseColor::Cyan);
pub(super) const MUTED: Color = Color::Light(BaseColor::Black);
pub(super) const WARNING: Color = Color::Light(BaseColor::Yellow);
pub(super) const ERROR: Color = Color::Light(BaseColor::Red);
pub(super) const MIN_SIZE: Vec2 = Vec2::new(64, 20);

pub(super) struct Chrome {
    view: Panel<LinearLayout>,
    size: Vec2,
}

impl Chrome {
    pub(super) fn new(
        title: &str,
        subtitle: &str,
        footer: &str,
        step: Option<usize>,
        body: impl View,
    ) -> Self {
        let mut layout = LinearLayout::vertical().child(
            LinearLayout::horizontal()
                .child(
                    TextView::new(StyledString::styled(
                        title,
                        Style::from(ACCENT).combine(Effect::Bold),
                    ))
                    .full_width(),
                )
                .child(TextView::new(StyledString::styled(subtitle, MUTED)).h_align(HAlign::Right)),
        );
        if let Some(active) = step {
            let mut rail = StyledString::new();
            for (index, label) in ["Target", "Identity", "Time zone", "Options", "Review"]
                .into_iter()
                .enumerate()
            {
                if index != 0 {
                    rail.append_plain("  ›  ");
                }
                rail.append_styled(
                    label,
                    match index.cmp(&active) {
                        std::cmp::Ordering::Less => Style::from(Color::Light(BaseColor::Green)),
                        std::cmp::Ordering::Equal => Style::from(ACCENT).combine(Effect::Bold),
                        std::cmp::Ordering::Greater => Style::from(MUTED),
                    },
                );
            }
            layout.add_child(TextView::new(rail));
        }
        layout.add_child(TextView::new(""));
        layout.add_child(body.full_screen());
        layout.add_child(TextView::new(StyledString::styled(footer, MUTED)));
        Self {
            view: Panel::new(layout),
            size: Vec2::zero(),
        }
    }
}

impl ViewWrapper for Chrome {
    wrap_impl!(self.view: Panel<LinearLayout>);

    fn wrap_layout(&mut self, size: Vec2) {
        self.size = size;
        self.view.layout(size);
    }

    fn wrap_draw(&self, printer: &Printer) {
        if self.size.x < MIN_SIZE.x || self.size.y < MIN_SIZE.y {
            let row = self.size.y / 2;
            printer.print(
                (0, row.saturating_sub(1)),
                "Terminal too small: 64x20 is the minimum.",
            );
            printer.print((0, row), "Please enlarge the terminal window.");
        } else {
            self.view.draw(printer);
        }
    }

    fn wrap_on_event(&mut self, event: Event) -> EventResult {
        if self.size.x < MIN_SIZE.x || self.size.y < MIN_SIZE.y {
            EventResult::Ignored
        } else {
            self.view.on_event(event)
        }
    }
}

pub(super) struct Menu<T: Send + Sync + 'static> {
    view: SelectView<Option<T>>,
}

impl<T: Send + Sync + 'static> Menu<T> {
    pub(super) fn new(on_submit: impl Fn(&mut Cursive, &T) + Send + Sync + 'static) -> Self {
        Self {
            view: SelectView::<Option<T>>::new().on_submit(move |root, selected| {
                if let Some(value) = selected {
                    on_submit(root, value);
                }
            }),
        }
    }

    pub(super) fn add(&mut self, text: impl Into<StyledString>, value: Option<T>) {
        let mut text = text.into();
        if value.is_none() {
            text = StyledString::styled(text.source(), MUTED);
        }
        self.view.add_item(text, value);
        if self.view.selection().is_some_and(|item| item.is_none()) {
            self.move_selection(Key::Home);
        }
    }

    pub(super) fn select(&mut self, index: usize) {
        if self.enabled(index) {
            self.view.set_selection(index);
        }
    }

    pub(super) fn selected(&self) -> Option<usize> {
        self.view.selected_id().filter(|index| self.enabled(*index))
    }

    pub(super) fn value(&self) -> Option<&T> {
        let (_, item) = self.view.get_item(self.view.selected_id()?)?;
        item.as_ref()
    }

    fn enabled(&self, index: usize) -> bool {
        self.view
            .get_item(index)
            .is_some_and(|(_, item)| item.is_some())
    }

    fn move_selection(&mut self, key: Key) {
        let current = self.view.selected_id().unwrap_or_default();
        let next = match key {
            Key::Home => (0..self.view.len()).find(|&index| self.enabled(index)),
            Key::End => (0..self.view.len())
                .rev()
                .find(|&index| self.enabled(index)),
            Key::Up => (0..current).rev().find(|&index| self.enabled(index)),
            Key::Down => {
                (current.saturating_add(1)..self.view.len()).find(|&index| self.enabled(index))
            }
            _ => None,
        };
        if let Some(index) = next {
            self.view.set_selection(index);
        }
    }
}

impl<T: Send + Sync + 'static> ViewWrapper for Menu<T> {
    wrap_impl!(self.view: SelectView<Option<T>>);

    fn wrap_on_event(&mut self, event: Event) -> EventResult {
        if let Event::Key(key @ (Key::Up | Key::Down | Key::Home | Key::End)) = event {
            self.move_selection(key);
            EventResult::Consumed(None)
        } else {
            self.view.on_event(event)
        }
    }
}

// Cursive's EditView stores its contents in shared Strings, even in secret mode.
pub(super) struct SecretEdit {
    value: Zeroizing<String>,
    cursor: usize,
    reveal: bool,
}

impl SecretEdit {
    pub(super) fn new(value: Zeroizing<String>, reveal: bool) -> Self {
        Self {
            cursor: value.len(),
            value,
            reveal,
        }
    }

    pub(super) fn reveal(&mut self, show: bool) {
        self.reveal = show;
    }

    pub(super) fn take(&mut self) -> Zeroizing<String> {
        self.cursor = 0;
        std::mem::take(&mut self.value)
    }

    pub(super) fn value(&self) -> &str {
        &self.value
    }

    fn previous(&self) -> usize {
        self.value
            .get(..self.cursor)
            .and_then(|text| {
                text.grapheme_indices(true)
                    .next_back()
                    .map(|(index, _)| index)
            })
            .unwrap_or_default()
    }

    fn next(&self) -> usize {
        self.value
            .get(self.cursor..)
            .and_then(|text| text.graphemes(true).next())
            .map_or(self.cursor, |next| self.cursor + next.len())
    }

    fn replace(&mut self, start: usize, end: usize, replacement: &str) {
        let len = self.value.len() - (end - start) + replacement.len();
        if start != end || len > self.value.capacity() {
            // Zero the old allocation instead of freeing it or leaving deleted bytes behind.
            let capacity = self.value.capacity();
            let capacity = if len > capacity {
                capacity.saturating_mul(2).max(32).max(len)
            } else {
                capacity
            };
            let mut value = Zeroizing::new(String::with_capacity(capacity));
            value.push_str(&self.value[..start]);
            value.push_str(replacement);
            value.push_str(&self.value[end..]);
            self.value = value;
        } else {
            self.value.insert_str(start, replacement);
        }
        let cursor = start + replacement.len();
        if cursor == self.value.len() {
            self.cursor = cursor;
            return;
        }
        self.cursor = self
            .value
            .grapheme_indices(true)
            .find(|(index, _)| *index >= cursor)
            .map_or(self.value.len(), |(index, _)| index);
    }
}

impl View for SecretEdit {
    fn draw(&self, printer: &Printer) {
        let columns = printer.size.x;
        if columns == 0 {
            return;
        }
        let before = self.value.get(..self.cursor).unwrap_or_default();
        let width = if self.reveal {
            before.width()
        } else {
            before.graphemes(true).count()
        };
        let offset = width.saturating_sub(columns - 1);
        let mut column = 0;
        for grapheme in self.value.graphemes(true) {
            let glyph = if self.reveal { grapheme } else { "•" };
            let next = column + glyph.width();
            if column >= offset && next <= offset + columns {
                printer.print((column - offset, 0), glyph);
            }
            column = next;
            if column >= offset + columns {
                break;
            }
        }
        if printer.focused {
            printer.with_color(ColorStyle::highlight(), |printer| {
                let glyph = self
                    .value
                    .get(self.cursor..)
                    .and_then(|text| text.graphemes(true).next());
                let glyph = match glyph {
                    Some(glyph) if self.reveal && width - offset + glyph.width() <= columns => {
                        glyph
                    }
                    Some(_) if !self.reveal => "•",
                    _ => " ",
                };
                printer.print((width - offset, 0), glyph);
            });
        }
    }

    fn required_size(&mut self, constraint: Vec2) -> Vec2 {
        Vec2::new(constraint.x, 1)
    }

    fn take_focus(&mut self, _: Direction) -> Result<EventResult, CannotFocus> {
        Ok(EventResult::Consumed(None))
    }

    fn on_event(&mut self, event: Event) -> EventResult {
        match event {
            Event::Char(ch) if !ch.is_control() => {
                self.replace(
                    self.cursor,
                    self.cursor,
                    ch.encode_utf8(&mut Zeroizing::new([0; 4])[..]),
                );
            }
            Event::Key(Key::Left) => self.cursor = self.previous(),
            Event::Key(Key::Right) => self.cursor = self.next(),
            Event::Key(Key::Home) => self.cursor = 0,
            Event::Key(Key::End) => self.cursor = self.value.len(),
            Event::Key(Key::Backspace) => {
                self.replace(self.previous(), self.cursor, "");
            }
            Event::Key(Key::Del) => {
                self.replace(self.cursor, self.next(), "");
            }
            _ => return EventResult::Ignored,
        }
        EventResult::Consumed(None)
    }
}
