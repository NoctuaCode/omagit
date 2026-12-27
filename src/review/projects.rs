use std::{
    collections::BTreeMap,
    env, io,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    thread::{self, JoinHandle},
};

use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Borders, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use super::{Catalog, Project, Repository, ServerList, discover_servers, step};
use crate::{
    config::Settings, desktop::Palette, preview::safe_text, ui::panel_search::PanelMatches,
    workspace::path_label,
};

pub(crate) enum Choice {
    Local,
    Remote(Project),
}

#[derive(Default)]
pub(crate) struct Projects {
    servers: Option<ServerList>,
    catalog: Option<Catalog>,
    tree: ProjectTree,
    focus: Pane,
    editor: Option<CloneEditor>,
    clone_state: Option<CloneState>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Pane {
    #[default]
    Servers,
    Projects,
}

struct ProjectTree {
    groups: Vec<Group>,
    indexed: usize,
    rows: Vec<TreeRow>,
    cursor: usize,
    top: usize,
}

#[derive(Default)]
struct Group {
    name: Rc<str>,
    groups: BTreeMap<Rc<str>, usize>,
    projects: Vec<usize>,
    expanded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Group(usize),
    Project(usize),
}

#[derive(Clone, Copy)]
struct TreeRow {
    entry: Entry,
    depth: usize,
}

impl Default for ProjectTree {
    fn default() -> Self {
        Self {
            groups: vec![Group::default()],
            indexed: 0,
            rows: Vec::new(),
            cursor: 0,
            top: 0,
        }
    }
}

impl ProjectTree {
    fn update(&mut self, repositories: &[Repository]) {
        if self.indexed == repositories.len() {
            return;
        }
        for (index, repository) in repositories.iter().enumerate().skip(self.indexed) {
            let mut parent = 0;
            let mut parts = repository.path.split('/').peekable();
            while let Some(name) = parts.next() {
                if parts.peek().is_none() {
                    self.groups[parent].projects.push(index);
                } else {
                    parent = if let Some(&group) = self.groups[parent].groups.get(name) {
                        group
                    } else {
                        let group = self.groups.len();
                        let name: Rc<str> = name.into();
                        self.groups[parent].groups.insert(name.clone(), group);
                        self.groups.push(Group {
                            name,
                            ..Group::default()
                        });
                        group
                    };
                }
            }
        }
        self.indexed = repositories.len();
        self.rebuild();
    }

    fn selected(&self) -> Option<TreeRow> {
        self.rows.get(self.cursor).copied()
    }

    fn rebuild(&mut self) {
        // Pages can insert groups above the highlight. Keep the entry, not its row number.
        let selected = self.selected().map(|row| row.entry);
        self.rows.clear();
        let mut pending = Vec::new();
        self.push_children(&mut pending, 0, 0);
        while let Some(row) = pending.pop() {
            if let Entry::Group(group) = row.entry
                && self.groups[group].expanded
            {
                self.push_children(&mut pending, group, row.depth + 1);
            }
            self.rows.push(row);
        }
        self.cursor = selected
            .and_then(|entry| self.rows.iter().position(|row| row.entry == entry))
            .unwrap_or(0);
    }

    fn push_children(&self, rows: &mut Vec<TreeRow>, group: usize, depth: usize) {
        let group = &self.groups[group];
        rows.extend(group.projects.iter().rev().map(|&index| TreeRow {
            entry: Entry::Project(index),
            depth,
        }));
        rows.extend(group.groups.values().rev().map(|&index| TreeRow {
            entry: Entry::Group(index),
            depth,
        }));
    }

    fn toggle(&mut self, group: usize) {
        self.groups[group].expanded = !self.groups[group].expanded;
        self.rebuild();
    }

    fn right(&mut self) {
        if let Some(TreeRow {
            entry: Entry::Group(group),
            ..
        }) = self.selected()
        {
            if self.groups[group].expanded {
                self.cursor += 1;
            } else {
                self.toggle(group);
            }
        }
    }

