use std::borrow::Cow;

use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{App, Dialog, Node, path_label, rank};
use crate::{desktop::Palette, preview::safe_text};

#[derive(Default)]
pub(super) struct PanelSearch {
    query: String,
    cursor: usize,
}

pub(crate) struct PanelMatches<'a> {
    query: &'a str,
    rows: Vec<Match<'a>>,
}

struct Match<'a> {
    score: (u8, usize),
    index: usize,
    label: Cow<'a, str>,
}

impl<'a> PanelMatches<'a> {
    pub(crate) fn new(query: &'a str) -> Self {
        Self {
            query: query.trim(),
            rows: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, index: usize, label: impl Into<Cow<'a, str>>) {
        self.add_best(index, [label]);
    }

    /// A single result per cursor position, even when several fields match.
    pub(crate) fn add_best(
        &mut self,
        index: usize,
        labels: impl IntoIterator<Item = impl Into<Cow<'a, str>>>,
    ) {
        let labels = labels.into_iter().map(Into::into);
        let best = if self.query.is_empty() {
            labels.take(1).map(|label| ((0, 0), label)).next()
        } else {
            labels
                .filter_map(|label| rank(&label, self.query).map(|score| (score, label)))
                .min_by_key(|(score, _)| *score)
        };
        if let Some((score, label)) = best {
            self.rows.push(Match {
                score,
                index,
                label,
            });
        }
    }

    pub(crate) fn add_spans(&mut self, index: usize, spans: &'a [Span<'_>]) {
        match spans {
            [] => (),
            [span] => self.add(index, span.content.as_ref()),
            _ => self.add(
                index,
                spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
            ),
        }
    }

    fn sort(&mut self) {
        if !self.query.is_empty() {
            self.rows.sort_unstable_by_key(|row| (row.score, row.index));
        }
    }

    pub(crate) fn target(&self, cursor: usize) -> Option<usize> {
        self.rows
            .get(cursor.min(self.rows.len().saturating_sub(1)))
            .map(|row| row.index)
    }
}

impl PanelSearch {
    pub(super) fn paste(&mut self, text: &str) {
        self.query
            .extend(text.trim().chars().filter(|ch| !ch.is_control()));
        self.cursor = 0;
    }

    fn matches<'a>(&'a self, app: &'a App) -> (&'static str, PanelMatches<'a>) {
        let mut results = PanelMatches::new(&self.query);
        let panel = app.panel_matches(&mut results);
        results.sort();
        (panel, results)
    }

    pub(super) fn key(mut self, app: &mut App, key: KeyEvent) -> Option<Dialog> {
        if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            match key.code {
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    if let Some(index) = self.matches(app).1.target(self.cursor) {
                        app.jump_to_match(index);
                        return None;
                    }
                }
                KeyCode::Down => {
                    let len = self.matches(app).1.rows.len();
                    self.cursor = (self.cursor + 1).min(len.saturating_sub(1));
                }
                KeyCode::Up => {
                    let len = self.matches(app).1.rows.len();
                    self.cursor = self.cursor.min(len.saturating_sub(1)).saturating_sub(1);
                }
                KeyCode::Backspace => {
                    self.query.pop();
                    self.cursor = 0;
                }
                KeyCode::Char(ch) if !ch.is_control() => {
                    self.query.push(ch);
                    self.cursor = 0;
                }
                _ => (),
            }
        }
        Some(Dialog::PanelSearch(self))
    }

    pub(super) fn draw(
        &self,
        app: &App,
        frame: &mut Frame<'_>,
        area: Rect,
        base: Style,
        palette: Palette,
    ) {
        let (panel, results) = self.matches(app);
        let accent = base.fg(palette.accent);
        let highlighted = base.fg(palette.background).bg(palette.accent);
        let mut lines = vec![Line::styled(
            format!(" {panel} / {}▏", safe_text(self.query.as_bytes())),
            accent,
        )];
        let height = usize::from(area.height.saturating_sub(1));
        let cursor = self.cursor.min(results.rows.len().saturating_sub(1));
        let start = cursor.saturating_sub(height.saturating_sub(1));
        if results.rows.is_empty() {
            let message = if results.query.is_empty() {
                " Nothing to search in this panel"
            } else {
                " No matches"
            };
            lines.push(Line::styled(message, base.fg(palette.muted)));
        }
        for (index, row) in results.rows.iter().enumerate().skip(start).take(height) {
            let selected = index == cursor;
            lines.push(
                Line::from(vec![
                    Span::raw(if selected { " › " } else { "   " }),
                    Span::raw(safe_text(row.label.as_bytes())),
                ])
                .style(if selected { highlighted } else { base }),
            );
        }
        frame.render_widget(Paragraph::new(lines).style(base), area);
    }
}

impl App {
    pub(super) fn panel_matches<'a>(&'a self, results: &mut PanelMatches<'a>) -> &'static str {
        if self.in_projects {
            self.projects
                .panel_matches(results, self.workspace.is_some())
        } else if self.in_hosted_settings {
            self.hosted_settings.panel_matches(results);
            "Settings"
        } else if self.in_pipelines {
            self.pipelines.panel_matches(results)
        } else if self.in_reviews {
            self.reviews.panel_matches(results)
        } else if self.showing_remote_branches() {
            self.remote_branches.panel_matches(results);
            "Remote branches"
        } else if let Some(history) = &self.history {
            if history.picks_focused {
                for (index, pick) in self.picks.entries.iter().enumerate() {
                    results.add_best(index, [pick.subject.as_str(), pick.commit.oid.as_str()]);
                }
                "Picks"
            } else if let Some(details) = &history.details {
                for (index, line) in details.text.lines().enumerate() {
                    results.add(index, line);
                }
                details
                    .diff
                    .match_hunks(results, details.text.lines().count());
                "Commit details"
            } else if history.graph_focused {
                for (index, row) in history.graph.iter().enumerate() {
                    if let Some(oid) = row.oid.as_deref() {
                        results.add_best(index, [row.label.as_str(), oid]);
                    }
                }
                "Commit graph"
            } else {
                for (index, branch) in history.branches.iter().enumerate() {
                    results.add(index, branch.name.as_str());
                }
                "Branches"
            }
        } else if self.in_preview {
            if let Some((_, preview)) = &self.preview {
                preview.match_hunks(results, 0);
            }
            "Diff hunks"
        } else {
            for (index, row) in self.rows.iter().enumerate() {
                match &row.node {
                    Node::Project => results.add(index, self.project_name()),
                    Node::Folder(path) | Node::File(path) => results.add(index, path_label(path)),
                }
            }
            "Changes tree"
        }
    }

    fn jump_to_match(&mut self, index: usize) {
        if self.in_projects {
            self.projects.jump_to_match(index);
        } else if self.in_hosted_settings {
            self.hosted_settings.jump_to_match(index);
        } else if self.in_pipelines {
            self.pipelines.jump_to_match(index);
        } else if self.in_reviews {
            self.reviews.jump_to_match(index);
        } else if self.showing_remote_branches() {
            self.remote_branches.jump_to_match(index);
        } else if let Some(history) = &mut self.history {
            if history.picks_focused {
                self.picks.cursor = index;
            } else if let Some(details) = &mut history.details {
                details.search_match = Some(index);
            } else if history.graph_focused {
                history.selected_commit = Some(index);
            } else {
                history.cursor = index;
            }
        } else if self.in_preview {
            self.select_hunk(index);
        } else {
            self.cursor = index;
        }
    }
}
