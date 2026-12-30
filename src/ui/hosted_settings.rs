use std::{
    io,
    path::PathBuf,
    thread::{self, JoinHandle},
};

use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Alignment, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Borders, Paragraph, Wrap},
};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use super::{edit_commit_input, panel_search::PanelMatches};
use crate::{
    desktop::Palette,
    preview::safe_text,
    review::{
        Project,
        settings_api::{Category, Client, Input, Scope, Snapshot, Variable},
    },
};

mod variables;
use variables::{
    LoadedVariables, Variables,
    editor::{Editor, TerminalEdit},
};

const VARIABLES_LABEL: &str = "CI/CD Variables";

pub(super) const BINDINGS: &[(&str, &str)] = &[
    ("5", "Show GitLab project and group settings"),
    (
        "Tab / Shift+Tab",
        "Settings: switch between project and parent groups",
    ),
    (
        "Enter",
        "Settings: edit the selected field",
    ),
    ("R", "Settings: reload the current scope"),
    (
        "v",
        "Settings: open CI/CD Variables",
    ),
    (
        "Enter / v / y",
        "CI/CD Variables: preview a value, select text, copy selection or line",
    ),
    (
        "e",
        "CI/CD Variables: edit with $EDITOR",
    ),
];

type Loaded = (Client, Snapshot, Vec<Scope>);

enum Job {
    Load(JoinHandle<io::Result<Loaded>>),
    Save(JoinHandle<io::Result<Value>>),
    LoadVariables(usize, JoinHandle<io::Result<LoadedVariables>>),
    SaveVariable(JoinHandle<io::Result<Variable>>),
    EditVariable(JoinHandle<io::Result<Option<String>>>),
}

impl Job {
    fn finished(&self) -> bool {
        match self {
            Self::Load(job) => job.is_finished(),
            Self::Save(job) => job.is_finished(),
            Self::LoadVariables(_, job) => job.is_finished(),
            Self::SaveVariable(job) => job.is_finished(),
            Self::EditVariable(job) => job.is_finished(),
        }
    }
}

#[derive(Default)]
pub(super) struct HostedSettings {
    started: bool,
    root: Option<PathBuf>,
    project: Option<Project>,
    client: Option<Client>,
    scopes: Vec<Scope>,
    scope: usize,
    snapshot: Option<Snapshot>,
    variables: Option<Variables>,
    cursor: usize,
    detail_scroll: u16,
    max_detail_scroll: u16,
    draft: Option<String>,
    pending: Option<Job>,
    terminal_editor: Option<TerminalEdit>,
    body: Rect,
    status: String,
}

impl HostedSettings {
    pub(super) fn open(&mut self, root: Option<PathBuf>, project: Option<Project>) {
        if self.started {
            return;
        }
        self.started = true;
        self.root = root;
        self.project = project;
        self.scopes = vec![Scope::Project];
        self.refresh();
    }

    pub(super) fn busy(&self) -> bool {
        self.pending.is_some() || self.terminal_editor.is_some()
    }

    pub(super) fn terminal_editing(&self) -> bool {
        self.terminal_editor.is_some()
    }

    pub(super) fn editing(&self) -> bool {
        self.terminal_editing()
            || self.draft.is_some()
            || self.variables.as_ref().is_some_and(Variables::editing)
            || matches!(
                self.pending,
                Some(Job::SaveVariable(_) | Job::EditVariable(_))
            )
    }

    pub(super) fn captures_keys(&self) -> bool {
        self.editing() || self.variables.as_ref().is_some_and(Variables::previewing)
    }

    fn open_variables(&mut self) {
        let (view, current) = Variables::new(
            &self.scopes[self.scope..],
            self.snapshot.as_ref().unwrap().target(),
        );
        self.variables = Some(view);
        self.load_variable_section(current);
    }

