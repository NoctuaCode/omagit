use std::{borrow::Cow, io::Write, ops::Range, path::Path};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
};

use crate::{
    config::Settings,
    desktop::{Palette, mix},
    ui::panel_search::PanelMatches,
    workspace::{Patch, path_label},
};

pub struct Preview {
    patches: Vec<Patch>,
    rows: Vec<Row>,
    hunks: Vec<Hunk>,
    number_width: u16,
    layout_key: Option<(u16, bool)>,
    offsets: Vec<usize>,
}

struct Row {
    patch: usize,
    content: Content,
}

enum Content {
    File,
    /// Layer title with its removed/added line counts.
    Section([usize; 2]),
    Header(Range<usize>, bool),
    Pair([Option<Line>; 2]),
}

struct Line {
    text: Range<usize>,
    number: usize,
    sign: u8,
}

/// One `@@` block; `header` is its file preamble, so `header + body` is a patch `git apply` accepts.
struct Hunk {
    patch: usize,
    /// First row shown with the hunk: its file or layer title when it opens one.
    top: usize,
    row: usize,
    end: usize,
    header: Option<Range<usize>>,
    body: Range<usize>,
}

impl Preview {
    pub fn new(patches: Vec<Patch>) -> Self {
        let mut rows = Vec::new();
        let mut hunks = Vec::new();
        let mut max_number = 1;
        let mut file: Option<&Path> = None;
        for (patch, Patch { path, bytes, .. }) in patches.iter().enumerate() {
            if bytes.is_empty() {
                continue;
            }
            let top = rows.len();
            if file != Some(path.as_path()) {
                file = Some(path);
                rows.push(Row {
                    patch,
                    content: Content::File,
                });
            }
            let section = rows.len();
            rows.push(Row {
                patch,
                content: Content::Section([0; 2]),
            });
            let first = hunks.len();
            let counts = parse_patch(bytes, patch, &mut rows, &mut hunks, &mut max_number);
            rows[section].content = Content::Section(counts);
            if let Some(hunk) = hunks.get_mut(first) {
                hunk.top = top;
            }
        }
        Self {
            patches,
            rows,
            hunks,
            number_width: (max_number.ilog10() + 1) as u16,
            layout_key: None,
            offsets: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.visual_row(self.rows.len())
    }

    fn visual_row(&self, row: usize) -> usize {
        self.offsets.get(row).copied().unwrap_or(row)
    }

    pub(crate) fn logical_row(&self, scroll: usize) -> usize {
        if self.offsets.is_empty() {
            scroll.min(self.rows.len())
        } else {
            self.offsets.partition_point(|&offset| offset <= scroll) - 1
        }
    }

    fn pane_widths(width: u16, stacked: bool) -> [u16; 2] {
        if stacked {
            [width; 2]
        } else {
            [width / 2, width - width / 2 - u16::from(width >= 3)]
        }
    }

    fn gutter_width(&self, width: u16, line: &Line) -> u16 {
        if line.sign == b'\\' || width <= 1 {
            0
        } else if width > self.number_width + 3 {
            self.number_width + 2
        } else {
            1
        }
    }

    fn paired_lines<'a>(
        &self,
        old: &'a Option<Line>,
        new: &'a Option<Line>,
        widths: [u16; 2],
    ) -> [Option<&'a Line>; 2] {
        [
            old.as_ref(),
            new.as_ref()
                .or_else(|| (widths[0] == 0).then_some(old.as_ref()).flatten()),
        ]
    }