    fn left(&mut self) -> bool {
        let Some(row) = self.selected() else {
            return false;
        };
        if let Entry::Group(group) = row.entry
            && self.groups[group].expanded
        {
            self.toggle(group);
            return true;
        }
        if let Some(parent) = self.rows[..self.cursor]
            .iter()
            .rposition(|candidate| candidate.depth < row.depth)
        {
            self.cursor = parent;
            return true;
        }
        false
    }
}

struct CloneEditor {
    project: Project,
    input: String,
    error: Option<&'static str>,
}

enum CloneState {
    Running {
        destination: String,
        job: JoinHandle<io::Result<()>>,
    },
    Finished {
        destination: String,
        result: io::Result<()>,
    },
}

impl Projects {
    pub(crate) fn project_count(&self) -> usize {
        self.catalog
            .as_ref()
            .map_or(0, |catalog| catalog.repositories.len())
    }

    pub(crate) fn open(&mut self) {
        if self.servers.is_none() {
            self.refresh_servers(false);
        }
    }

    fn refresh_servers(&mut self, has_local: bool) {
        let (entries, warning) = discover_servers();
        let offset = usize::from(has_local);
        let cursor = self
            .servers
            .as_ref()
            .and_then(|list| list.entries.get(list.cursor.checked_sub(offset)?))
            .and_then(|server| entries.iter().position(|entry| entry == server))
            .map_or(0, |index| index + offset);
        if self
            .catalog
            .as_ref()
            .is_some_and(|catalog| !entries.contains(&catalog.server))
        {
            self.catalog = None;
            self.tree = ProjectTree::default();
        }
        self.servers = Some(ServerList {
            entries,
            cursor,
            top: 0,
            warning,
        });
    }