    fn load_variable_section(&mut self, section: usize) {
        let (scope, id) = self.variables.as_ref().unwrap().section_target(section);
        let client = self.client.clone().unwrap();
        self.status.clear();
        self.pending = Some(Job::LoadVariables(
            section,
            thread::spawn(move || client.variables(&scope, id)),
        ));
    }

    pub(super) fn refresh(&mut self) {
        if self.busy() || self.editing() {
            return;
        }
        let scope = self.scopes[self.scope].clone();
        let client = self.client.clone();
        let (root, project) = if client.is_none() {
            (self.root.clone(), self.project.clone())
        } else {
            (None, None)
        };
        self.snapshot = None;
        if let Some(view) = &mut self.variables {
            *view = Variables::default();
        }
        self.status.clear();
        self.pending = Some(Job::Load(thread::spawn(move || {
            let client = match client {
                Some(client) => client.reauthenticate()?,
                None => Client::open(root.as_deref(), project)?,
            };
            let (snapshot, scopes) = client.load(&scope)?;
            Ok((client, snapshot, scopes))
        })));
    }

    pub(super) fn tick(&mut self) -> bool {
        if let Some(editor) = &mut self.terminal_editor {
            if let Some(result) = editor.poll() {
                self.terminal_editor = None;
                self.finish_variable_edit(result);
                return true;
            }
            return editor.take_dirty();
        }
        if !self.pending.as_ref().is_some_and(Job::finished) {
            return false;
        }
        match self.pending.take().unwrap() {
            Job::Load(job) => match joined(job) {
                Ok((client, snapshot, scopes)) => {
                    self.client = Some(client);
                    self.cursor = self.cursor.min(snapshot.fields.len());
                    self.snapshot = Some(snapshot);
                    if !scopes.is_empty() {
                        self.scopes = scopes;
                    }
                    if self.variables.is_some() {
                        self.open_variables();
                    }
                }
                Err(error) => self.status = format!("{error}  R to retry."),
            },
            Job::Save(job) => match joined(job) {
                Ok(value) => {
                    self.snapshot.as_mut().unwrap().fields[self.cursor].1 = value;
                    self.draft = None;
                    self.detail_scroll = 0;
                    self.status = "Saved to GitLab.".into();
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    self.snapshot.as_mut().unwrap().editable = false;
                    self.draft = None;
                    self.status = "GitLab denied the update. Check your role and API token scope; then press R.".into();
                }
                Err(error) => self.status = format!("Save not confirmed: {error}"),
            },
            Job::LoadVariables(section, job) => {
                self.variables
                    .as_mut()
                    .unwrap()
                    .finish_load(section, joined(job));
            }
            Job::SaveVariable(job) => {
                self.status = self.variables.as_mut().unwrap().finish_save(joined(job));
            }
            Job::EditVariable(job) => self.finish_variable_edit(joined(job)),
        }
        true
    }

