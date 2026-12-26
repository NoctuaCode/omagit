use std::{
    io,
    sync::Arc,
    thread::{self, JoinHandle},
};

use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph, Wrap},
};

use super::panel_search::PanelMatches;

use crate::{
    desktop::Palette,
    preview::safe_text,
    review::{Project, RemoteBranch},
};

#[derive(Default)]
pub(super) struct RemoteBranches {
    branches: Vec<RemoteBranch>,
    cursor: usize,
    top: usize,
    height: usize,
    loaded: bool,
    error: Option<String>,
    pending: Option<JoinHandle<io::Result<Vec<RemoteBranch>>>>,
}

impl RemoteBranches {
    pub(super) fn branch_count(&self) -> Option<usize> {
        (!self.branches.is_empty() || (self.loaded && self.error.is_none()))
            .then(|| self.branches.len())
    }

    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn refresh(&mut self) {
        if !self.busy() {
            self.error = None;
            self.loaded = false;
        }
    }

    pub(super) fn tick(&mut self, active: Option<&Arc<Project>>) -> bool {
        if self.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = self
                .pending
                .take()
                .expect("finished branch request")
                .join()
                .unwrap_or_else(|_| {
                    Err(io::Error::other(
                        "Remote branch request stopped unexpectedly.",
                    ))
                });
            self.loaded = true;
            match result {
                Ok(branches) => {
                    self.cursor = self
                        .branches
                        .get(self.cursor)
                        .and_then(|branch| {
                            branches
                                .binary_search_by(|new| new.name.cmp(&branch.name))
                                .ok()
                        })
                        .unwrap_or_else(|| self.cursor.min(branches.len().saturating_sub(1)));
                    self.branches = branches;
                }
                Err(error) => {
                    self.error = Some(format!(
                        "Could not load remote branches: {error}. Press R to retry."
                    ))
                }
            }
            return true;
        }
        if !self.loaded
            && !self.busy()
            && let Some(project) = active
        {
            let project = Arc::clone(project);
            match thread::Builder::new().spawn(move || project.remote_branches()) {
                Ok(job) => self.pending = Some(job),
                Err(error) => {
                    self.loaded = true;
                    self.error = Some(format!(
                        "Could not start remote branch request: {error}. Press R to retry."
                    ));
                }
            }
            return true;
        }
        false
    }

    pub(super) fn key(&mut self, key: KeyEvent) {
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return;
        }
        let last = self.branches.len().saturating_sub(1);
        self.cursor = match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (self.cursor + 1).min(last),
            KeyCode::PageUp => self.cursor.saturating_sub(self.height.max(1)),
            KeyCode::PageDown => self.cursor.saturating_add(self.height.max(1)).min(last),
            KeyCode::Home => 0,
            KeyCode::End => last,
            KeyCode::Char('R') if key.kind == KeyEventKind::Press => {
                self.refresh();
                return;
            }
            _ => return,
        };
    }

    pub(super) fn panel_matches<'a>(&'a self, matches: &mut PanelMatches<'a>) {
        for (index, branch) in self.branches.iter().enumerate() {
            matches.add_best(index, [branch.name.as_str(), branch.tip.as_str()]);
        }
    }

    pub(super) fn jump_to_match(&mut self, index: usize) {
        self.cursor = index;
    }

    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self {
            branches: ["main", "release/next"]
                .into_iter()
                .map(|name| RemoteBranch {
                    name: name.into(),
                    tip: "12345678".into(),
                    protected: None,
                })
                .collect(),
            loaded: true,
            ..Self::default()
        }
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        left: Rect,
        right: Rect,
        project: &Project,
        base: Style,
        palette: Palette,
    ) {
        let muted = base.fg(palette.muted);
        let selected = base.add_modifier(Modifier::REVERSED);
        let title = if self.loaded {
            "Remote branches"
        } else {
            "Remote branches · Loading…"
        };
        let list = Block::new()
            .borders(Borders::TOP)
            .border_style(base.fg(palette.accent))
            .title(title);
        let area = list.inner(left);
        frame.render_widget(list, left);
        self.height = usize::from(area.height);
        if !area.is_empty() {
            self.top = self
                .top
                .clamp(
                    self.cursor.saturating_add(1).saturating_sub(self.height),
                    self.cursor,
                )
                .min(self.branches.len().saturating_sub(self.height));
            let lines = self
                .branches
                .iter()
                .enumerate()
                .skip(self.top)
                .take(self.height)
                .map(|(index, branch)| {
                    Line::styled(
                        safe_text(branch.name.as_bytes()),
                        if index == self.cursor { selected } else { base },
                    )
                })
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(lines), area);
        }

        let scope = project.scope_label();
        let details = Block::new()
            .borders(Borders::TOP | Borders::LEFT)
            .border_style(muted)
            .title(safe_text(scope.as_bytes()).into_owned());
        let area = details.inner(right);
        frame.render_widget(details, right);
        let mut lines = Vec::new();
        if let Some(selected) = self.branches.get(self.cursor) {
            lines.push(Line::styled(
                safe_text(selected.name.as_bytes()),
                base.add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::raw(format!(
                "Tip: {}",
                safe_text(selected.tip.as_bytes())
            )));
            if let Some(protected) = selected.protected {
                lines.push(Line::styled(
                    if protected {
                        "Protected branch"
                    } else {
                        "Unprotected branch"
                    },
                    muted,
                ));
            }
            lines.push(Line::default());
            lines.push(Line::styled("Read-only · no local checkout", muted));
        } else if !self.loaded {
            lines.push(Line::styled("Fetching branches from the server…", muted));
        } else if self.error.is_none() {
            lines.push(Line::styled(
                "No remote branches. Press R to refresh.",
                muted,
            ));
        }
        if let Some(error) = &self.error {
            lines.insert(
                0,
                Line::styled(safe_text(error.as_bytes()), base.fg(palette.yellow)),
            );
        }
        frame.render_widget(
            Paragraph::new(lines).style(base).wrap(Wrap { trim: false }),
            area,
        );
    }
}
