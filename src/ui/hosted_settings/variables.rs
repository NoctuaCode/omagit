use std::io;

use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Borders, Paragraph, Wrap},
};

use crate::{
    desktop::{self, Palette},
    preview::safe_text,
    review::settings_api::{Scope, Variable},
};

use super::PanelMatches;

mod editor;
mod preview;
use preview::Preview;

pub(super) type LoadedVariables = (u64, Vec<Variable>);

#[derive(Default)]
pub(super) struct Variables {
    sections: Vec<Section>,
    selection: Selection,
    value_scroll: u16,
    draft: Option<String>,
    preview: Option<Preview>,
}

struct Section {
    scope: Scope,
    id: Option<u64>,
    expanded: bool,
    rows: Option<io::Result<Vec<Variable>>>,
    write_denied: bool,
}

impl Section {
    fn label(&self) -> &str {
        match &self.scope {
            Scope::Project => "Project variables",
            Scope::Group(path) => path,
        }
    }

    fn variables(&self) -> Option<&[Variable]> {
        self.rows.as_ref()?.as_ref().ok().map(Vec::as_slice)
    }

    fn visible(&self) -> &[Variable] {
        if self.expanded {
            self.variables().unwrap_or_default()
        } else {
            &[]
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Selection {
    section: usize,
    variable: Option<usize>,
}

impl Variables {
    pub(super) fn new(scopes: &[Scope], id: u64) -> (Self, usize) {
        let (current, parents) = scopes.split_first().unwrap();
        // Keep inherited sections above the local list so large projects don't hide them.
        let sections = parents
            .iter()
            .cloned()
            .chain(std::iter::once(current.clone()))
            .enumerate()
            .map(|(index, scope)| {
                let current = index == parents.len();
                Section {
                    scope,
                    id: current.then_some(id),
                    expanded: current,
                    rows: None,
                    write_denied: false,
                }
            })
            .collect();
        let current = parents.len();
        let selection = Selection {
            section: current,
            variable: None,
        };
        (
            Self {
                sections,
                selection,
                ..Self::default()
            },
            current,
        )
    }

    pub(super) fn section_target(&self, index: usize) -> (Scope, Option<u64>) {
        let section = &self.sections[index];
        (section.scope.clone(), section.id)
    }

    pub(super) fn finish_load(&mut self, index: usize, result: io::Result<LoadedVariables>) {
        let section = &mut self.sections[index];
        section.rows = Some(result.map(|(id, rows)| {
            section.id = Some(id);
            rows
        }));
    }

    pub(super) fn can_edit(&self) -> bool {
        // Listing proves visibility, not write access. GitLab authorizes the write separately.
        self.selected_variable().is_some() && !self.sections[self.selection.section].write_denied
    }

    pub(super) fn on_section(&self) -> bool {
        self.selection.variable.is_none()
    }

    fn selected_variable(&self) -> Option<&Variable> {
        self.sections
            .get(self.selection.section)?
            .visible()
            .get(self.selection.variable?)
    }

    pub(super) fn editing(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn cancel_edit(&mut self) {
        self.draft = None;
        self.preview = Some(Preview::default());
    }

    pub(super) fn previewing(&self) -> bool {
        self.preview.is_some()
    }

    pub(super) fn preview_key(&mut self, key: KeyEvent) -> io::Result<bool> {
        use ratatui::crossterm::event::{KeyEventKind, KeyModifiers};
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return Ok(false);
        }
        let preview = self.preview.as_mut().unwrap();
        if key.code == KeyCode::Esc {
            if preview.selecting() {
                preview.clear_selection();
            } else {
                self.preview = None;
            }
            return Ok(false);
        }
        let value = self.draft.as_deref().or_else(|| {
            self.sections[self.selection.section]
                .visible()
                .get(self.selection.variable?)?
                .value
                .as_deref()
        });
        if key.code == KeyCode::Char('y') && key.kind == KeyEventKind::Press {
            let value =
                value.ok_or_else(|| io::Error::other("GitLab did not return a value to copy."))?;
            desktop::copy_text(&value[preview.copy_range(value)])?;
            preview.clear_selection();
            return Ok(true);
        }
        if let Some(value) = value
            && (key.code != KeyCode::Char('v') || key.kind == KeyEventKind::Press)
        {
            preview.key(value, key.code);
        }
        Ok(false)
    }

    pub(super) fn original_value(&self) -> Option<&str> {
        self.selected_variable()?.value.as_deref()
    }

    pub(super) fn edit_external(original: Option<&str>) -> io::Result<Option<String>> {
        editor::edit(original)
    }

    pub(super) fn stage_edit(&mut self, value: String) {
        self.draft = Some(value);
        self.preview = Some(Preview::default());
    }

    pub(super) fn take_change(&mut self) -> Option<String> {
        self.preview = Some(Preview::default());
        self.draft.take()
    }

    pub(super) fn replacement_target(&self) -> (&Scope, u64, &Variable) {
        let section = &self.sections[self.selection.section];
        (
            &section.scope,
            section.id.unwrap(),
            self.selected_variable().unwrap(),
        )
    }

    pub(super) fn finish_save(&mut self, result: io::Result<Variable>) -> String {
        let section = &mut self.sections[self.selection.section];
        match result {
            Ok(row) => {
                section.rows.as_mut().unwrap().as_mut().unwrap()[self.selection.variable.unwrap()] = row;
                "Variable value saved to GitLab.".into()
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                section.write_denied = true;
                "GitLab denied the update. Check your role and API token scope; then press R.".into()
            }
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::WouldBlock) => {
                let message = match error.kind() {
                    io::ErrorKind::WouldBlock => "The variable changed on GitLab. Press R to reload before editing.",
                    _ => "The selected variable scope could not be verified. Press R to reload before editing.",
                };
                section.rows = Some(Err(io::Error::other(message)));
                self.selection.variable = None;
                self.preview = None;
                message.into()
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                "GitLab rejected the replacement. For masked values, check GitLab's masking requirements.".into()
            }
            Err(error) => format!("Variable update not confirmed: {error}"),
        }
    }

    pub(super) fn key(&mut self, key: KeyCode) -> Option<usize> {
        match key {
            KeyCode::Enter if !self.on_section() => {
                self.preview = Some(Preview::default());
            }
            KeyCode::PageUp => self.value_scroll = self.value_scroll.saturating_sub(5),
            KeyCode::PageDown => self.value_scroll = self.value_scroll.saturating_add(5),
            KeyCode::Enter | KeyCode::Right if self.on_section() => {
                let section = self.sections.get_mut(self.selection.section)?;
                section.expanded = key == KeyCode::Right || !section.expanded;
                if section.expanded && section.rows.is_none() {
                    return Some(self.selection.section);
                }
            }
            KeyCode::Left => {
                if let Some(section) = self.sections.get_mut(self.selection.section) {
                    section.expanded = false;
                    self.selection.variable = None;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.jump_to_match(self.position().saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') => self.jump_to_match(self.position() + 1),
            _ => (),
        }
        None
    }

    fn position(&self) -> usize {
        self.sections[..self.selection.section]
            .iter()
            .map(|section| 1 + section.visible().len())
            .sum::<usize>()
            + self.selection.variable.map_or(0, |index| index + 1)
    }

    pub(super) fn jump_to_match(&mut self, mut index: usize) {
        for (section, entry) in self.sections.iter().enumerate() {
            let len = 1 + entry.visible().len();
            if index < len {
                self.selection = Selection {
                    section,
                    variable: index.checked_sub(1),
                };
                self.value_scroll = 0;
                return;
            }
            index -= len;
        }
    }

    pub(super) fn panel_matches<'a>(&'a self, results: &mut PanelMatches<'a>) {
        let mut position = 0;
        for section in &self.sections {
            results.add(position, section.label());
            position += 1;
            for variable in section.visible() {
                results.add_best(
                    position,
                    [variable.key.as_str(), variable.environment.as_str()],
                );
                position += 1;
            }
        }
    }

    fn list(&self, height: u16, base: Style, palette: Palette) -> Vec<Line<'static>> {
        let mut skip = self
            .position()
            .saturating_add(1)
            .saturating_sub(usize::from(height));
        let mut rows = Vec::new();
        for (index, section) in self.sections.iter().enumerate() {
            let variables = section.visible();
            let count = 1 + variables.len();
            if skip >= count {
                skip -= count;
                continue;
            }
            let selected_section = index == self.selection.section;
            let style = |selected| {
                if selected {
                    base.fg(palette.background).bg(palette.accent)
                } else {
                    base
                }
            };
            if skip == 0 && rows.len() < usize::from(height) {
                let arrow = if section.expanded { "▾" } else { "▸" };
                let selected = selected_section && self.on_section();
                rows.push(Line::styled(
                    format!(
                        "{} {arrow} {}",
                        if selected { ">" } else { " " },
                        section.label()
                    ),
                    style(selected),
                ));
            }
            for (row, variable) in variables
                .iter()
                .enumerate()
                .skip(skip.saturating_sub(1))
                .take(usize::from(height) - rows.len())
            {
                let selected = selected_section && self.selection.variable == Some(row);
                rows.push(Line::styled(
                    format!(
                        "{}   {} · {}",
                        if selected { ">" } else { " " },
                        variable.key,
                        safe_text(variable.environment.as_bytes())
                    ),
                    style(selected),
                ));
            }
            if rows.len() == usize::from(height) {
                break;
            }
            skip = 0;
        }
        rows
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        content: Rect,
        left_width: u16,
        base: Style,
        palette: Palette,
    ) {
        let Some(section) = self.sections.get(self.selection.section) else {
            return;
        };
        let left = if self.previewing() {
            0
        } else {
            let left = left_width.max(content.width / 3).min(content.width / 2);
            frame.render_widget(
                Paragraph::new(self.list(content.height, base, palette)),
                Rect::new(content.x, content.y, left, content.height),
            );
            left
        };
        let source = match section.scope {
            Scope::Project => "Defined in this project".into(),
            Scope::Group(_) => format!("Defined in group: {}", section.label()),
        };
        let area = Rect::new(
            content.x + left,
            content.y,
            content.width - left,
            content.height,
        );
        let block = palette
            .block(Borders::ALL)
            .title(" CI/CD Variables ")
            .border_style(base.fg(palette.muted));
        let detail = block.inner(area);
        frame.render_widget(block, area);
        if detail.is_empty() {
            return;
        }
        let mut lines = vec![Line::styled(source, base.fg(palette.accent))];
        if let Some(row) = self.selected_variable() {
            let visibility = if row.hidden {
                "Masked and hidden"
            } else if row.masked {
                "Masked"
            } else {
                "Visible in GitLab"
            };
            lines.extend([
                Line::raw(format!("Key: {}", row.key)),
                Line::raw(format!(
                    "Environment: {}",
                    safe_text(row.environment.as_bytes())
                )),
                Line::raw(format!(
                    "{} · {visibility}{}",
                    row.kind,
                    if row.protected { " · Protected" } else { "" }
                )),
            ]);
            if section.write_denied {
                lines.push(Line::raw("Read-only: GitLab denied the update."));
            }
            let meta = Paragraph::new(lines).wrap(Wrap { trim: false });
            let meta_height =
                meta.line_count(detail.width)
                    .min(usize::from(detail.height.saturating_sub(3))) as u16;
            frame.render_widget(
                meta,
                Rect::new(detail.x, detail.y, detail.width, meta_height),
            );
            let area = Rect::new(
                detail.x,
                detail.y + meta_height,
                detail.width,
                detail.height - meta_height,
            );
            let title = if self.editing() {
                " Unsaved value "
            } else if self.preview.as_ref().is_some_and(Preview::selecting) {
                " Value selection "
            } else if self.previewing() {
                " Value preview "
            } else {
                " Value "
            };
            let block = palette
                .block(Borders::ALL)
                .title(title)
                .border_style(base.fg(palette.muted));
            // Leave the value visible even when the terminal is too short for another border.
            let inner = if area.height >= 3 {
                let inner = block.inner(area);
                frame.render_widget(block, area);
                inner
            } else {
                area
            };
            let value = self.draft.as_deref().or(row.value.as_deref());
            if let Some(preview) = &self.preview
                && let Some(value) = value
            {
                let highlight = base.fg(palette.background).bg(palette.accent);
                preview.draw(frame, inner, value, base, highlight);
            } else if !inner.is_empty() {
                let value = match value {
                    Some("") => "(empty)",
                    Some(value) => value,
                    None if row.hidden => "GitLab hides this value. It can only be replaced.",
                    None => "GitLab did not return a value. It can only be replaced.",
                };
                let lines = value
                    .split('\n')
                    .map(|line| {
                        Line::from(safe_text(
                            line.strip_suffix('\r').unwrap_or(line).as_bytes(),
                        ))
                    })
                    .collect::<Vec<_>>();
                let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
                let scroll = if self.value_scroll == 0 {
                    0
                } else {
                    let max_scroll = paragraph
                        .line_count(inner.width)
                        .saturating_sub(usize::from(inner.height));
                    self.value_scroll
                        .min(max_scroll.min(usize::from(u16::MAX)) as u16)
                };
                frame.render_widget(paragraph.scroll((scroll, 0)), inner);
                self.value_scroll = scroll;
            }
            return;
        } else if !section.expanded {
            lines.push(Line::raw("Enter to expand and list variables."));
        } else {
            let message = match &section.rows {
                Some(Ok(rows)) if rows.is_empty() => "No CI/CD variables in this scope.".into(),
                Some(Ok(rows)) => format!("{} variable(s). Select a row below to view or edit its value.", rows.len()),
                Some(Err(error)) if matches!(error.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound) => {
                    match section.scope {
                        Scope::Group(_) => "GitLab denied access to this group's variables. Group Owner or equivalent permissions are required.".into(),
                        Scope::Project => "GitLab denied access to this project's variables. Check your role and API token scope.".into(),
                    }
                }
                Some(Err(error)) => format!("Could not load CI/CD variables: {error}"),
                None => "Loading variables…".into(),
            };
            lines.push(Line::raw(safe_text(message.as_bytes()).into_owned()));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> Variable {
        Variable {
            key: "TOKEN".into(),
            environment: "production".into(),
            kind: "Environment variable",
            protected: true,
            masked: true,
            hidden: false,
            value: Some("current".into()),
        }
    }

    #[test]
    fn inherited_variable_edits_target_the_group_even_when_the_project_has_the_same_key() {
        let (mut view, project) = Variables::new(
            &[
                Scope::Project,
                Scope::Group("team/sub".into()),
                Scope::Group("team".into()),
            ],
            11,
        );
        view.finish_load(project, Ok((11, vec![token()])));
        view.jump_to_match(0);
        assert_eq!(view.key(KeyCode::Enter), Some(0));
        view.finish_load(0, Ok((21, vec![token()])));
        view.key(KeyCode::Down);
        let (scope, id, variable) = view.replacement_target();
        assert!(matches!(scope, Scope::Group(path) if path == "team/sub"));
        assert_eq!(
            (id, variable.key.as_str(), variable.environment.as_str()),
            (21, "TOKEN", "production")
        );
        view.finish_save(Err(io::ErrorKind::PermissionDenied.into()));
        assert!(!view.can_edit());
        view.key(KeyCode::Left);
        assert!(view.on_section());
        view.jump_to_match(3);
        assert_eq!(view.replacement_target().1, 11);
        assert!(view.can_edit());
        view.key(KeyCode::Enter);
        assert!(view.previewing() && !view.editing());
        view.stage_edit("new-current".into());
        assert_eq!(view.take_change().as_deref(), Some("new-current"));
    }
}