    fn finish_variable_edit(&mut self, result: io::Result<Option<String>>) {
        match result {
            Ok(Some(value)) => {
                self.variables.as_mut().unwrap().stage_edit(value);
                self.status =
                    "Review the edited value. Ctrl+S saves to GitLab; Esc discards it.".into();
            }
            Ok(None) => self.status = "No changes to save.".into(),
            Err(error) => self.status = error.to_string(),
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) {
        if let Some(editor) = &self.terminal_editor {
            if key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::ALT)
                && key.code == KeyCode::Char('q')
            {
                self.terminal_editor = None;
                self.finish_variable_edit(Ok(None));
            } else {
                editor.key(key);
            }
            return;
        }
        if self.busy() {
            return;
        }
        if self.editing() {
            self.edit_key(key);
            return;
        }
        if let Some(view) = &self.variables {
            if key.code == KeyCode::Char('e')
                && key.modifiers.is_empty()
                && key.kind == KeyEventKind::Press
                && view.can_edit()
            {
                let original = view.original_value().map(str::to_owned);
                self.status.clear();
                match Editor::from_env() {
                    Ok(editor) if editor.embedded() => {
                        match TerminalEdit::start(editor, original, self.body) {
                            Ok(editor) => self.terminal_editor = Some(editor),
                            Err(error) => self.finish_variable_edit(Err(error)),
                        }
                    }
                    Ok(editor) => {
                        self.pending = Some(Job::EditVariable(thread::spawn(move || {
                            editor.edit_desktop(original)
                        })));
                    }
                    Err(error) => self.finish_variable_edit(Err(error)),
                }
                return;
            }
            if view.previewing() {
                self.variable_preview_key(key);
                return;
            }
        }
        match (key.code, key.modifiers) {
            (KeyCode::Tab, KeyModifiers::NONE) | (KeyCode::BackTab, _) if self.scopes.len() > 1 => {
                let len = self.scopes.len();
                self.scope =
                    (self.scope + if key.code == KeyCode::Tab { 1 } else { len - 1 }) % len;
                self.cursor = 0;
                self.detail_scroll = 0;
                self.refresh();
            }
            (KeyCode::Char('R'), _)
                if key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                    && key.kind == KeyEventKind::Press =>
            {
                self.refresh()
            }
            (KeyCode::Esc, KeyModifiers::NONE) if self.variables.is_some() => {
                self.variables = None;
                self.status.clear();
            }
            (_, KeyModifiers::NONE) if self.variables.is_some() => {
                let view = self.variables.as_mut().unwrap();
                if let Some(section) = view.key(key.code) {
                    self.load_variable_section(section);
                } else if view.previewing() {
                    self.status.clear();
                }
            }
            (KeyCode::Char('v'), KeyModifiers::NONE) if self.snapshot.is_some() => {
                self.cursor = self.snapshot.as_ref().unwrap().fields.len();
                self.open_variables();
            }
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.jump_to_match(self.cursor.saturating_sub(1))
            }
            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => {
                if self
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| self.cursor < snapshot.fields.len())
                {
                    self.jump_to_match(self.cursor + 1);
                }
            }
            (KeyCode::PageDown, KeyModifiers::NONE) => {
                self.detail_scroll = self
                    .detail_scroll
                    .saturating_add(1)
                    .min(self.max_detail_scroll)
            }
            (KeyCode::PageUp, KeyModifiers::NONE) => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1)
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                if let Some(snapshot) = &self.snapshot {
                    if self.cursor == snapshot.fields.len() {
                        self.open_variables();
                    } else if snapshot.editable {
                        self.draft = Some(value_text(&snapshot.fields[self.cursor].1).to_owned());
                        self.detail_scroll = 0;
                        self.status.clear();
                    }
                }
            }
            _ => (),
        }
    }

    fn variable_preview_key(&mut self, key: KeyEvent) {
        match self.variables.as_mut().unwrap().preview_key(key) {
            Ok(true) => self.status = "Copied to clipboard.".into(),
            Ok(false) if key.code == KeyCode::Esc => self.status.clear(),
            Ok(false) => (),
            Err(error) => self.status = error.to_string(),
        }
    }

    fn edit_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL)
        {
            self.draft = None;
            if let Some(view) = &mut self.variables {
                view.cancel_edit();
            }
            self.status.clear();
            self.detail_scroll = 0;
            return;
        }
        if let Some(view) = &mut self.variables {
            if key.code == KeyCode::Char('s') && key.modifiers == KeyModifiers::CONTROL {
                if key.kind != KeyEventKind::Press {
                    return;
                }
                let Some(value) = view.take_change() else {
                    self.status = "No changes to save.".into();
                    return;
                };
                let (scope, id, variable) = view.replacement_target();
                let (client, scope, variable) = (
                    self.client.clone().unwrap(),
                    scope.clone(),
                    variable.clone(),
                );
                self.status.clear();
                self.pending = Some(Job::SaveVariable(thread::spawn(move || {
                    client.update_variable(&scope, id, &variable, value)
                })));
            } else {
                self.variable_preview_key(key);
            }
            return;
        }
        let snapshot = self.snapshot.as_ref().unwrap();
        let (field, previous) = &snapshot.fields[self.cursor];
        let draft = self.draft.as_mut().unwrap();
        if key.code == KeyCode::Char('s') && key.modifiers == KeyModifiers::CONTROL {
            if key.kind != KeyEventKind::Press {
                return;
            }
            let value = match field.parse(draft) {
                Ok(value) if value == *previous => {
                    self.draft = None;
                    self.status = "No changes to save.".into();
                    return;
                }
                Ok(value) => value,
                Err(error) => {
                    self.status = error.to_string();
                    return;
                }
            };
            let (client, scope, id, field) = (
                self.client.clone().unwrap(),
                self.scopes[self.scope].clone(),
                snapshot.target(),
                *field,
            );
            self.status.clear();
            self.pending = Some(Job::Save(thread::spawn(move || {
                client.save(&scope, id, field, value)
            })));
            return;
        }
        if key.modifiers.is_empty() && matches!(key.code, KeyCode::Left | KeyCode::Right) {
            let choices: &[_] = match field.input {
                Input::Toggle => &["false", "true"],
                Input::Choice(choices) => choices,
                _ => return,
            };
            let next = choices
                .iter()
                .position(|&value| value == draft)
                .map_or(0, |index| {
                    (index
                        + if key.code == KeyCode::Right {
                            1
                        } else {
                            choices.len() - 1
                        })
                        % choices.len()
                });
            *draft = choices[next].into();
        } else if key.code == KeyCode::Char('u')
            && key.modifiers == KeyModifiers::CONTROL
            && matches!(field.input, Input::Text | Input::Description)
        {
            draft.clear();
        } else if matches!(field.input, Input::Text | Input::Description) {
            edit_commit_input(draft, key, matches!(field.input, Input::Description));
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(editor) = &self.terminal_editor {
            editor.paste(text);
            return;
        }
        if self.busy() {
            return;
        }
        if let Some(draft) = &mut self.draft {
            let mode = self.snapshot.as_ref().unwrap().fields[self.cursor].0.input;
            if matches!(mode, Input::Text | Input::Description) {
                draft.extend(text.replace("\r\n", "\n").chars().filter(|&ch| {
                    !ch.is_control()
                        || matches!(mode, Input::Description) && matches!(ch, '\n' | '\t')
                }));
            }
        }
    }

    pub(super) fn panel_matches<'a>(&'a self, results: &mut PanelMatches<'a>) {
        if let Some(view) = &self.variables {
            view.panel_matches(results);
        } else if let Some(snapshot) = &self.snapshot {
            for (index, (field, value)) in snapshot.fields.iter().enumerate() {
                results.add_best(
                    index,
                    [field.label, field.category.label(), value_text(value)],
                );
            }
            results.add(snapshot.fields.len(), VARIABLES_LABEL);
        }
    }

    pub(super) fn jump_to_match(&mut self, index: usize) {
        if let Some(view) = &mut self.variables {
            view.jump_to_match(index);
        } else {
            self.cursor = index;
        }
        self.detail_scroll = 0;
    }

    pub(super) fn bindings(&self, width: u16) -> Line<'static> {
        if let Some(view) = &self.variables {
            let hint = if self.busy() {
                " CI/CD Variables "
            } else if view.editing() {
                " Ctrl+S Save to GitLab · Esc Discard "
            } else if view.previewing() {
                if view.can_edit() {
                    " ↑↓←→ Move · v Select · y Copy · e Edit · Esc Back "
                } else {
                    " ↑↓←→ Move · v Select · y Copy · Esc Back "
                }
            } else if view.on_section() {
                " Enter Expand/fold · Esc Back · R Reload "
            } else if view.can_edit() {
                " Enter Preview · e Edit · Esc Back · R Reload "
            } else {
                " Enter Preview · Esc Back · R Reload "
            };
            let scope = "· Tab Scope ";
            let mut line = Line::from(if view.editing() && hint.width() > usize::from(width) {
                " Ctrl+S Save · Esc Cancel "
            } else {
                hint
            });
            if !self.busy()
                && !view.editing()
                && !view.previewing()
                && self.scopes.len() > 1
                && line.width() + scope.width() <= usize::from(width)
            {
                line.spans.push(Span::raw(scope));
            }
            return line.alignment(Alignment::Center);
        }
        let edit = if self.draft.is_some() {
            " Ctrl+S Save · Esc Cancel "
        } else if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| self.cursor == snapshot.fields.len())
        {
            " Enter Open "
        } else if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.editable)
        {
            " Enter Edit "
        } else {
            ""
        };
        let scope = if self.scopes.len() > 1 {
            " Tab Scope "
        } else {
            ""
        };
        let full = if self.editing() {
            let input = self.snapshot.as_ref().unwrap().fields[self.cursor].0.input;
            let hint = match input {
                Input::Toggle | Input::Choice(_) => "←/→ Change choice",
                Input::Text => "Ctrl+U Clear text",
                Input::Description => "Ctrl+U Clear text · Alt+Enter New line",
            };
            format!("{edit}· {hint} ")
        } else {
            format!(" ↑↓/jk Select {scope}{edit} v Variables · R Reload · ? Keys ")
        };
        let short = if self.editing() {
            edit.into()
        } else {
            format!("{scope}{edit} v Variables · R Reload ")
        };
        Line::from(if full.width() <= usize::from(width) {
            full
        } else {
            short
        })
        .alignment(Alignment::Center)
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        body: Rect,
        left_width: u16,
        base: Style,
        palette: Palette,
    ) {
        self.body = body;
        let Some(scope) = self.scopes.get(self.scope) else {
            return;
        };
        let identity = self.client.as_ref().map(|client| match scope {
            Scope::Project => client.identity(),
            Scope::Group(path) => client.group_identity(path),
        });
        let target = identity.as_deref().unwrap_or("GitLab");
        let accent = base.fg(palette.accent);
        let mode = match (&self.pending, &self.snapshot) {
            (Some(Job::Load(_) | Job::LoadVariables(_, _)), _) => "Loading…",
            (Some(Job::Save(_) | Job::SaveVariable(_)), _) => "Saving…",
            (Some(Job::EditVariable(_)), _) => "Editor open…",
            _ if self.terminal_editing() => "Editor open…",
            _ if self.editing() => "Unsaved edit",
            (_, Some(_)) if self.variables.is_some() => "CI/CD Variables",
            (_, Some(snapshot)) if snapshot.editable => "Editable",
            (_, Some(_)) => "Read-only",
            _ => "Unavailable",
        };
        let heading = Line::from(vec![
            Span::styled(
                format!(
                    " {} ({}/{}) · {mode}  ",
                    scope.kind(),
                    self.scope + 1,
                    self.scopes.len()
                ),
                accent,
            ),
            Span::raw(safe_text(target.as_bytes())),
        ]);
        let block = palette
            .block(Borders::ALL)
            .title(heading)
            .border_style(base.fg(palette.muted));
        let mut content = block.inner(body);
        frame.render_widget(block, body);
        if !self.status.is_empty() {
            let message =
                Paragraph::new(safe_text(self.status.as_bytes())).wrap(Wrap { trim: true });
            let height = if content.width == 0 {
                0
            } else {
                message
                    .line_count(content.width)
                    .min(usize::from(content.height)) as u16
            };
            frame.render_widget(
                message.style(base.fg(palette.yellow)),
                Rect::new(content.x, content.bottom() - height, content.width, height),
            );
            content.height -= height;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if let Some(view) = &mut self.variables {
            view.draw(frame, content, left_width, base, palette);
            if let Some(editor) = &mut self.terminal_editor
                && let Err(error) = editor.draw(frame, body, base, palette)
            {
                self.terminal_editor = None;
                self.finish_variable_edit(Err(error));
                self.draw(frame, body, left_width, base, palette);
            }
            return;
        }
        let left = left_width.min(content.width / 2);
        let list = Rect::new(content.x, content.y, left, content.height);
        frame.render_widget(
            settings_list(snapshot, self.cursor, content.height, base, palette),
            list,
        );
        let detail = Rect::new(
            content.x + left,
            content.y,
            content.width - left,
            content.height,
        );
        let Some((field, value)) = snapshot.fields.get(self.cursor) else {
            frame.render_widget(
                Paragraph::new("Open to view and edit CI/CD variable values, environment scopes, and protection details.")
                    .wrap(Wrap { trim: true })
                    .block(
                        palette
                            .block(Borders::ALL)
                            .title(" CI/CD Variables ")
                            .border_style(base.fg(palette.muted)),
                    ),
                detail,
            );
            return;
        };
        let block = palette
            .block(Borders::ALL)
            .title(format!(" {} ", field.label))
            .border_style(base.fg(palette.muted));
        let inner = block.inner(detail);
        frame.render_widget(block, detail);
        let text = self.draft.as_deref().unwrap_or_else(|| value_text(value));
        let mut lines = text
            .split('\n')
            .map(|line| Line::from(safe_text(line.as_bytes())))
            .collect::<Vec<_>>();
        if self.editing() {
            match field.input {
                Input::Toggle | Input::Choice(_) => {
                    let choices = match field.input {
                        Input::Choice(choices) => choices.join(" / "),
                        _ => "false / true".into(),
                    };
                    lines.push(Line::raw(""));
                    lines.push(Line::styled(format!("←/→  {choices}"), accent));
                }
                _ => lines
                    .last_mut()
                    .unwrap()
                    .spans
                    .push(Span::styled("▏", accent)),
            }
        } else if text.is_empty() {
            lines[0] = Line::styled("Not set", base.fg(palette.muted));
        }
        let detail = Paragraph::new(lines).wrap(Wrap { trim: false });
        if inner.width > 0 {
            let max_scroll = detail
                .line_count(inner.width)
                .saturating_sub(usize::from(inner.height))
                .min(usize::from(u16::MAX)) as u16;
            self.max_detail_scroll = max_scroll;
            self.detail_scroll = self.detail_scroll.min(max_scroll);
            let offset = if self.editing() {
                max_scroll
            } else {
                self.detail_scroll
            };
            frame.render_widget(detail.scroll((offset, 0)), inner);
        }
    }
}

