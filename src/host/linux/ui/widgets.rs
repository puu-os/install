// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zeroize::Zeroizing;

pub(super) const ACCENT: Color = Color::LightCyan;
pub(super) const MUTED: Color = Color::DarkGray;
pub(super) const WARNING: Color = Color::LightYellow;
pub(super) const ERROR: Color = Color::LightRed;
pub(super) const HIGHLIGHT: Style = Style::new().fg(Color::Black).bg(ACCENT);

pub(super) fn usable(area: Rect) -> bool {
    area.width >= 64 && area.height >= 20
}

pub(super) fn selection(
    index: usize,
    len: usize,
    enabled: impl Fn(usize) -> bool,
) -> Option<usize> {
    if index < len && enabled(index) {
        Some(index)
    } else {
        (0..len).find(|&index| enabled(index))
    }
}

pub(super) fn navigate(
    key: KeyCode,
    index: usize,
    len: usize,
    enabled: impl Fn(usize) -> bool,
) -> Option<usize> {
    let current = selection(index, len, &enabled)?;
    let next = match key {
        KeyCode::Home => (0..len).find(|&index| enabled(index)),
        KeyCode::End => (0..len).rfind(|&index| enabled(index)),
        KeyCode::Up => (0..current).rfind(|&index| enabled(index)),
        KeyCode::Down => (current + 1..len).find(|&index| enabled(index)),
        _ => return None,
    };
    Some(next.unwrap_or(current))
}

pub(super) fn rows<'a>(
    frame: &mut Frame<'_>,
    area: Rect,
    len: usize,
    selected: Option<usize>,
    mut row: impl FnMut(usize) -> Line<'a>,
) {
    let height = usize::from(area.height);
    let start = selected
        .unwrap_or_default()
        .saturating_sub(height / 2)
        .min(len.saturating_sub(height));
    for (y, index) in (start..len).take(height).enumerate() {
        let rect = Rect {
            y: area.y + y as u16,
            height: 1,
            ..area
        };
        let mut line = row(index);
        if Some(index) == selected {
            frame.buffer_mut().set_style(rect, HIGHLIGHT);
            line = line.style(HIGHLIGHT);
        }
        frame.render_widget(line, rect);
    }
}

#[derive(Default)]
pub(super) struct Editor {
    value: Zeroizing<String>,
    cursor: usize,
}

impl Editor {
    pub(super) fn new(value: String) -> Self {
        Self {
            cursor: value.len(),
            value: Zeroizing::new(value),
        }
    }

    pub(super) fn take(&mut self) -> Zeroizing<String> {
        self.cursor = 0;
        std::mem::take(&mut self.value)
    }

    pub(super) fn value(&self) -> &str {
        &self.value
    }

    fn previous(&self) -> usize {
        self.value[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.value[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |next| self.cursor + next.len())
    }

    fn replace(&mut self, start: usize, end: usize, replacement: &str) {
        let len = self.value.len() - (end - start) + replacement.len();
        let capacity = self.value.capacity();
        if start != end || len > capacity {
            // Avoid leaving deleted bytes behind or reallocating a secret in place.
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
        self.cursor = if cursor == self.value.len() {
            cursor
        } else {
            self.value
                .grapheme_indices(true)
                .find(|(index, _)| *index >= cursor)
                .map_or(self.value.len(), |(index, _)| index)
        };
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char(ch)
                if !ch.is_control() && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
            {
                let mut encoded = Zeroizing::new([0; 4]);
                self.replace(self.cursor, self.cursor, ch.encode_utf8(&mut encoded[..]));
            }
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.value.len(),
            KeyCode::Backspace => self.replace(self.previous(), self.cursor, ""),
            KeyCode::Delete => self.replace(self.cursor, self.next(), ""),
            _ => return false,
        }
        true
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect, focused: bool, masked: bool) {
        if area.is_empty() {
            return;
        }
        let before = &self.value[..self.cursor];
        let width = if masked {
            before.graphemes(true).count()
        } else {
            before.width()
        };
        let columns = usize::from(area.width);
        let offset = width.saturating_sub(columns - 1);
        let mut column = 0;
        for grapheme in self.value.graphemes(true) {
            let glyph = if masked { "•" } else { grapheme };
            let next = column + glyph.width();
            if column >= offset && next <= offset + columns {
                frame.buffer_mut().set_string(
                    area.x + (column - offset) as u16,
                    area.y,
                    glyph,
                    Style::default(),
                );
            }
            column = next;
            if column >= offset + columns {
                break;
            }
        }
        if focused {
            frame.set_cursor_position(Position::new(area.x + (width - offset) as u16, area.y));
        }
    }
}