    pub(crate) fn tick(&mut self, active: bool) -> bool {
        let changed = self.catalog.as_mut().is_some_and(|catalog| {
            let changed = catalog.tick(active, None);
            self.tree.update(&catalog.repositories);
            changed
        });
        if matches!(&self.clone_state, Some(CloneState::Running { job, .. }) if job.is_finished())
            && let Some(CloneState::Running { destination, job }) = self.clone_state.take()
        {
            let result = job
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("Clone task stopped unexpectedly.")));
            self.clone_state = Some(CloneState::Finished {
                destination,
                result,
            });
            return true;
        }
        changed
    }

    pub(crate) fn busy(&self) -> bool {
        self.cloning()
            || self
                .catalog
                .as_ref()
                .is_some_and(|catalog| catalog.updates.is_some())
    }

    pub(crate) fn cloning(&self) -> bool {
        matches!(self.clone_state, Some(CloneState::Running { .. }))
    }

    pub(crate) fn modal(&self) -> bool {
        self.editor.is_some()
    }

    pub(crate) fn paste(&mut self, text: &str) {
        if let Some(editor) = &mut self.editor {
            editor.input.push_str(text);
            editor.error = None;
        }
    }

    pub(crate) fn key(
        &mut self,
        key: KeyEvent,
        directory: &Path,
        has_local: bool,
    ) -> Option<Choice> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if self.modal() {
            self.edit_clone_path(key, directory);
            return None;
        }
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.navigate(true, 1, has_local),
            KeyCode::Char('k') | KeyCode::Up => self.navigate(false, 1, has_local),
            KeyCode::PageDown => self.navigate(true, 8, has_local),
            KeyCode::PageUp => self.navigate(false, 8, has_local),
            _ if key.kind != KeyEventKind::Press => (),
            KeyCode::Esc => self.focus = Pane::Servers,
            KeyCode::Left => {
                if self.focus == Pane::Projects && !self.tree.left() {
                    self.focus = Pane::Servers;
                }
            }
            KeyCode::Right if self.focus == Pane::Projects => self.tree.right(),
            KeyCode::Right => self.focus = Pane::Projects,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Pane::Servers => Pane::Projects,
                    Pane::Projects => Pane::Servers,
                };
            }
            KeyCode::Enter if self.focus == Pane::Servers => {
                let list = self.servers.as_ref()?;
                if has_local && list.cursor == 0 {
                    return Some(Choice::Local);
                }
                let server = list.entries.get(list.cursor - usize::from(has_local))?;
                if !self
                    .catalog
                    .as_ref()
                    .is_some_and(|catalog| catalog.server == *server)
                {
                    self.catalog = Some(Catalog::new(server.clone()));
                    self.tree = ProjectTree::default();
                }
                self.focus = Pane::Projects;
            }
            KeyCode::Enter => match self.tree.selected()?.entry {
                Entry::Group(group) => self.tree.toggle(group),
                Entry::Project(_) => return self.highlighted_project().map(Choice::Remote),
            },
            KeyCode::Char('c') if self.focus == Pane::Projects && !self.cloning() => {
                if let Some(project) = self.highlighted_project() {
                    self.editor = Some(CloneEditor {
                        project,
                        input: String::new(),
                        error: None,
                    });
                }
            }
            KeyCode::Char('R') if self.focus == Pane::Servers => self.refresh_servers(has_local),
            KeyCode::Char('R') => {
                if let Some(catalog) = &mut self.catalog {
                    *catalog = Catalog::new(catalog.server.clone());
                    self.tree = ProjectTree::default();
                }
            }
            _ => (),
        }
        None
    }

    fn navigate(&mut self, down: bool, amount: usize, has_local: bool) {
        match self.focus {
            Pane::Servers => {
                if let Some(list) = &mut self.servers {
                    list.cursor = step(
                        list.cursor,
                        down,
                        amount,
                        list.entries.len() + usize::from(has_local),
                    );
                }
            }
            Pane::Projects => {
                self.tree.cursor = step(self.tree.cursor, down, amount, self.tree.rows.len());
            }
        }
    }

    pub(crate) fn panel_matches<'a>(
        &'a self,
        matches: &mut PanelMatches<'a>,
        has_local: bool,
    ) -> &'static str {
        match self.focus {
            Pane::Servers => {
                if has_local {
                    matches.add(0, "Local checkout");
                }
                if let Some(list) = &self.servers {
                    for (index, server) in list.entries.iter().enumerate() {
                        matches.add(index + usize::from(has_local), server.label());
                    }
                }
                "Servers"
            }
            Pane::Projects => {
                if let Some(catalog) = &self.catalog {
                    for (index, row) in self.tree.rows.iter().enumerate() {
                        let label = match row.entry {
                            Entry::Group(group) => self.tree.groups[group].name.as_ref(),
                            Entry::Project(project) => catalog.repositories[project].path.as_str(),
                        };
                        matches.add(index, label);
                    }
                }
                "Projects"
            }
        }
    }

    pub(crate) fn jump_to_match(&mut self, index: usize) {
        match self.focus {
            Pane::Servers => {
                if let Some(list) = &mut self.servers {
                    list.cursor = index;
                }
            }
            Pane::Projects => self.tree.cursor = index,
        }
    }

    fn highlighted_project(&self) -> Option<Project> {
        let catalog = self.catalog.as_ref()?;
        let Entry::Project(index) = self.tree.selected()?.entry else {
            return None;
        };
        let row = &catalog.repositories[index];
        Some(catalog.server.project(&row.path, None))
    }

    fn edit_clone_path(&mut self, key: KeyEvent, directory: &Path) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('u') {
            editor.input.clear();
            editor.error = None;
            return;
        }
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return;
        }
        match key.code {
            KeyCode::Esc => self.editor = None,
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                let path = match resolve_clone_path(&editor.input, directory) {
                    Ok(path) => path,
                    Err(error) => {
                        editor.error = Some(error);
                        return;
                    }
                };
                let editor = self.editor.take().expect("path editor is open");
                let destination = path_label(&path);
                self.clone_state = Some(
                    match thread::Builder::new().spawn(move || editor.project.clone_into(&path)) {
                        Ok(job) => CloneState::Running { destination, job },
                        Err(error) => CloneState::Finished {
                            destination,
                            result: Err(io::Error::other(format!(
                                "Could not start clone task: {error}"
                            ))),
                        },
                    },
                );
            }
            KeyCode::Backspace => {
                editor.input.pop();
                editor.error = None;
            }
            KeyCode::Char(ch) if !ch.is_control() => {
                editor.input.push(ch);
                editor.error = None;
            }
            _ => (),
        }
    }

    pub(crate) fn bindings(&self) -> Line<'static> {
        let text = if self.modal() {
            " Enter Clone · Esc Cancel · Ctrl+U Clear "
        } else if self.focus == Pane::Servers {
            " Enter Open · Tab Focus · ↑↓ Move · R Refresh "
        } else {
            match self.tree.selected().map(|row| row.entry) {
                Some(Entry::Group(_)) => {
                    " Enter Toggle group · ←/→ Navigate · Esc Servers · R Refresh "
                }
                Some(Entry::Project(_)) if !self.cloning() => {
                    " Enter Select · c Clone · ← Parent · Esc Servers · R Refresh "
                }
                Some(Entry::Project(_)) => " Cloning… · Enter Select · ← Parent · Esc Servers ",
                None => " Esc Servers · R Refresh ",
            }
        };
        Line::from(text).alignment(Alignment::Center)
    }

    pub(crate) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        mut left: Rect,
        mut right: Rect,
        settings: Settings,
        palette: Palette,
        current: &str,
        local: Option<&str>,
    ) {
        let base = Style::default()
            .fg(palette.foreground)
            .bg(palette.surface(settings.transparent));
        let muted = base.fg(palette.muted);
        let accent = base.fg(palette.accent).add_modifier(Modifier::BOLD);
        let selected = base.add_modifier(Modifier::REVERSED);
        let warning = base.fg(palette.yellow);
        let width = left.width + right.width;
        if left.height > 2 {
            let current = if current.is_empty() { "None" } else { current };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" Current: ", accent),
                    Span::raw(safe_text(current.as_bytes())),
                ]))
                .style(base),
                Rect::new(left.x, left.y, width, 1),
            );
            left.y += 1;
            right.y += 1;
            left.height -= 1;
            right.height -= 1;
        }
        if let Some(state) = &self.clone_state {
            let (text, style) = match state {
                CloneState::Running { destination, .. } => {
                    (format!("Cloning to {destination}…"), accent)
                }
                CloneState::Finished {
                    destination,
                    result: Ok(()),
                } => (format!("Cloned to {destination}"), base.fg(palette.green)),
                CloneState::Finished {
                    destination,
                    result: Err(error),
                } => (
                    format!("Clone failed: {error} · Destination: {destination}"),
                    warning,
                ),
            };
            let mut area = Rect::new(left.x, left.y, width, left.height);
            bottom_note(frame, &mut area, &text, style);
            left.height = area.height;
            right.height = area.height;
        }

        let servers_focused = self.focus == Pane::Servers;
        let panel = palette
            .block(Borders::TOP)
            .border_style(if servers_focused { accent } else { muted })
            .title(" Servers ");
        let mut inner = panel.inner(left);
        frame.render_widget(panel, left);
        if let Some(list) = &mut self.servers {
            bottom_note(frame, &mut inner, &list.warning, warning);
            let offset = usize::from(local.is_some());
            let len = list.entries.len() + offset;
            let range = visible_rows(inner, &mut list.top, list.cursor, len);
            for index in range {
                let style = if servers_focused && index == list.cursor {
                    selected
                } else {
                    base
                };
                let row = index - list.top;
                if let Some(local) = local.filter(|_| index == 0) {
                    render_row(frame, inner, row, "Local checkout · ", local, style);
                } else {
                    let server = &list.entries[index - offset];
                    let open = self
                        .catalog
                        .as_ref()
                        .is_some_and(|catalog| catalog.server == *server);
                    let marker = if open { "> " } else { "  " };
                    render_row(frame, inner, row, marker, &server.label(), style);
                }
            }
            if list.entries.is_empty() && offset < usize::from(inner.height) {
                let area = Rect::new(
                    inner.x,
                    inner.y + offset as u16,
                    inner.width,
                    inner.height - offset as u16,
                );
                frame.render_widget(
                    Paragraph::new("No configured servers. Sign in with gh or glab, then press R.")
                        .style(muted)
                        .wrap(Wrap { trim: false }),
                    area,
                );
            }
        }

        let panel = palette
            .block(Borders::TOP | Borders::LEFT)
            .border_style(if servers_focused { muted } else { accent });
        let panel = if let Some(catalog) = &self.catalog {
            let status = if catalog.needed || catalog.updates.is_some() {
                " · Loading…"
            } else {
                ""
            };
            let server = catalog.server.label();
            panel.title(format!(
                " Projects{status} · {} ",
                safe_text(server.as_bytes())
            ))
        } else {
            panel.title(" Projects ")
        };
        let mut inner = panel.inner(right);
        frame.render_widget(panel, right);
        if let Some(catalog) = &self.catalog {
            let loading = catalog.needed || catalog.updates.is_some();
            let empty = catalog.repositories.is_empty();
            if let Some(error) = &catalog.error {
                let note = format!("R Retry · {error}");
                if empty {
                    frame.render_widget(
                        Paragraph::new(safe_text(note.as_bytes()))
                            .style(warning)
                            .wrap(Wrap { trim: false }),
                        inner,
                    );
                } else {
                    bottom_note(frame, &mut inner, &note, warning);
                }
            } else if empty {
                let text = if loading {
                    "Loading repositories…"
                } else {
                    "No repositories available on this account."
                };
                frame.render_widget(
                    Paragraph::new(text).style(muted).wrap(Wrap { trim: false }),
                    inner,
                );
            }
            let tree = &mut self.tree;
            let range = visible_rows(inner, &mut tree.top, tree.cursor, tree.rows.len());
            for index in range {
                let style = if index == tree.cursor {
                    if servers_focused { accent } else { selected }
                } else {
                    base
                };
                let row = tree.rows[index];
                let (marker, name) = match row.entry {
                    Entry::Group(group) => {
                        let group = &tree.groups[group];
                        (
                            if group.expanded { "▾ " } else { "▸ " },
                            group.name.as_ref(),
                        )
                    }
                    Entry::Project(index) => {
                        let path = catalog.repositories[index].path.as_str();
                        ("  ", path.rsplit('/').next().unwrap_or(path))
                    }
                };
                const INDENT: &str = "                                ";
                let indent = (row.depth * 2)
                    .min(INDENT.len())
                    .min(usize::from(inner.width.saturating_sub(8)));
                let line = Line::from(vec![
                    Span::raw(&INDENT[..indent]),
                    Span::raw(marker),
                    Span::raw(name),
                ]);
                frame.render_widget(
                    Paragraph::new(line).style(style),
                    Rect::new(inner.x, inner.y + (index - tree.top) as u16, inner.width, 1),
                );
            }
        } else {
            frame.render_widget(
                Paragraph::new(
                    "Open a server to browse its repositories.\n\n\
                     For custom hosts, add omagit/review-servers.toml to your config directory.",
                )
                .style(muted)
                .wrap(Wrap { trim: false }),
                inner,
            );
        }
        if let Some(editor) = &self.editor {
            editor.draw(frame, base, accent, warning, muted, palette);
        }
    }
}