fn settings_list(
    snapshot: &Snapshot,
    cursor: usize,
    height: u16,
    base: Style,
    palette: Palette,
) -> Paragraph<'static> {
    let mut rows = Vec::new();
    let mut previous = None;
    let mut selected_row = 0;
    let fields = snapshot
        .fields
        .iter()
        .map(|(field, _)| (field.category, field.label));
    for (index, (category, label)) in fields
        .chain([(Category::CiCd, VARIABLES_LABEL)])
        .enumerate()
    {
        if previous != Some(category) {
            rows.push(Line::styled(category.label(), base.fg(palette.muted)));
            previous = Some(category);
        }
        if index == cursor {
            selected_row = rows.len();
            rows.push(Line::styled(
                format!("> {label}"),
                base.fg(palette.background).bg(palette.accent),
            ));
        } else {
            rows.push(Line::from(vec![Span::raw("  "), Span::raw(label)]));
        }
    }
    let start = selected_row
        .saturating_add(1)
        .saturating_sub(usize::from(height));
    Paragraph::new(rows).scroll((start as u16, 0))
}

fn joined<T>(job: JoinHandle<io::Result<T>>) -> io::Result<T> {
    job.join()
        .map_err(|_| io::Error::other("Settings worker stopped unexpectedly."))?
}

fn value_text(value: &Value) -> &str {
    value.as_str().unwrap_or_else(|| {
        if value.as_bool() == Some(true) {
            "true"
        } else {
            "false"
        }
    })
}