    pub(crate) fn layout(&mut self, area: Rect, stacked: bool, scroll: usize) -> usize {
        let stacked = area.height >= 2 && (stacked || area.width == 1);
        let widths = Self::pane_widths(area.width, stacked);
        if self.layout_key == Some((area.width, stacked)) {
            return scroll;
        }
        let row = self.logical_row(scroll);
        let continuation = scroll.saturating_sub(self.visual_row(row));
        self.layout_key = Some((area.width, stacked));
        self.offsets.clear();
        self.offsets.push(0);
        let mut offset = 0;
        for row in &self.rows {
            let patch = &self.patches[row.patch];
            let height = match &row.content {
                Content::File => {
                    wrapped(&format!(" {} ", path_label(&patch.path)), area.width).count()
                }
                Content::Header(range, _) => {
                    wrapped(&safe_text(&patch.bytes[range.clone()]), area.width).count()
                }
                Content::Section(counts) => {
                    wrapped(&section_text(patch, counts), area.width).count()
                }
                Content::Pair([old, new]) => self
                    .paired_lines(old, new, widths)
                    .into_iter()
                    .zip(widths)
                    .filter_map(|(line, width)| {
                        let line = line.filter(|_| width != 0)?;
                        let text = safe_text(&patch.bytes[line.text.clone()]);
                        Some(wrapped(&text, width - self.gutter_width(width, line)).count())
                    })
                    .max()
                    .unwrap_or(1),
            };
            offset += height.max(1);
            self.offsets.push(offset);
        }
        let start = self.visual_row(row);
        start
            + continuation.min(
                self.visual_row((row + 1).min(self.rows.len()))
                    .saturating_sub(start + 1),
            )
    }

    pub fn hunk_count(&self) -> usize {
        self.hunks.len()
    }