impl CloneEditor {
    fn draw(
        &self,
        frame: &mut Frame<'_>,
        base: Style,
        accent: Style,
        warning: Style,
        muted: Style,
        palette: Palette,
    ) {
        let full = frame.area();
        let width = full.width.saturating_sub(2).min(80);
        let height = full.height.saturating_sub(2).min(7);
        if width < 4 || height < 3 {
            return;
        }
        let area = Rect::new(
            full.x + (full.width - width) / 2,
            full.y + (full.height - height) / 2,
            width,
            height,
        );
        let panel = palette
            .block(Borders::ALL)
            .style(base)
            .border_style(accent)
            .title(" Clone destination ");
        let inner = panel.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(panel, area);
        let (text, style) = if self.input.is_empty() {
            (
                "▏ Enter a new directory (absolute, relative, or ~/ path)".into(),
                muted,
            )
        } else {
            (format!("{}▏", safe_text(self.input.as_bytes())), base)
        };
        let scroll = text.width().saturating_sub(usize::from(inner.width));
        frame.render_widget(
            Paragraph::new(text)
                .style(style)
                .scroll((0, u16::try_from(scroll).unwrap_or(u16::MAX))),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        if inner.height > 1 {
            let line = if let Some(error) = self.error {
                Line::styled(error, warning)
            } else {
                Line::styled(self.project.identity(), muted)
            };
            frame.render_widget(
                Paragraph::new(line).wrap(Wrap { trim: false }),
                Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1),
            );
        }
    }
}

