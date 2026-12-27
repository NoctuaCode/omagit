use std::ops::Range;

use ratatui::{
    Frame,
    crossterm::event::KeyCode,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::preview::safe_text;

#[derive(Default)]
pub(super) struct Preview {
    cursor: usize,
    anchor: Option<usize>,
    column: Option<usize>,
}

impl Preview {
    pub(super) fn selecting(&self) -> bool {
        self.anchor.is_some()
    }

    pub(super) fn clear_selection(&mut self) {
        self.anchor = None;
    }

    pub(super) fn copy_range(&self, value: &str) -> Range<usize> {
        self.selection(value)
            .unwrap_or_else(|| line_start(value, self.cursor)..line_end(value, self.cursor))
    }

    fn selection(&self, value: &str) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        Some(anchor.min(self.cursor)..next(value, anchor.max(self.cursor)))
    }

    pub(super) fn key(&mut self, value: &str, key: KeyCode) {
        match key {
            KeyCode::Char('v') => self.anchor = self.anchor.is_none().then_some(self.cursor),
            KeyCode::Left | KeyCode::Char('h') => self.move_to(
                value[..self.cursor]
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(index, _)| index),
            ),
            KeyCode::Right | KeyCode::Char('l') => self.move_to(next(value, self.cursor)),
            KeyCode::Home | KeyCode::Char('0') => self.move_to(line_start(value, self.cursor)),
            KeyCode::End | KeyCode::Char('$') => self.move_to(line_end(value, self.cursor)),
            KeyCode::Up | KeyCode::Char('k') => self.move_vertical(value, false),
            KeyCode::Down | KeyCode::Char('j') => self.move_vertical(value, true),
            KeyCode::PageUp | KeyCode::PageDown => {
                for _ in 0..5 {
                    self.move_vertical(value, key == KeyCode::PageDown);
                }
            }
            _ => (),
        }
    }

    fn move_to(&mut self, cursor: usize) {
        self.cursor = cursor;
        self.column = None;
    }

    fn move_vertical(&mut self, value: &str, down: bool) {
        let start = line_start(value, self.cursor);
        let destination = if down {
            let Some(offset) = value[self.cursor..].find('\n') else {
                return;
            };
            self.cursor + offset + 1
        } else {
            if start == 0 {
                return;
            }
            line_start(value, start - 1)
        };
        let column = *self
            .column
            .get_or_insert_with(|| value[start..self.cursor].graphemes(true).count());
        let end = line_end(value, destination);
        self.cursor = value[destination..end]
            .grapheme_indices(true)
            .nth(column)
            .map_or(end, |(index, _)| destination + index);
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        value: &str,
        base: Style,
        highlight: Style,
    ) {
        if area.is_empty() {
            return;
        }
        let row = value[..self.cursor]
            .bytes()
            .filter(|&byte| byte == b'\n')
            .count();
        let top = row
            .saturating_add(1)
            .saturating_sub(usize::from(area.height));
        let before = safe_text(&value.as_bytes()[line_start(value, self.cursor)..self.cursor]);
        let caret = next(value, self.cursor);
        let width = safe_text(value[self.cursor..caret].as_bytes())
            .width()
            .max(1);
        let left = (before.width() + width).saturating_sub(usize::from(area.width));
        let selection = self.selection(value);
        let mut offset = 0;
        let lines = value
            .split('\n')
            .enumerate()
            .filter_map(|(index, raw)| {
                let start = offset;
                offset += raw.len() + 1;
                (index >= top).then(|| {
                    let line = if start + raw.len() < value.len() {
                        raw.strip_suffix('\r').unwrap_or(raw)
                    } else {
                        raw
                    };
                    let end = start + line.len();
                    let mut cuts = [start, end, end, end, end, end];
                    if let Some(range) = &selection {
                        cuts[2] = range.start.clamp(start, end);
                        cuts[3] = range.end.clamp(start, end);
                    }
                    cuts[4] = self.cursor.clamp(start, end);
                    cuts[5] = caret.clamp(start, end);
                    cuts.sort_unstable();
                    let mut spans = cuts
                        .windows(2)
                        .filter_map(|pair| {
                            let [a, b] = [pair[0], pair[1]];
                            if a == b {
                                return None;
                            }
                            let style = if a == self.cursor {
                                base.add_modifier(Modifier::REVERSED)
                            } else if selection.as_ref().is_some_and(|range| range.contains(&a)) {
                                highlight
                            } else {
                                base
                            };
                            Some(Span::styled(safe_text(value[a..b].as_bytes()), style))
                        })
                        .collect::<Vec<_>>();
                    if self.cursor == end && index == row {
                        spans.push(Span::styled(" ", base.add_modifier(Modifier::REVERSED)));
                    }
                    Line::from(spans)
                })
            })
            .take(usize::from(area.height))
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(lines).scroll((0, left.min(usize::from(u16::MAX)) as u16)),
            area,
        );
    }
}

fn next(value: &str, cursor: usize) -> usize {
    cursor + value[cursor..].graphemes(true).next().map_or(0, str::len)
}

fn line_start(value: &str, cursor: usize) -> usize {
    value[..cursor].rfind('\n').map_or(0, |offset| offset + 1)
}

fn line_end(value: &str, cursor: usize) -> usize {
    let Some(offset) = value[cursor..].find('\n') else {
        return value.len();
    };
    let end = cursor + offset;
    end - usize::from(end > 0 && value.as_bytes()[end - 1] == b'\r')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_preview_copies_current_line_or_a_grapheme_selection() {
        let value = "aé🐈\r\nsecond\nthird";
        let mut preview = Preview::default();
        assert_eq!(&value[preview.copy_range(value)], "aé🐈");
        preview.key(value, KeyCode::Right);
        preview.key(value, KeyCode::Char('v'));
        preview.key(value, KeyCode::Down);
        assert_eq!(&value[preview.copy_range(value)], "é🐈\r\nse");
        preview.clear_selection();
        assert_eq!(&value[preview.copy_range(value)], "second");
        preview.key(value, KeyCode::Char('v'));
        preview.key(value, KeyCode::Left);
        assert_eq!(&value[preview.copy_range(value)], "se");
    }
}