    pub(crate) fn match_hunks<'a>(&'a self, matches: &mut PanelMatches<'a>, offset: usize) {
        for (index, hunk) in self.hunks.iter().enumerate() {
            let patch = &self.patches[hunk.patch];
            let mut lines = patch.bytes[hunk.body.clone()].split(|&byte| byte == b'\n');
            let header = String::from_utf8_lossy(lines.next().unwrap_or_default());
            let label = Cow::Owned(format!("{} · {header}", path_label(&patch.path)));
            let lines = lines.filter_map(|line| match line {
                [b' ' | b'+' | b'-', text @ ..] => Some(String::from_utf8_lossy(text)),
                _ => None,
            });
            matches.add_best(offset + index, std::iter::once(label).chain(lines));
        }
    }

    pub(crate) fn hunk_line(&self, index: usize) -> usize {
        self.visual_row(self.hunks[index].row)
    }

    /// First hunk starting at or below `scroll`, else the last one.
    pub fn hunk_at(&self, scroll: usize) -> usize {
        self.hunks
            .iter()
            .position(|hunk| self.visual_row(hunk.row) >= scroll)
            .unwrap_or(self.hunks.len().saturating_sub(1))
    }

    /// Smallest scroll change that shows hunk `index` (its top when taller than `height`).
    pub fn reveal(&self, index: usize, scroll: usize, height: usize) -> usize {
        let Some(hunk) = self.hunks.get(index) else {
            return scroll;
        };
        let top = self.visual_row(hunk.top);
        let end = self.visual_row(hunk.end);
        if top < scroll {
            top
        } else if end > scroll + height {
            top.min(end - height)
        } else {
            scroll
        }
    }

    /// The patch a hunk belongs to and the single-hunk patch bytes to apply.
    pub fn hunk_patch(&self, index: usize) -> Option<(&Patch, Vec<u8>)> {
        let hunk = self.hunks.get(index)?;
        let patch = &self.patches[hunk.patch];
        let header = &patch.bytes[hunk.header.clone()?];
        Some((patch, [header, &patch.bytes[hunk.body.clone()]].concat()))
    }

    pub fn draw(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        settings: Settings,
        scroll: usize,
        selected: Option<usize>,
        palette: Palette,
    ) {
        let area = area.intersection(frame.area());
        if area.width == 0 || area.height == 0 || self.rows.is_empty() {
            return;
        }

        let stacked = area.height >= 2 && (settings.stacked || area.width == 1);
        let widths = Self::pane_widths(area.width, stacked);
        let (mut before, mut after) = if stacked {
            let height = area.height / 2;
            (
                Rect::new(area.x, area.y, area.width, height),
                Rect::new(area.x, area.bottom() - height, area.width, height),
            )
        } else {
            let [width, after_width] = widths;
            let gap = (area.width >= 3) as u16;
            (
                Rect::new(area.x, area.y, width, area.height),
                Rect::new(area.x + width + gap, area.y, after_width, area.height),
            )
        };

        let buf = frame.buffer_mut();
        let surface = palette.surface(settings.transparent);
        let base = Style::default().bg(surface).fg(palette.foreground);
        let tint = |color| base.bg(mix(surface, color, 48)).fg(color);
        let muted = base.fg(palette.muted);
        let heading = base.fg(palette.accent).add_modifier(Modifier::BOLD);
        let selected = selected
            .and_then(|index| self.hunks.get(index))
            .map(|hunk| hunk.row);
        buf.set_style(area, base);
        if before.height >= 2 {
            for (pane, title) in [(&mut before, "Before"), (&mut after, "After")] {
                buf.set_stringn(pane.x, pane.y, title, usize::from(pane.width), heading);
                pane.y += 1;
                pane.height -= 1;
            }
        }

        let height = usize::from(before.height);
        let start = scroll.min(self.len().saturating_sub(height));
        let first = self
            .offsets
            .partition_point(|&offset| offset <= start)
            .saturating_sub(1);
        for (index, row) in self.rows.iter().enumerate().skip(first) {
            let top = self.visual_row(index);
            if top >= start + height {
                break;
            }
            let end = self.visual_row(index + 1).min(start + height);
            let visible_top = top.max(start);
            let skip = visible_top - top;
            let offset = (visible_top - start) as u16;
            let visible = end - visible_top;
            let patch = &self.patches[row.patch];
            let bytes = &patch.bytes;
            let (text, style): (Cow<'_, str>, Style) = match &row.content {
                Content::File => (
                    format!(" {} ", path_label(&patch.path)).into(),
                    tint(palette.accent).add_modifier(Modifier::BOLD),
                ),
                Content::Section(counts) => (section_text(patch, counts).into(), heading),
                Content::Header(range, prominent) => {
                    let style = if selected == Some(index) {
                        base.bg(palette.accent).fg(palette.background)
                    } else if *prominent {
                        base.fg(palette.yellow)
                    } else {
                        muted
                    };
                    (safe_text(&bytes[range.clone()]), style)
                }
                Content::Pair([old, new]) => {
                    if !stacked && before.right() < after.x {
                        for y in before.y + offset..before.y + offset + visible as u16 {
                            buf.set_stringn(before.right(), y, "│", 1, muted);
                        }
                    }
                    let [old, new] = self.paired_lines(old, new, widths);
                    for (pane, line) in [(before, old), (after, new)] {
                        let Some(line) = line.filter(|_| pane.width != 0) else {
                            continue;
                        };
                        let y = pane.y + offset;
                        let width = usize::from(pane.width);
                        let (sign, style) = match line.sign {
                            b'\\' => ("", muted),
                            b'-' => ("-", tint(palette.red)),
                            b'+' => ("+", tint(palette.green)),
                            _ => (" ", base),
                        };
                        let gutter = self.gutter_width(pane.width, line);
                        let x = pane.x + gutter;
                        let text = safe_text(&bytes[line.text.clone()]);
                        for (i, part) in wrapped(&text, pane.width - gutter)
                            .skip(skip)
                            .take(visible)
                            .enumerate()
                        {
                            let y = y + i as u16;
                            buf.set_style(Rect::new(pane.x, y, pane.width, 1), style);
                            buf.set_stringn(x, y, part, usize::from(pane.width - gutter), style);
                        }
                        if skip != 0 || gutter == 0 {
                            continue;
                        }
                        let (x, _) = buf.set_stringn(pane.x, y, sign, width, style);
                        if pane.width > self.number_width + 3 {
                            let mut digits = [0; 20];
                            let capacity = digits.len();
                            let mut out = digits.as_mut_slice();
                            let _ = write!(
                                out,
                                "{:>width$}",
                                line.number,
                                width = usize::from(self.number_width)
                            );
                            let used = capacity - out.len();
                            if let Ok(number) = std::str::from_utf8(&digits[..used]) {
                                buf.set_stringn(x, y, number, width - 1, style.fg(palette.muted));
                            }
                        }
                    }
                    continue;
                }
            };
            for y in [Some(before.y + offset), stacked.then_some(after.y + offset)]
                .into_iter()
                .flatten()
            {
                for (i, part) in wrapped(&text, area.width)
                    .skip(skip)
                    .take(visible)
                    .enumerate()
                {
                    let y = y + i as u16;
                    buf.set_style(Rect::new(area.x, y, area.width, 1), style);
                    buf.set_stringn(area.x, y, part, usize::from(area.width), style);
                }
            }
        }
    }
}

fn section_text(patch: &Patch, [removed, added]: &[usize; 2]) -> String {
    format!("{}  +{added} -{removed}", patch.layer.title())
}