fn resolve_clone_path(input: &str, directory: &Path) -> Result<PathBuf, &'static str> {
    if input.chars().any(char::is_control) {
        return Err("Enter a single path without control characters.");
    }
    if input.trim().is_empty() {
        return Err("Enter a destination path.");
    }
    let path = Path::new(input);
    if let Ok(relative) = path.strip_prefix("~") {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("HOME is not an absolute path. Enter the full destination instead.")?;
        return Ok(home.join(relative));
    }
    Ok(directory.join(path))
}

fn visible_rows(area: Rect, top: &mut usize, cursor: usize, len: usize) -> Range<usize> {
    if area.is_empty() {
        return 0..0;
    }
    let height = usize::from(area.height);
    *top = (*top)
        .clamp(cursor.saturating_add(1).saturating_sub(height), cursor)
        .min(len.saturating_sub(height));
    *top..(*top + height).min(len)
}

fn render_row(
    frame: &mut Frame<'_>,
    area: Rect,
    row: usize,
    marker: &str,
    label: &str,
    style: Style,
) {
    let line = Line::from(vec![
        Span::raw(marker),
        Span::raw(safe_text(label.as_bytes())),
    ]);
    frame.render_widget(
        Paragraph::new(line).style(style),
        Rect::new(area.x, area.y + row as u16, area.width, 1),
    );
}

