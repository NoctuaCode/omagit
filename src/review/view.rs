use std::{collections::HashMap, fmt::Write as _};

use ratatui::{
    Frame,
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use super::provider::{Mutation, Thread};
use super::{
    Anchor, Details, Filter, Focus, InputKind, LocalDraft, Modal, PendingKind, Reviews, Side, step,
};
use crate::{
    config::Settings,
    desktop::Palette,
    preview::{ReviewLine, ReviewPatch, ReviewRow, safe_text, wrapped},
    workspace::path_label,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Text,
    Code(usize, usize, Option<Side>),
    Thread(usize),
    Draft(u64),
}

struct Row {
    spans: Vec<Span<'static>>,
    target: Target,
}

#[derive(Clone, Copy)]
struct Colors {
    base: Style,
    muted: Style,
    heading: Style,
    selected: Style,
    palette: Palette,
}

impl Colors {
    fn new(settings: Settings, palette: Palette) -> Self {
        let base = Style::default()
            .fg(palette.foreground)
            .bg(palette.surface(settings.transparent));
        Self {
            base,
            muted: base.fg(palette.muted),
            heading: base.fg(palette.accent).add_modifier(Modifier::BOLD),
            selected: base.add_modifier(Modifier::REVERSED),
            palette,
        }
    }
}

pub(super) struct DetailView {
    pub(super) data: Details,
    patches: Vec<ReviewPatch>,
    lines: Vec<Row>,
    key: Option<(u16, bool, Settings, Palette)>,
    cursor: usize,
    top: usize,
    height: usize,
}

impl DetailView {
    pub(super) fn new(data: Details) -> Self {
        let patches = data
            .files
            .iter()
            .map(|file| ReviewPatch::parse(&file.patch))
            .collect();
        Self {
            data,
            patches,
            lines: Vec::new(),
            key: None,
            cursor: 0,
            top: 0,
            height: 1,
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.key = None;
    }

    pub(super) fn navigate(&mut self, down: bool, page: bool) {
        self.cursor = step(
            self.cursor,
            down,
            if page { self.height.max(1) } else { 1 },
            self.lines.len(),
        );
    }

    pub(super) fn thread(&self) -> Option<&Thread> {
        let Target::Thread(index) = self.lines.get(self.cursor)?.target else {
            return None;
        };
        self.data.threads.get(index)
    }

    pub(super) fn draft(&self) -> Option<u64> {
        let Target::Draft(id) = self.lines.get(self.cursor)?.target else {
            return None;
        };
        Some(id)
    }

    pub(super) fn anchor(&self, preferred: Side) -> Option<Anchor> {
        let (file, row, pane) = match self.lines.get(self.cursor)?.target {
            Target::Code(file, row, pane) => (file, row, pane),
            _ => return None,
        };
        let diff = &self.data.files[file];
        let ReviewRow::Pair(pair) = self.patches[file].row(row, &diff.patch) else {
            return None;
        };
        let [old, new] = pair
            .each_ref()
            .map(|line| line.as_ref().filter(|line| line.number > 0));
        let side = pane.unwrap_or(match (preferred, old, new) {
            (Side::Old, Some(_), _) | (Side::New, _, None) => Side::Old,
            _ => Side::New,
        });
        let (line, opposite) = match side {
            Side::Old => (old?, new),
            Side::New => (new?, old),
        };
        Some(Anchor {
            old_path: diff.old_path.clone(),
            new_path: diff.new_path.clone(),
            side,
            line: line.number,
            other: opposite
                .filter(|_| line.sign == b' ')
                .map(|other| other.number),
        })
    }

    fn layout<'a>(
        &mut self,
        width: u16,
        settings: Settings,
        palette: Palette,
        drafts: impl IntoIterator<Item = &'a LocalDraft>,
        side: &mut Side,
        folded: impl Fn(Target, &str) -> bool,
    ) {
        let stacked = settings.stacked || width < 24;
        let key = (width, stacked, settings, palette);
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        let previous = self.lines.get(self.cursor).map(|row| match row.target {
            Target::Code(file, patch_row, None) if stacked => {
                let pane = self.anchor(*side).map_or(*side, |anchor| anchor.side);
                Target::Code(file, patch_row, Some(pane))
            }
            Target::Code(file, patch_row, Some(pane)) if !stacked => {
                *side = pane;
                Target::Code(file, patch_row, None)
            }
            target => target,
        });
        let colors = Colors::new(settings, palette);
        let mut page = Page {
            rows: std::mem::take(&mut self.lines),
            width,
            colors,
        };
        page.rows.clear();
        let request = &self.data.request;
        let mut anchored = HashMap::<(&str, &str, usize, usize), Vec<Comment>>::new();
        let mut unplaced = Vec::new();

        page.text(&request.title, colors.heading, Target::Text);
        page.text(
            &format!("Author: {}", request.author),
            colors.base,
            Target::Text,
        );
        page.text(
            &format!("{} → {}", request.source, request.target),
            colors.base,
            Target::Text,
        );
        for (label, value) in [
            ("Created", request.created_at.as_str()),
            ("Last updated", request.updated_at.as_str()),
            ("Status", request.status.label(request.draft)),
        ] {
            let value = if value.is_empty() { "Not reported" } else { value };
            page.text(&format!("{label}: {value}"), colors.base, Target::Text);
        }
        page.heading("Description");
        page.text(
            if request.description.is_empty() {
                "No description."
            } else {
                &request.description
            },
            colors.base,
            Target::Text,
        );
        page.heading("CI status");
        page.text(
            if self.data.ci.is_empty() {
                "No checks reported."
            } else {
                &self.data.ci
            },
            colors.base,
            Target::Text,
        );
        page.heading("Conversation");
        let conversation_start = page.rows.len();
        for (index, thread) in self.data.threads.iter().enumerate() {
            let item = Comment::Thread(index, thread);
            if thread.outdated || (thread.inline && thread.anchor.is_none()) {
                unplaced.push(item);
            } else if let Some(anchor) = &thread.anchor {
                anchored.entry(anchor_key(anchor)).or_default().push(item);
            } else {
                page.comment(item, &folded);
            }
        }
        for draft in drafts {
            let item = Comment::Draft(draft);
            if let Some(anchor) = &draft.comment.anchor {
                if draft.target.request.head == request.head
                    && draft.target.request.diff_version == request.diff_version
                {
                    anchored.entry(anchor_key(anchor)).or_default().push(item);
                } else {
                    unplaced.push(item);
                }
            } else {
                page.comment(item, &folded);
            }
        }
        if page.rows.len() == conversation_start {
            page.text("No global comments.", colors.muted, Target::Text);
        }

        page.heading(if stacked {
            "Diff · stacked"
        } else {
            "Diff · side by side"
        });
        if !self.data.warning.is_empty() {
            page.text(
                &self.data.warning,
                colors.base.fg(palette.yellow),
                Target::Text,
            );
        }
        if self.data.files.is_empty() {
            page.text("No changed files reported.", colors.muted, Target::Text);
        }
        if !stacked && !self.data.files.is_empty() {
            let widths = [(width - 1) / 2, width / 2];
            page.rows.push(Row {
                spans: vec![
                    Span::styled(
                        format!("{:<width$}", "Before", width = usize::from(widths[0])),
                        colors.muted,
                    ),
                    Span::styled("│", colors.muted),
                    Span::styled(
                        format!("{:<width$}", "After", width = usize::from(widths[1])),
                        colors.muted,
                    ),
                ],
                target: Target::Text,
            });
        }
        for (file_index, (file, patch)) in self.data.files.iter().zip(&self.patches).enumerate() {
            page.heading(&if file.old_path == file.new_path {
                file.new_path.clone()
            } else {
                format!("{} → {}", file.old_path, file.new_path)
            });
            if patch.len() == 0 {
                page.text("No textual diff available.", colors.muted, Target::Text);
            }
            let mut index = 0;
            while index < patch.len() {
                match patch.row(index, &file.patch) {
                    ReviewRow::Header(text) => {
                        page.text(&text, colors.muted, Target::Text);
                        index += 1;
                    }
                    ReviewRow::Pair(_) if stacked => {
                        let start = index;
                        while index < patch.len()
                            && matches!(patch.row(index, &file.patch), ReviewRow::Pair(_))
                        {
                            index += 1;
                        }
                        for (side_index, side) in [Side::Old, Side::New].into_iter().enumerate() {
                            page.text(
                                if side == Side::Old { "Before" } else { "After" },
                                colors.muted,
                                Target::Text,
                            );
                            for row in start..index {
                                let ReviewRow::Pair(mut pair) = patch.row(row, &file.patch) else {
                                    unreachable!()
                                };
                                let Some(line) = pair[side_index].take() else {
                                    continue;
                                };
                                let number = line.number;
                                page.code(
                                    [Some(line), None],
                                    false,
                                    Target::Code(file_index, row, Some(side)),
                                );
                                if let Some(notes) = anchored.remove(&(
                                    file.old_path.as_str(),
                                    file.new_path.as_str(),
                                    side_index,
                                    number,
                                )) {
                                    for note in notes {
                                        page.comment(note, &folded);
                                    }
                                }
                            }
                        }
                    }
                    ReviewRow::Pair(pair) => {
                        let numbers = pair
                            .each_ref()
                            .map(|line| line.as_ref().map(|line| line.number));
                        page.code(pair, true, Target::Code(file_index, index, None));
                        for (side, number) in numbers.into_iter().enumerate() {
                            if let Some(number) = number
                                && let Some(notes) = anchored.remove(&(
                                    file.old_path.as_str(),
                                    file.new_path.as_str(),
                                    side,
                                    number,
                                ))
                            {
                                for note in notes {
                                    page.comment(note, &folded);
                                }
                            }
                        }
                        index += 1;
                    }
                }
            }
        }
        unplaced.extend(anchored.into_values().flatten());
        if !unplaced.is_empty() {
            unplaced.sort_unstable_by_key(Comment::order);
            page.heading("Inline comments outside the displayed diff");
            for note in unplaced {
                page.comment(note, &folded);
            }
        }
        self.lines = page.rows;
        if let Some(previous) = previous.filter(|&target| target != Target::Text)
            && self
                .lines
                .get(self.cursor)
                .is_none_or(|line| line.target != previous)
            && let Some(index) = self.lines.iter().position(|line| line.target == previous)
        {
            self.cursor = index;
        }
        self.cursor = self.cursor.min(self.lines.len().saturating_sub(1));
    }

    fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, focus: bool, side: Side, colors: Colors) {
        self.height = usize::from(area.height).max(1);
        self.top = reveal(self.top, self.cursor, self.height, self.lines.len());
        if area.is_empty() {
            return;
        }
        let active_side = (focus
            && self
                .lines
                .get(self.cursor)
                .is_some_and(|line| matches!(line.target, Target::Code(_, _, None))))
        .then(|| self.anchor(side).map(|anchor| anchor.side))
        .flatten();
        for (i, row) in self
            .lines
            .iter()
            .enumerate()
            .skip(self.top)
            .take(self.height)
        {
            let y = area.y + (i - self.top) as u16;
            let mut x = area.x;
            for (index, span) in row.spans.iter().enumerate() {
                let selected = focus
                    && self.cursor == i
                    && match active_side {
                        Some(Side::Old) => index == 0,
                        Some(Side::New) => index == 2,
                        None => true,
                    };
                let style = if selected {
                    span.style.add_modifier(Modifier::REVERSED)
                } else {
                    span.style
                };
                let (next, _) = frame.buffer_mut().set_stringn(
                    x,
                    y,
                    &span.content,
                    usize::from(area.right().saturating_sub(x)),
                    style,
                );
                x = next;
            }
            if focus && self.cursor == i && x == area.x {
                frame
                    .buffer_mut()
                    .set_stringn(x, y, " ", 1, colors.selected);
            }
        }
    }
}