/// Split by terminal cells without breaking grapheme clusters or trimming indentation.
pub(crate) fn wrapped(text: &str, width: u16) -> impl Iterator<Item = &str> {
    let mut glyphs = text.grapheme_indices(true).peekable();
    let mut start = Some(0);
    let width = usize::from(width.max(1));
    std::iter::from_fn(move || {
        let from = start.take()?;
        let mut cells = 0;
        while let Some(&(index, glyph)) = glyphs.peek() {
            let size = glyph.width();
            if size > width && index == from {
                glyphs.next();
                start = glyphs.peek().map(|&(next, _)| next);
                return Some("�");
            }
            if cells + size > width {
                start = Some(index);
                return Some(&text[from..index]);
            }
            cells += size;
            glyphs.next();
        }
        Some(&text[from..])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn scrolls_to_wrapped_diff_tails_and_keeps_panes_aligned() {
        let mut preview = Preview::new(vec![Patch {
            path: "file".into(),
            layer: crate::workspace::Layer::Unstaged,
            bytes: "@@ -1,2 +1,2 @@\n-old\n+abcdefghijklmnop界xyzEND\n next\n"
                .as_bytes()
                .to_vec(),
        }]);
        let mut terminal = Terminal::new(TestBackend::new(23, 4)).unwrap();
        for stacked in [false, true] {
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    preview.layout(area, stacked, 0);
                    let height = if stacked { 1 } else { 3 };
                    preview.draw(
                        frame,
                        area,
                        Settings {
                            stacked,
                            ..Settings::default()
                        },
                        preview.len() - height - 1,
                        None,
                        Palette::default(),
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..23).map(|x| buffer[(x, 3)].symbol()).collect();
            assert!(row.contains("END"), "{row:?}");
            if !stacked {
                assert!(row.starts_with("           │"), "{row:?}");
            }
        }
    }
}

pub(crate) struct ReviewPatch {
    rows: Vec<Row>,
}

pub(crate) enum ReviewRow<'a> {
    Header(Cow<'a, str>),
    Pair([Option<ReviewLine<'a>>; 2]),
}

pub(crate) struct ReviewLine<'a> {
    pub text: Cow<'a, str>,
    pub number: usize,
    pub sign: u8,
}

impl ReviewPatch {
    pub(crate) fn parse(patch: &str) -> Self {
        let mut rows = Vec::new();
        parse_patch(patch.as_bytes(), 0, &mut rows, &mut Vec::new(), &mut 1);
        Self { rows }
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn row<'a>(&self, index: usize, patch: &'a str) -> ReviewRow<'a> {
        match &self.rows[index].content {
            Content::Header(range, _) => {
                ReviewRow::Header(safe_text(&patch.as_bytes()[range.clone()]))
            }
            Content::Pair(pair) => ReviewRow::Pair(pair.each_ref().map(|line| {
                line.as_ref().map(|line| ReviewLine {
                    text: safe_text(&patch.as_bytes()[line.text.clone()]),
                    number: line.number,
                    sign: line.sign,
                })
            })),
            Content::File | Content::Section(_) => unreachable!("not emitted by parse_patch"),
        }
    }
}

/// Appends rows and hunks for one patch; returns its removed and added line counts.
fn parse_patch(
    bytes: &[u8],
    patch: usize,
    rows: &mut Vec<Row>,
    hunks: &mut Vec<Hunk>,
    max_number: &mut usize,
) -> [usize; 2] {
    let mut offset = 0;
    let mut hunk = None;
    let mut binary = false;
    let mut run = rows.len();
    let mut changed = [0; 2];
    let mut counts = [0; 2];
    let mut last_sign = 0;
    let mut file_start = None;
    let mut header = None;
    let mut open = None;
    for raw in bytes.split_inclusive(|&b| b == b'\n') {
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let text = offset..offset + line.len();
        offset += raw.len();
        let file_header = line.starts_with(b"diff ");
        if file_header {
            binary = false;
        }
        if binary && !line.starts_with(b"literal ") && !line.starts_with(b"delta ") {
            continue;
        }
        if line == b"GIT binary patch" {
            binary = true;
        }

        let sign = line.first().copied().unwrap_or(b' ');
        let sides: &[usize] = match sign {
            b'-' => &[0],
            b'+' => &[1],
            b' ' => &[0, 1],
            _ => &[],
        };
        if let Some(ranges) = &mut hunk {
            let ranges: &mut [(usize, usize); 2] = ranges;
            if line.starts_with(b"\\ ") && last_sign != 0 {
                if last_sign == b' ' {
                    rows.push(Row {
                        patch,
                        content: Content::Header(text, false),
                    });
                    run = rows.len();
                } else {
                    let side = (last_sign == b'+') as usize;
                    push_change(
                        rows,
                        patch,
                        run + changed[side],
                        side,
                        Line {
                            text,
                            number: 0,
                            sign,
                        },
                    );
                    changed[side] += 1;
                }
                last_sign = 0;
                continue;
            }
            if !sides.is_empty() && sides.iter().all(|&side| ranges[side].1 > 0) {
                let body = text.start + (!line.is_empty()) as usize..text.end;
                let mut pair = [None, None];
                for &side in sides {
                    let (number, remaining) = &mut ranges[side];
                    *max_number = (*max_number).max(*number);
                    let line = Line {
                        text: body.clone(),
                        number: *number,
                        sign,
                    };
                    *number = number.saturating_add(1);
                    *remaining -= 1;
                    if sign == b' ' {
                        pair[side] = Some(line);
                    } else {
                        push_change(rows, patch, run + changed[side], side, line);
                        changed[side] += 1;
                        counts[side] += 1;
                    }
                }
                if sign == b' ' {
                    rows.push(Row {
                        patch,
                        content: Content::Pair(pair),
                    });
                    run = rows.len();
                    changed = [0; 2];
                }
                last_sign = sign;
                continue;
            }
        }

        // Any line the hunk did not consume ends it.
        if let Some(index) = open.take() {
            let hunk: &mut Hunk = &mut hunks[index];
            hunk.body.end = text.start;
            hunk.end = rows.len();
        }
        if file_header {
            file_start = Some(text.start);
            header = None;
        }
        hunk = hunk_ranges(line);
        if hunk.is_some() {
            header = header.or_else(|| file_start.map(|start| start..text.start));
            open = Some(hunks.len());
            hunks.push(Hunk {
                patch,
                top: rows.len(),
                row: rows.len(),
                end: rows.len(),
                header: header.clone(),
                body: text.start..bytes.len(),
            });
        }
        last_sign = 0;
        if !line.is_empty()
            && ![b"diff --git ".as_slice(), b"index ", b"--- ", b"+++ "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        {
            rows.push(Row {
                patch,
                content: Content::Header(text, file_header || sign == b'@'),
            });
        }
        run = rows.len();
        changed = [0; 2];
    }
    if let Some(index) = open {
        hunks[index].end = rows.len();
    }
    counts
}

fn push_change(rows: &mut Vec<Row>, patch: usize, index: usize, side: usize, line: Line) {
    if let Some(Row {
        content: Content::Pair(pair),
        ..
    }) = rows.get_mut(index)
    {
        pair[side] = Some(line);
    } else {
        debug_assert_eq!(index, rows.len());
        let mut pair = [None, None];
        pair[side] = Some(line);
        rows.push(Row {
            patch,
            content: Content::Pair(pair),
        });
    }
}

fn hunk_ranges(line: &[u8]) -> Option<[(usize, usize); 2]> {
    fn range(bytes: &[u8]) -> Option<(usize, usize)> {
        let text = std::str::from_utf8(bytes).ok()?;
        match text.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((text.parse().ok()?, 1)),
        }
    }
    let mut parts = line.strip_prefix(b"@@ ")?.splitn(4, |&b| b == b' ');
    let old = range(parts.next()?.strip_prefix(b"-")?)?;
    let new = range(parts.next()?.strip_prefix(b"+")?)?;
    (parts.next()? == b"@@").then_some([old, new])
}

pub(crate) fn safe_text(bytes: &[u8]) -> Cow<'_, str> {
    fn control(c: char) -> bool {
        c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }
    let text = String::from_utf8_lossy(bytes);
    let Some((start, _)) = text.char_indices().find(|&(_, c)| control(c)) else {
        return text;
    };
    let mut safe = String::with_capacity(text.len());
    safe.push_str(&text[..start]);
    for c in text[start..].chars() {
        match c {
            '\t' => safe.push_str("    "),
            c if control(c) => safe.push('�'),
            c => safe.push(c),
        }
    }
    Cow::Owned(safe)
}