fn bottom_note(frame: &mut Frame<'_>, area: &mut Rect, text: &str, style: Style) {
    if text.is_empty() || area.width == 0 || area.height < 2 {
        return;
    }
    let note = Paragraph::new(safe_text(text.as_bytes()))
        .style(style)
        .wrap(Wrap { trim: false });
    let height = note
        .line_count(area.width)
        .min(usize::from((area.height - 1).min(3))) as u16;
    area.height -= height;
    frame.render_widget(note, Rect::new(area.x, area.bottom(), area.width, height));
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::{desktop::Theme, review::CatalogUpdate};

    #[test]
    fn nested_groups_keep_the_selected_project_when_a_page_inserts_earlier_groups() {
        let (send, receive) = channel();
        let project = Project::fixture("team/app");
        let mut catalog = Catalog::new((*project).clone());
        catalog.updates = Some(receive);
        let mut projects = Projects {
            catalog: Some(catalog),
            focus: Pane::Projects,
            ..Projects::default()
        };
        let page = |paths: &[&str]| {
            send.send(CatalogUpdate::Page(
                paths
                    .iter()
                    .map(|path| Repository {
                        path: (*path).into(),
                        count: None,
                    })
                    .collect(),
            ))
            .unwrap();
        };
        let key = |projects: &mut Projects, code| {
            projects.key(
                KeyEvent::new(code, KeyModifiers::NONE),
                Path::new("/launch"),
                false,
            )
        };
        let screen = |projects: &mut Projects| {
            let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
            terminal
                .draw(|frame| {
                    projects.draw(
                        frame,
                        Rect::new(0, 0, 24, 18),
                        Rect::new(24, 0, 56, 18),
                        Settings::default(),
                        Theme::new().palette,
                        "No project selected",
                        None,
                    );
                })
                .unwrap();
            terminal.backend().to_string()
        };

        page(&["team/platform/widget", "team/api"]);
        projects.tick(false);
        let collapsed = screen(&mut projects);
        assert!(collapsed.contains("▸ team") && !collapsed.contains("platform"));
        key(&mut projects, KeyCode::Char('c'));
        assert!(!screen(&mut projects).contains("Clone destination"));
        assert!(key(&mut projects, KeyCode::Enter).is_none());
        let opened = screen(&mut projects);
        assert!(opened.contains("▾ team") && opened.contains("▸ platform"));
        assert!(!opened.contains("widget"));
        let mut matches = PanelMatches::new("pltfrm");
        projects.panel_matches(&mut matches, false);
        let platform = matches.target(0).unwrap();
        projects.jump_to_match(platform);
        assert!(screen(&mut projects).contains("▸ platform"));
        key(&mut projects, KeyCode::Right); // Open platform.
        key(&mut projects, KeyCode::Down); // widget.

        page(&["another/widget"]);
        projects.tick(false);
        let Some(Choice::Remote(project)) = key(&mut projects, KeyCode::Enter) else {
            panic!("a later page moved the highlight off the original project");
        };
        assert_eq!(project.identity(), "github.example/team/platform/widget");

        key(&mut projects, KeyCode::Char('c'));
        assert!(screen(&mut projects).contains("github.example/team/platform/widget"));
        key(&mut projects, KeyCode::Esc);
        key(&mut projects, KeyCode::Left); // Parent group.
        key(&mut projects, KeyCode::Left); // Collapse.
        let collapsed = screen(&mut projects);
        assert!(collapsed.contains("▸ platform") && !collapsed.contains("widget"));
    }

    #[test]
    fn clone_destination_rejects_blank_and_multiline_paste() {
        for input in ["", " \u{2003}", "repo\nother", "repo\0path"] {
            assert!(resolve_clone_path(input, Path::new("/launch")).is_err());
        }
    }

    #[test]
    fn clone_destination_preserves_spaces_and_does_not_append_the_project_name() {
        let directory = Path::new("/launch");
        assert_eq!(
            resolve_clone_path("team files/new checkout ", directory).unwrap(),
            Path::new("/launch/team files/new checkout ")
        );
        assert_eq!(
            resolve_clone_path("/tmp/new checkout", directory).unwrap(),
            Path::new("/tmp/new checkout")
        );
    }
}