fn anchor_key(anchor: &Anchor) -> (&str, &str, usize, usize) {
    (
        &anchor.old_path,
        &anchor.new_path,
        usize::from(anchor.side == Side::New),
        anchor.line,
    )
}

#[derive(Clone, Copy)]
enum Comment<'a> {
    Thread(usize, &'a Thread),
    Draft(&'a LocalDraft),
}

impl Comment<'_> {
    fn order(&self) -> (bool, u64) {
        match self {
            Self::Thread(index, _) => (false, *index as u64),
            Self::Draft(draft) => (true, draft.id),
        }
    }
}

struct Page {
    rows: Vec<Row>,
    width: u16,
    colors: Colors,
}

impl Page {
    fn text(&mut self, text: &str, style: Style, target: Target) {
        for line in text.split('\n') {
            let text = safe_text(line.as_bytes());
            for chunk in wrapped(&text, self.width) {
                self.rows.push(Row {
                    spans: vec![Span::styled(chunk.to_owned(), style)],
                    target,
                });
            }
        }
    }

    fn heading(&mut self, label: &str) {
        self.text("", self.colors.base, Target::Text);
        self.text(label, self.colors.heading, Target::Text);
    }

    fn code(&mut self, pair: [Option<ReviewLine<'_>>; 2], split: bool, target: Target) {
        let left = if split {
            (self.width - 1) / 2
        } else {
            self.width
        };
        let right = if split { self.width - 1 - left } else { 0 };
        let [old, new] = pair;
        let style = |line: Option<&ReviewLine<'_>>| {
            self.colors.base.fg(match line.map(|line| line.sign) {
                Some(b'+') => self.colors.palette.green,
                Some(b'-') => self.colors.palette.red,
                _ => self.colors.palette.foreground,
            })
        };
        let colors = [style(old.as_ref()), style(new.as_ref())];
        let text = |line: Option<ReviewLine<'_>>, width: u16| -> Vec<String> {
            let Some(line) = line else {
                return Vec::new();
            };
            let mut prefix = if line.number != 0 {
                format!("{:>4} {} ", line.number, char::from(line.sign))
            } else {
                String::new()
            };
            if prefix.len() >= usize::from(width) {
                prefix.clear();
            }
            let indent = " ".repeat(prefix.len());
            wrapped(&line.text, width.saturating_sub(prefix.len() as u16))
                .enumerate()
                .map(|(i, part)| format!("{}{part}", if i == 0 { &prefix } else { &indent }))
                .collect()
        };
        let mut before = text(old, left).into_iter();
        let mut after = text(new, right).into_iter();
        while before.len() + after.len() > 0 {
            let mut left_text = before.next().unwrap_or_default();
            if split {
                left_text.extend(std::iter::repeat_n(
                    ' ',
                    usize::from(left).saturating_sub(left_text.width()),
                ));
            }
            let mut spans = vec![Span::styled(left_text, colors[0])];
            if split {
                spans.push(Span::styled("│", self.colors.muted));
                let mut right_text = after.next().unwrap_or_default();
                right_text.extend(std::iter::repeat_n(
                    ' ',
                    usize::from(right).saturating_sub(right_text.width()),
                ));
                spans.push(Span::styled(right_text, colors[1]));
            }
            self.rows.push(Row { spans, target });
        }
    }

    fn comment(&mut self, comment: Comment<'_>, folded: &impl Fn(Target, &str) -> bool) {
        let colors = self.colors;
        match comment {
            Comment::Thread(index, thread) => {
                let target = Target::Thread(index);
                let folded = folded(target, &thread.id);
                let marker = if folded { "+" } else { "−" };
                let author = thread.notes.first().map_or("", |note| &note.author);
                let mut heading =
                    format!("  {marker} {author} · {} comment(s)", thread.notes.len());
                if thread.resolved {
                    heading.push_str(" · resolved");
                }
                if thread.outdated {
                    heading.push_str(" · outdated");
                }
                location(&mut heading, thread.anchor.as_ref());
                self.text(&heading, colors.heading, target);
                if !folded {
                    for (index, note) in thread.notes.iter().enumerate() {
                        if index != 0 {
                            self.text(&format!("  {}", note.author), colors.heading, target);
                        }
                        self.text(
                            &format!("    {}", note.body.replace('\n', "\n    ")),
                            colors.base,
                            target,
                        );
                    }
                }
            }
            Comment::Draft(draft) => {
                let target = Target::Draft(draft.id);
                let folded = folded(target, "");
                let mut heading = if folded {
                    "  + Local draft"
                } else {
                    "  − Local draft"
                }
                .to_owned();
                location(&mut heading, draft.comment.anchor.as_ref());
                self.text(&heading, colors.base.fg(colors.palette.yellow), target);
                if !folded {
                    self.text(
                        &format!("    {}", draft.comment.body.replace('\n', "\n    ")),
                        colors.base,
                        target,
                    );
                }
            }
        }
    }
}

fn location(text: &mut String, anchor: Option<&Anchor>) {
    if let Some(anchor) = anchor {
        let (side, path) = match anchor.side {
            Side::Old => ("old", &anchor.old_path),
            Side::New => ("new", &anchor.new_path),
        };
        let _ = write!(text, " · {path}:{} ({side})", anchor.line);
    }
}

fn reveal(top: usize, cursor: usize, height: usize, len: usize) -> usize {
    top.clamp(cursor.saturating_add(1).saturating_sub(height), cursor)
        .min(len.saturating_sub(height))
}

impl Reviews {
    pub(crate) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        mut left: Rect,
        mut right: Rect,
        settings: Settings,
        palette: Palette,
    ) {
        let colors = Colors::new(settings, palette);
        let catalog = self.catalog.as_ref().filter(|_| self.project.is_none());
        let status = if self.status.is_empty() {
            self.load_error
                .as_deref()
                .or_else(|| catalog.and_then(|catalog| catalog.error.as_deref()))
                .or_else(|| self.servers.as_ref().map(|list| list.warning.as_str()))
                .unwrap_or_default()
        } else {
            &self.status
        };
        if !status.is_empty() && left.height > 2 {
            left.height -= 1;
            right.height -= 1;
            let status = safe_text(status.as_bytes());
            frame.render_widget(
                Paragraph::new(status.as_ref()).style(colors.base.fg(palette.yellow)),
                Rect::new(left.x, left.bottom(), left.width + right.width, 1),
            );
        }
        let state = match self.filter {
            Filter::Open => "Open",
            Filter::Closed => "Closed",
            Filter::Merged => "Merged",
        };
        let catalog_view = catalog.is_some();
        let action_rows = self.queue.len() + self.drafts.len();
        let action_height = if left.height >= 3 {
            let wanted = u16::try_from(action_rows.max(1) + 1).unwrap_or(u16::MAX);
            wanted.min((left.height / 3).max(2))
        } else {
            0
        };
        left.height -= action_height;
        self.draw_actions(
            frame,
            Rect::new(left.x, left.bottom(), left.width, action_height),
            colors,
        );
        if let Some(list) = &self.servers {
            let height = if catalog_view || left.height <= 3 {
                left.height
            } else {
                let needed = u16::try_from(list.entries.len() + 2).unwrap_or(u16::MAX);
                needed.min((left.height / 2).max(3).min(left.height - 2))
            };
            self.draw_servers(frame, Rect::new(left.x, left.y, left.width, height), colors);
            left.y += height;
            left.height -= height;
        }
        if let Some(catalog) = self.catalog.as_mut().filter(|_| catalog_view) {
            let loading = catalog.needed || catalog.updates.is_some();
            let area = right;
            let title = catalog.server.label();
            let count = catalog.repositories.len();
            let summary = match (count, loading, catalog.error.is_some()) {
                (0, true, _) => "Loading…".into(),
                (_, true, _) => format!("{count} found · Loading…"),
                (_, false, true) => format!("{count} found · R to retry"),
                (1, false, false) => "1 repository".into(),
                (_, false, false) => format!("{count} repositories"),
            };
            let panel = Block::new()
                .borders(Borders::TOP | Borders::LEFT)
                .border_style(if self.focus == Focus::List {
                    colors.heading
                } else {
                    colors.muted
                })
                .title(format!(
                    " {} · {state} · {summary} ",
                    safe_text(title.as_bytes())
                ));
            let inner = panel.inner(area);
            frame.render_widget(panel, area);
            if catalog.repositories.is_empty() {
                let message = if loading {
                    "Loading repositories…"
                } else if catalog.error.is_none() {
                    "No repositories have requests in this state."
                } else {
                    "Press R to retry."
                };
                frame.render_widget(Paragraph::new(message).style(colors.muted), inner);
            } else if !inner.is_empty() {
                let height = usize::from(inner.height);
                catalog.top = reveal(
                    catalog.top,
                    catalog.cursor,
                    height,
                    catalog.repositories.len(),
                );
                for (index, repository) in catalog
                    .repositories
                    .iter()
                    .enumerate()
                    .skip(catalog.top)
                    .take(height)
                {
                    let style = if index != catalog.cursor {
                        colors.base
                    } else if self.focus == Focus::List {
                        colors.selected
                    } else {
                        colors.heading
                    };
                    let mut label = repository.path.clone();
                    match repository.count {
                        Some(count) => {
                            let _ = write!(label, " · {count}");
                        }
                        None if loading => label.push_str(" · Counting…"),
                        None => label.push_str(" · Count unavailable"),
                    }
                    frame.render_widget(
                        Paragraph::new(label).style(style),
                        Rect::new(
                            inner.x,
                            inner.y + (index - catalog.top) as u16,
                            inner.width,
                            1,
                        ),
                    );
                }
            }
            self.draw_modal(frame, colors);
            return;
        }
        let list = Block::new()
            .borders(Borders::TOP)
            .title(format!(" {state} · {} ", self.requests.len()))
            .border_style(if self.focus == Focus::List {
                colors.heading
            } else {
                colors.muted
            });
        let inner = list.inner(left);
        frame.render_widget(list, left);
        let height = usize::from(inner.height).max(1);
        self.list_top = reveal(self.list_top, self.selected, height, self.requests.len());
        if self.requests.is_empty() {
            let item = if self.project.is_none() {
                "No current project."
            } else if self.job.is_some() || self.list_needed {
                "Loading requests…"
            } else if self.load_error.is_some() {
                "Press R to reload."
            } else {
                "No requests in this view."
            };
            frame.render_widget(
                Paragraph::new(item)
                    .style(colors.muted)
                    .wrap(Wrap { trim: false }),
                inner,
            );
        } else if let Some(project) = self.project.as_ref().filter(|_| !inner.is_empty()) {
            for (index, request) in self
                .requests
                .iter()
                .enumerate()
                .skip(self.list_top)
                .take(usize::from(inner.height))
            {
                let style = if index == self.selected {
                    if self.focus == Focus::List {
                        colors.selected
                    } else {
                        colors.heading
                    }
                } else {
                    colors.base
                };
                let title = safe_text(request.title.as_bytes());
                let label = format!(
                    "{}{} {}{title}",
                    project.marker(),
                    request.number,
                    if request.draft { "[Draft] " } else { "" }
                );
                frame.render_widget(
                    Paragraph::new(label).style(style),
                    Rect::new(
                        inner.x,
                        inner.y + (index - self.list_top) as u16,
                        inner.width,
                        1,
                    ),
                );
            }
        }

        let panel = Block::new()
            .borders(Borders::TOP | Borders::LEFT)
            .border_style(if self.focus == Focus::Preview {
                colors.heading
            } else {
                colors.muted
            })
            .title(self.project.as_ref().map_or_else(
                || " Review ".into(),
                |project| format!(" {} ", safe_text(project.scope_label().as_bytes())),
            ));
        let inner = panel.inner(right);
        frame.render_widget(panel, right);
        if !inner.is_empty() {
            if let Some(detail) = &mut self.detail {
                let exceptions = &self.fold_exceptions;
                let all = self.fold_all;
                let request = detail.data.request.clone();
                detail.layout(
                    inner.width,
                    settings,
                    palette,
                    self.drafts.iter().filter(|draft| {
                        self.project
                            .as_ref()
                            .zip(self.account.as_ref())
                            .is_some_and(|(project, account)| {
                                draft.target.matches(project, account, &request)
                            })
                    }),
                    &mut self.side,
                    |target, id| {
                        let key = match target {
                            Target::Draft(id) => super::FoldKey::Draft(id),
                            _ => super::FoldKey::Thread(id.into()),
                        };
                        all ^ exceptions.contains(&key)
                    },
                );
                detail.draw(
                    frame,
                    inner,
                    self.focus == Focus::Preview,
                    self.side,
                    colors,
                );
            } else {
                let text = if self.project.is_none() {
                    "Choose a server on the left."
                } else if self.job.is_some() || self.detail_needed {
                    "Loading preview…"
                } else if !self.requests.is_empty() {
                    "Preview unavailable. Press R to reload."
                } else {
                    "Select a request to preview it."
                };
                frame.render_widget(
                    Paragraph::new(text)
                        .style(colors.muted)
                        .wrap(Wrap { trim: false }),
                    inner,
                );
            }
        }
        self.draw_modal(frame, colors);
    }

    fn draw_actions(&mut self, frame: &mut Frame<'_>, area: Rect, colors: Colors) {
        if area.is_empty() {
            return;
        }
        let focused = self.focus == Focus::Actions;
        let panel = Block::new()
            .borders(Borders::TOP)
            .border_style(if focused { colors.heading } else { colors.muted })
            .title(format!(
                " Drafts {} / Pending {} ",
                self.drafts.len(),
                self.queue.len()
            ));
        let inner = panel.inner(area);
        frame.render_widget(panel, area);
        let count = self.queue.len() + self.drafts.len();
        if count == 0 {
            frame.render_widget(
                Paragraph::new("No drafts or actions").style(colors.muted),
                inner,
            );
            return;
        }
        let height = usize::from(inner.height);
        self.action_top = reveal(self.action_top, self.action_cursor, height, count);
        for index in self.action_top..(self.action_top + height).min(count) {
            let (kind, target, text) = if let Some(entry) = self.queue.get(index) {
                (
                    entry.kind.label(),
                    &entry.target,
                    entry.target.request.title.as_str(),
                )
            } else {
                let draft = &self.drafts[index - self.queue.len()];
                ("Draft", &draft.target, draft.comment.body.trim_start())
            };
            let snippet = text.lines().next().unwrap_or_default();
            let label = format!(
                "{kind} {}{} · {}",
                target.project.marker(),
                target.request.number,
                safe_text(snippet.as_bytes()),
            );
            let style = if index == self.action_cursor {
                if focused { colors.selected } else { colors.heading }
            } else {
                colors.base
            };
            frame.render_widget(
                Paragraph::new(label).style(style),
                Rect::new(
                    inner.x,
                    inner.y + (index - self.action_top) as u16,
                    inner.width,
                    1,
                ),
            );
        }
    }

    fn draw_servers(&mut self, frame: &mut Frame<'_>, area: Rect, colors: Colors) {
        let Some(list) = &mut self.servers else {
            return;
        };
        let focused = self.focus == Focus::Servers;
        let panel = Block::new()
            .borders(Borders::TOP)
            .border_style(if focused {
                colors.heading
            } else {
                colors.muted
            })
            .title(" Servers · s ");
        let inner = panel.inner(area);
        frame.render_widget(panel, area);
        if inner.is_empty() {
            return;
        }
        let height = usize::from(inner.height);
        list.top = reveal(list.top, list.cursor, height, list.entries.len() + 1);
        for index in list.top..(list.top + height).min(list.entries.len() + 1) {
            let (active, label) = if index == 0 {
                (self.catalog.is_none(), "Current project".into())
            } else {
                let server = &list.entries[index - 1];
                (
                    self.catalog
                        .as_ref()
                        .is_some_and(|catalog| catalog.server == *server),
                    server.label(),
                )
            };
            let marker = if active { "> " } else { "  " };
            let style = if focused && index == list.cursor {
                colors.selected
            } else if active {
                colors.heading
            } else {
                colors.base
            };
            frame.render_widget(
                Paragraph::new(format!("{marker}{}", safe_text(label.as_bytes()))).style(style),
                Rect::new(inner.x, inner.y + (index - list.top) as u16, inner.width, 1),
            );
        }
    }

    pub(crate) fn bindings(&self, width: u16, prefix: char) -> Line<'static> {
        if self.focus == Focus::Actions {
            let (full, short) = if self.action_cursor < self.queue.len() {
                (
                    " ↑↓ Select · Enter Review · Delete Remove · Tab Focus ",
                    " Enter Review · Del Remove ",
                )
            } else if !self.drafts.is_empty() {
                (
                    " ↑↓ Select · Enter Edit · P Queue publish · Delete Queue discard · Tab Focus ",
                    " Enter Edit · P Publish · Del Discard ",
                )
            } else {
                (" Drafts / Pending · Tab Focus ", " Tab Focus ")
            };
            let help = if full.width() <= usize::from(width) {
                full
            } else {
                short
            };
            return Line::from(help).alignment(Alignment::Center);
        }
        let navigation = if self.focus == Focus::Servers {
            "↑↓ Server · Enter Select · Tab Focus"
        } else if self.catalog.is_some() && self.project.is_none() {
            "Enter Repository · Esc Current"
        } else if self.catalog.is_some() {
            "Tab Focus · Esc Back"
        } else {
            "Tab Focus"
        };
        let (comments, short_comments, narrow) = if self.focus == Focus::Servers {
            ("", "", " ↑↓ Server · Enter Open ")
        } else if self.project.is_some() {
            (
                "  c Global comment · i Inline comment",
                "  c Global · i Inline",
                " c Global · i Inline ",
            )
        } else {
            ("", "", " s Servers · p Drafts/Pending ")
        };
        let full = format!(
            " s Focus servers  o Open · x Closed · g Merged  {navigation}{comments}  p Drafts/Pending  Ctrl+{} More ",
            prefix.to_ascii_uppercase()
        );
        let width = usize::from(width);
        let footer = if full.width() <= width {
            full
        } else {
            let compact = if self.focus == Focus::Servers {
                format!(" ↑↓ Server · Enter Select · Tab Focus{short_comments} ")
            } else {
                format!(" s Servers  o/x/g Filter{short_comments}  p Drafts/Pending ")
            };
            if compact.width() <= width {
                compact
            } else {
                narrow.into()
            }
        };
        Line::from(footer).alignment(Alignment::Center)
    }

    fn draw_modal(&mut self, frame: &mut Frame<'_>, colors: Colors) {
        let Some(modal) = &mut self.modal else {
            return;
        };
        let full = frame.area();
        let width = full.width.saturating_sub(2).min(82);
        let height = full.height.saturating_sub(2).min(20);
        if let Modal::Confirm { shown, .. } = modal {
            *shown = width >= 24 && height >= 5;
            if !*shown {
                return;
            }
        }
        if width < 4 || height < 4 {
            return;
        }
        let rect = Rect::new(
            full.x + (full.width - width) / 2,
            full.y + (full.height - height) / 2,
            width,
            height,
        );
        let (title, help, lines, scroll) = match modal {
            Modal::Input { target, kind, text } => {
                let lines: Vec<_> = text
                    .split('\n')
                    .map(|line| Line::from(safe_text(line.as_bytes()).into_owned()))
                    .collect();
                let help = if matches!(kind, InputKind::Assign) {
                    " Enter Queue · Ctrl+U Clear · Esc Back "
                } else {
                    " Enter Stage · Alt+Enter Newline · Ctrl+U Clear · Esc Back "
                };
                let mut title = format!(
                    " {} · {}{}",
                    kind.label(),
                    target.project.marker(),
                    target.request.number
                );
                match kind {
                    InputKind::Comment(anchor) => location(&mut title, anchor.as_ref()),
                    InputKind::EditDraft(id) => {
                        let _ = write!(title, " · {}", target.label());
                        let anchor = self
                            .drafts
                            .iter()
                            .find(|draft| draft.id == *id)
                            .and_then(|draft| draft.comment.anchor.as_ref());
                        location(&mut title, anchor);
                    }
                    _ => (),
                }
                (format!("{title} "), help, lines, usize::MAX)
            }
            Modal::Confirm { scroll, .. } => {
                let entry = &self.queue[self.action_cursor];
                let project = &entry.target.project;
                let request = &entry.target.request;
                let mut text = format!(
                    "{}\n{}{} {}\n",
                    entry.target.label(),
                    project.marker(),
                    request.number,
                    request.title
                );
                match &entry.kind {
                    PendingKind::Remote(Mutation::Assign(name)) => {
                        let _ = write!(text, "\nAssignee: {name}");
                        if project.replaces_assignee() {
                            text.push_str("\nThis replaces any existing GitLab assignees.");
                        }
                    }
                    PendingKind::Remote(Mutation::Description(body)) => {
                        let _ = write!(
                            text,
                            "\n{}",
                            if body.is_empty() {
                                "(clear description)"
                            } else {
                                body
                            }
                        );
                    }
                    PendingKind::Resolve { author, body, .. } => {
                        let _ = write!(text, "\n{author}\n{body}");
                    }
                    PendingKind::Worktree(path) => {
                        let _ = write!(text, "\n{}\nCommit: {}", path_label(path), request.head);
                    }
                    PendingKind::Remote(
                        Mutation::Approve | Mutation::Merge | Mutation::AutoMerge,
                    ) => {
                        let _ = write!(
                            text,
                            "\n{} → {}\nCommit: {}",
                            request.source, request.target, request.head
                        );
                    }
                    PendingKind::Publish(ids) | PendingKind::Cancel(ids) => {
                        if matches!(entry.kind, PendingKind::Publish(_)) {
                            text.push_str("\nEach draft is posted separately. Successful posts are removed from the queue.");
                        }
                        for draft in self.drafts.iter().filter(|draft| ids.contains(&draft.id)) {
                            text.push_str(if draft.comment.anchor.is_some() {
                                "\nInline comment"
                            } else {
                                "\nGlobal comment"
                            });
                            location(&mut text, draft.comment.anchor.as_ref());
                            let _ = writeln!(text, "\n{}", draft.comment.body);
                        }
                    }
                    _ => (),
                }
                if !self.status.is_empty() {
                    let _ = write!(text, "\n{}", self.status);
                }
                let lines = text
                    .lines()
                    .map(|line| Line::from(safe_text(line.as_bytes()).into_owned()))
                    .collect();
                (
                    format!(" {} ", entry.kind.label()),
                    if self.applying {
                        " Applying… "
                    } else {
                        " Enter Confirm · ↑↓ Scroll · Esc Back "
                    },
                    lines,
                    *scroll,
                )
            }
        };
        let panel = Block::bordered()
            .style(colors.base)
            .border_style(colors.heading)
            .title(safe_text(title.as_bytes()).into_owned())
            .title_bottom(help);
        let inner = panel.inner(rect);
        let paragraph = Paragraph::new(lines).style(colors.base).wrap(Wrap { trim: false });
        let max = paragraph
            .line_count(inner.width)
            .saturating_sub(usize::from(inner.height));
        let scroll = scroll.min(max).min(usize::from(u16::MAX));
        if let Modal::Confirm {
            scroll: current, ..
        } = modal
        {
            *current = scroll;
        }
        frame.render_widget(Clear, rect);
        frame.render_widget(panel, rect);
        frame.render_widget(paragraph.scroll((scroll as u16, 0)), inner);
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
