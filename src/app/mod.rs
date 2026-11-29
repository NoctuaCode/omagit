mod bindings;
mod browse;
mod command;
mod history_actions;
mod hosted;
mod repo_actions;
mod status_actions;
mod theme;

use browse::{Browse, Tab};

use std::{
    collections::HashMap,
    io,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::mpsc::{Receiver, TryRecvError},
    thread,
    time::Duration,
};

use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, List, ListState, Paragraph, Wrap},
};

use crate::{
    config::{Config, DiffLayout},
    diff::{self, Layer, Patch, Target},
    operation::{Action as Recovery, Operation},
    status::{self, Status},
};

fn header_tab(label: &str, active: bool) -> [Span<'static>; 2] {
    let tab = if active {
        Span::styled(
            format!(" [{label}] "),
            Style::new().add_modifier(Modifier::REVERSED),
        )
    } else {
        Span::styled(
            format!(" {label} "),
            Style::new().fg(Color::White).bg(Color::Rgb(58, 58, 58)),
        )
    };
    [Span::raw(" "), tab]
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Status,
    Search,
    Picker,
    Help,
    Preview,
    Prompt,
}

enum Prompt {
    Input {
        label: &'static str,
        action: fn(String) -> crate::worktree::Change,
    },
    Discard {
        path: PathBuf,
        label: String,
        untracked: bool,
    },
    Browse(browse::Action),
    FinishEdit,
}

enum Editor {
    File(PathBuf, PathBuf),
    Settings,
}

struct EditSession {
    root: PathBuf,
    branch: String,
    commit: String,
    tip: String,
}

struct App {
    tab: Tab,
    browse: Browse,
    menu: bindings::Menu,
    status_marks: Vec<PathBuf>,
    hosted: Option<hosted::Hosted>,
    retained_hosted: Option<hosted::Hosted>,
    reviews: Option<hosted::Hosted>,
    filters: HashMap<(PathBuf, Tab), String>,
    mutation: Option<(PathBuf, Receiver<io::Result<()>>)>,
    project_open: bool,
    prompt: Option<Prompt>,
    prompt_return: Mode,
    confirmation: Confirmation,
    command: Option<command::CommandPopup>,
    command_completion: Option<&'static str>,
    edit: Option<EditSession>,
    finishing_edit: bool,
    input: String,
    editor: Option<Editor>,
    status: Option<Status>,
    upstream: Option<status::Upstream>,
    pending: Option<Receiver<io::Result<(Option<Status>, Option<status::Upstream>)>>>,
    operation: Option<Operation>,
    pending_operation: Option<Receiver<io::Result<Option<Operation>>>>,
    mode: Mode,
    problem: String,
    path: String,
    filter: String,
    previous_filter: String,
    matches: Vec<usize>,
    list: ListState,
    launch: PathBuf,
    layout: DiffLayout,
    scan: Option<Receiver<Vec<PathBuf>>>,
    picker_return: Mode,
    projects: Vec<(Option<PathBuf>, String)>,
    project_list: ListState,
    manual: bool,
    generation: u64,
    layer: Layer,
    wanted: Option<Target>,
    loading: Option<(Target, Receiver<io::Result<Patch>>)>,
    patch: Option<io::Result<Patch>>,
    scroll: (u16, u16),
}

pub(crate) fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let launch = std::env::current_dir()?;
    let config = Config::load();
    let (layout, warning) = match config {
        Ok(config) => {
            status::register_provider_env(&config);
            (config.diff.layout, String::new())
        }
        Err(error) => (DiffLayout::default(), format!("Config error: {error}")),
    };
    let mut app = App::new(launch.clone(), layout);
    app.open(launch);
    app.problem = status::display(warning.as_bytes());
    let mut appearance = theme::Settings::load(crate::config::directory());
    let mut redraw = true;
    loop {
        if let Some(editor) = app.editor.take() {
            use ratatui::crossterm::{
                execute,
                terminal::{EnterAlternateScreen, enable_raw_mode},
            };
            ratatui::try_restore()?;
            let result = match editor {
                Editor::File(root, path) => {
                    let result = crate::worktree::editor(&root, &path);
                    app.open(root);
                    result
                }
                Editor::Settings => crate::worktree::settings_editor(&app.launch),
            };
            enable_raw_mode()?;
            execute!(io::stdout(), EnterAlternateScreen)?;
            terminal.clear()?;
            if let Err(error) = result {
                app.command = Some(command::CommandPopup::notice(status::display(
                    error.to_string().as_bytes(),
                )));
            }
            redraw = true;
        }
        let changed = app.receive_mutation()
            | app.receive()
            | app.receive_scan()
            | app.update_command()
            | app.update_diff()
            | (!matches!(app.tab, Tab::Status | Tab::Reviews)
                && app
                    .status
                    .as_ref()
                    .is_some_and(|status| app.browse.update(&status.root)));
        let (hosted_changed, exit) = app
            .hosted
            .as_mut()
            .map_or((false, hosted::Exit::Stay), hosted::Hosted::update);
        if app.hosted_exit(exit) {
            return Ok(());
        }
        let (reviews_changed, exit) = app
            .reviews
            .as_mut()
            .map_or((false, hosted::Exit::Stay), hosted::Hosted::update);
        if app.hosted_exit(exit) {
            return Ok(());
        }
        if app
            .hosted
            .as_ref()
            .is_some_and(|hosted| hosted.project_label().is_some())
        {
            app.retained_hosted = None;
            if app.mode == Mode::Picker {
                app.mode = app.picker_return;
                app.scan = None;
            }
        }
        redraw |= appearance.update();
        if changed || hosted_changed || reviews_changed || redraw {
            terminal.draw(|frame| {
                app.draw(frame);
                appearance.draw(frame);
            })?;
            redraw = false;
        }
        if !event::poll(Duration::from_millis(60))? {
            continue;
        }
        if let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
            && !(key.kind == KeyEventKind::Repeat && key.code == KeyCode::Enter)
        {
            let interrupt =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            if if interrupt {
                app.mutation.is_none()
                    && app.hosted.as_ref().is_none_or(|hosted| !hosted.writing())
                    && app
                        .reviews
                        .as_ref()
                        .is_none_or(|reviews| !reviews.writing())
            } else if app.can_insert_prompt_line()
                && ((key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL)
                    || (key.code == KeyCode::Enter && key.modifiers == KeyModifiers::SHIFT))
            {
                app.input.push('\n');
                false
            } else {
                let view = app.hosted.as_ref().or_else(|| {
                    (app.tab == Tab::Reviews)
                        .then_some(app.reviews.as_ref())
                        .flatten()
                });
                let text_list = app.command.is_some()
                    || view.is_some_and(|view| view.picking() || view.filtering())
                    || (app.hosted.is_none() && matches!(app.mode, Mode::Picker | Mode::Search));
                let code = if key.modifiers.intersects(
                    KeyModifiers::CONTROL
                        | KeyModifiers::ALT
                        | KeyModifiers::SUPER
                        | KeyModifiers::HYPER
                        | KeyModifiers::META,
                ) {
                    match key.code {
                        KeyCode::Char('n')
                            if text_list && key.modifiers == KeyModifiers::CONTROL =>
                        {
                            KeyCode::Down
                        }
                        KeyCode::Char('p')
                            if text_list && key.modifiers == KeyModifiers::CONTROL =>
                        {
                            KeyCode::Up
                        }
                        _ => continue,
                    }
                } else {
                    key.code
                };
                if !app.menu.is_open() && appearance.key(code) {
                    false
                } else {
                    app.key(code)
                }
            } {
                return Ok(());
            }
        }
        redraw = true;
    }
}

impl App {
    fn new(launch: PathBuf, layout: DiffLayout) -> Self {
        Self {
            status: None,
            upstream: None,
            pending: None,
            operation: None,
            pending_operation: None,
            mode: Mode::Status,
            problem: String::new(),
            path: String::new(),
            filter: String::new(),
            previous_filter: String::new(),
            matches: Vec::new(),
            list: ListState::default(),
            mutation: None,
            project_open: false,
            tab: Tab::Status,
            browse: Browse::default(),
            menu: bindings::Menu::default(),
            status_marks: Vec::new(),
            hosted: None,
            retained_hosted: None,
            reviews: None,
            filters: HashMap::new(),
            prompt: None,
            prompt_return: Mode::Status,
            confirmation: Confirmation::default(),
            command: None,
            command_completion: None,
            edit: None,
            finishing_edit: false,
            input: String::new(),
            editor: None,
            launch,
            layout,
            scan: None,
            picker_return: Mode::Status,
            projects: Vec::new(),
            project_list: ListState::default(),
            manual: false,
            generation: 0,
            layer: Layer::Unstaged,
            wanted: None,
            loading: None,
            patch: None,
            scroll: (0, 0),
        }
    }

    fn picker(&mut self) {
        if self.mode != Mode::Picker {
            self.picker_return = self.mode;
        }
        self.mode = Mode::Picker;
        self.path.clear();
        self.manual = false;
        self.project_list = ListState::default();
        self.projects.clear();
        if let Some(label) = self
            .retained_hosted
            .as_ref()
            .and_then(hosted::Hosted::project_label)
        {
            self.projects.push((
                None,
                format!("{}  · current", status::display(label.as_bytes())),
            ));
        }
        let current = self.status.as_ref().map(|status| status.root.clone());
        if let Some(root) = &current {
            self.projects
                .push(local_project(root.clone(), self.retained_hosted.is_none()));
        }
        self.project_list
            .select((!self.projects.is_empty()).then_some(0));
        let launch = self.launch.clone();
        let (send, receive) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let projects = Config::load().unwrap_or_default().projects;
            let paths = match current.as_deref() {
                Some(root) => projects.discover_with_current(&launch, Some(root)),
                None => projects.discover(&launch),
            };
            let _ = send.send(paths);
        });
        self.scan = Some(receive);
    }

    fn receive_scan(&mut self) -> bool {
        let Some(scan) = &self.scan else { return false };
        let projects = match scan.try_recv() {
            Ok(projects) => projects,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                self.scan = None;
                self.problem = "Discovery worker stopped".into();
                return true;
            }
        };
        self.scan = None;
        let current = self.status.as_ref().map(|status| &status.root);
        let (children, other): (Vec<_>, Vec<_>) = projects
            .into_iter()
            .filter(|path| Some(path) != current)
            .partition(|path| current.is_some_and(|root| path.starts_with(root)));
        self.projects.extend(
            children
                .into_iter()
                .chain(other)
                .map(|path| local_project(path, false)),
        );
        if self.project_list.selected().is_none() {
            self.project_list
                .select((self.project_count() != 0).then_some(0));
        }
        true
    }

    fn filtered_projects(&self) -> impl Iterator<Item = &(Option<PathBuf>, String)> {
        let query = self.path.to_lowercase();
        self.projects
            .iter()
            .filter(move |(_, label)| fuzzy_match(label, &query))
    }

    fn project_count(&self) -> usize {
        self.filtered_projects().count()
    }

    fn entry(&self) -> Option<(&Status, &status::Entry)> {
        let status = self.status.as_ref()?;
        let index = *self.matches.get(self.list.selected()?)?;
        Some((status, &status.entries[index]))
    }

    fn update_diff(&mut self) -> bool {
        let mut changed = false;
        let selection = self
            .entry()
            .filter(|_| self.pending.is_none() && self.tab == Tab::Status);
        let target_changed = match (selection, &self.wanted) {
            (None, None) => false,
            (Some((status, entry)), Some(wanted)) => {
                wanted.root != status.root
                    || wanted.path != entry.path
                    || wanted.layer != self.layer
                    || wanted.generation != self.generation
            }
            _ => true,
        };
        if target_changed {
            self.wanted = selection.map(|(status, entry)| Target {
                root: status.root.clone(),
                path: entry.path.clone(),
                original: entry.original.clone(),
                untracked: entry.worktree == '?',
                layer: self.layer,
                generation: self.generation,
            });
            self.patch = None;
            self.scroll = (0, 0);
            changed = true;
        }
        if let Some((target, receiver)) = &self.loading {
            let result = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(io::Error::other("Diff worker stopped")))
                }
            };
            if let Some(result) = result {
                if self.wanted.as_ref() == Some(target) {
                    self.patch = Some(result);
                    changed = true;
                }
                self.loading = None;
            }
        }
        if self.patch.is_none()
            && self.loading.is_none()
            && let Some(target) = &self.wanted
        {
            let (send, receive) = std::sync::mpsc::channel();
            let job = target.clone();
            thread::spawn(move || {
                let _ = send.send(diff::read(&job));
            });
            self.loading = Some((target.clone(), receive));
        }
        changed
    }

    fn mutate(
        &mut self,
        root: PathBuf,
        action: impl FnOnce(&std::path::Path) -> io::Result<()> + Send + 'static,
    ) {
        if self.pending.is_some() || self.mutation.is_some() {
            return;
        }
        self.problem.clear();
        let (send, receive) = std::sync::mpsc::channel();
        let path = root.clone();
        thread::spawn(move || {
            let _ = send.send(action(&path));
        });
        self.mutation = Some((root, receive));
    }

    fn receive_mutation(&mut self) -> bool {
        let Some((_, running)) = &self.mutation else {
            return false;
        };
        let result = match running.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(io::Error::other(
                "Git operation stopped; check repository state",
            )),
        };
        if std::mem::take(&mut self.finishing_edit) && result.is_ok() {
            self.edit = None;
        }
        let (path, _) = self.mutation.take().unwrap();
        if std::mem::take(&mut self.project_open) {
            if let Err(error) = result {
                self.command = Some(command::CommandPopup::notice(status::display(
                    error.to_string().as_bytes(),
                )));
            } else {
                self.hosted = None;
                self.retained_hosted = None;
                self.mode = Mode::Status;
                self.scan = None;
                self.open(path);
            }
            return true;
        }
        self.mode = Mode::Status;
        self.open(path);
        if let Some(done) = self.command_completion.take() {
            let message = match result {
                Ok(()) => done.into(),
                Err(error) => status::display(error.to_string().as_bytes()),
            };
            self.command = Some(command::CommandPopup::notice(message));
        } else if let Err(error) = result {
            self.problem = status::display(error.to_string().as_bytes());
        }
        true
    }

    fn stage_file(&mut self, stage: bool) {
        let Some((status, entry)) = self.entry() else {
            return;
        };
        if entry.conflicted() {
            if !stage {
                self.problem = "Unmerged path: edit, then use s to mark it resolved".into();
                return;
            }
            let path = entry.path.clone();
            let label = entry.label.clone();
            self.prompt(Prompt::Browse(browse::Action {
                title: format!(
                    "Mark resolved and stage the current contents or deletion:\n{label}"
                ),
                input: false,
                run: Box::new(move |root, _| {
                    if !status::read(root)?.is_some_and(|status| {
                        status.root == root
                            && status
                                .entries
                                .iter()
                                .any(|entry| entry.path == path && entry.conflicted())
                    }) {
                        return Err(io::Error::other("Conflict changed; refresh Status"));
                    }
                    crate::index::file(root, &path, None, true)
                }),
            }));
            return;
        }
        if !stage && entry.index == '.' {
            return;
        }
        let path = entry.path.clone();
        let renamed = if stage {
            entry.worktree == 'R'
        } else {
            entry.index == 'R'
        };
        let original = if renamed {
            entry.original.clone()
        } else {
            None
        };
        self.mutate(status.root.clone(), move |root| {
            crate::index::file(root, &path, original.as_deref(), stage)
        });
    }

    fn jump_hunk(&mut self, forward: bool) {
        if let Some(Ok(patch)) = &self.patch {
            browse::jump_hunk(patch, self.layout, &mut self.scroll.0, forward);
        }
    }

    fn apply_hunk(&mut self) {
        if self.entry().is_some_and(|(_, entry)| entry.conflicted()) {
            self.problem = "Edit the conflicted file and use s to mark it resolved".into();
            return;
        }
        if let (Some(target), Some(Ok(patch))) = (&self.wanted, &self.patch)
            && let Some((selected, _)) = browse::selected_hunk(patch, self.layout, self.scroll.0)
        {
            let target = target.clone();
            let shown = patch.raw.clone();
            self.mutate(target.root.clone(), move |_| {
                crate::index::hunk(&target, &shown, selected)
            });
        }
    }

    fn switch_layer(&mut self) {
        if self.entry().is_some_and(|(_, entry)| entry.conflicted()) {
            return;
        }
        self.layer = match self.layer {
            Layer::Staged => Layer::Unstaged,
            Layer::Unstaged => Layer::Staged,
        };
    }

    fn prefer_changed_layer(&mut self) {
        if let Some((_, entry)) = self.entry() {
            self.layer = if entry.worktree == '.' && entry.index != '.' {
                Layer::Staged
            } else {
                Layer::Unstaged
            };
        }
    }

    fn open(&mut self, path: PathBuf) {
        self.problem.clear();
        let (send, receive) = std::sync::mpsc::channel();
        let (send_operation, receive_operation) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let status = status::read_with_upstream(&path);
            if let Ok((Some(status), _)) = &status {
                let _ = send_operation.send(Operation::read(&status.root));
            }
            let _ = send.send(status);
        });
        self.pending = Some(receive);
        self.operation = None;
        self.pending_operation = Some(receive_operation);
    }

    fn receive(&mut self) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(io::Error::other("Git status worker stopped")),
        };
        self.pending = None;
        if let Some(pending) = self.pending_operation.take() {
            match pending.try_recv() {
                Ok(Ok(operation)) => self.operation = operation,
                Ok(Err(error)) => {
                    self.problem = format!(
                        "Cannot read Git operation: {}",
                        status::display(error.to_string().as_bytes())
                    );
                }
                Err(_) => {}
            }
        }
        match result {
            Ok((Some(status), upstream)) => {
                self.upstream = upstream;
                self.generation += 1;
                let same_root = self
                    .status
                    .as_ref()
                    .is_some_and(|old| old.root == status.root);
                if !same_root {
                    if let Some(old) = &self.status {
                        let filter: &str = match self.tab {
                            Tab::Status => &self.filter,
                            Tab::Reviews => {
                                self.reviews.as_ref().map_or("", hosted::Hosted::filter)
                            }
                            _ => &self.browse.filter,
                        };
                        self.filters
                            .insert((old.root.clone(), self.tab), filter.to_owned());
                    }
                    self.status_marks.clear();
                    self.reviews = None;
                    self.tab = Tab::Status;
                    self.filter = self
                        .filters
                        .get(&(status.root.clone(), self.tab))
                        .cloned()
                        .unwrap_or_default();
                }
                let previous = self.status.replace(status);
                let selected_path = previous.as_ref().filter(|_| same_root).and_then(|old| {
                    let index = *self.matches.get(self.list.selected()?)?;
                    Some(old.entries[index].path.as_path())
                });
                if self.mode == Mode::Picker {
                    self.mode = Mode::Status;
                    self.retained_hosted = None;
                    self.scan = None;
                }
                self.refilter(selected_path);
                if !matches!(self.tab, Tab::Status | Tab::Reviews) {
                    let root = &self.status.as_ref().unwrap().root;
                    self.browse.reload(root, self.tab);
                }
            }
            Ok((None, _)) => {
                self.problem = "Not inside a Git worktree. Enter a repository directory.".into()
            }
            Err(error) => self.problem = status::display(error.to_string().as_bytes()),
        }
        if !self.problem.is_empty() && self.status.is_none() && self.mode != Mode::Help {
            self.picker();
        }
        true
    }

    fn refilter(&mut self, selected_path: Option<&std::path::Path>) {
        self.matches.clear();
        if let Some(status) = &self.status {
            let needle = self.filter.to_lowercase();
            self.matches
                .extend(status.entries.iter().enumerate().filter_map(|(i, entry)| {
                    (needle.is_empty() || entry.label.to_lowercase().contains(&needle)).then_some(i)
                }));
        }
        let selected = if let Some((path, status)) = selected_path.zip(self.status.as_ref()) {
            self.matches
                .iter()
                .position(|&index| status.entries[index].path == path)
                .unwrap_or_else(|| {
                    self.list
                        .selected()
                        .unwrap_or(0)
                        .min(self.matches.len().saturating_sub(1))
                })
        } else {
            *self.list.offset_mut() = 0;
            0
        };
        self.list
            .select((!self.matches.is_empty()).then_some(selected));
        self.prefer_changed_layer();
    }

    fn sync_hint(&self) -> String {
        let Some(status) = &self.status else {
            return String::new();
        };
        self.upstream.as_ref().map_or_else(
            || format!("{} · No upstream", status.branch),
            |upstream| match upstream.counts {
                Some((ahead, behind)) => format!(
                    "{} → {} · {ahead} ahead, {behind} behind",
                    status.branch, upstream.name
                ),
                None => format!(
                    "{} → {} · Upstream counts unavailable",
                    status.branch, upstream.name
                ),
            },
        )
    }

    fn can_insert_prompt_line(&self) -> bool {
        self.mode == Mode::Prompt
            && self.command.is_none()
            && self.hosted.is_none()
            && matches!(
                self.prompt,
                Some(Prompt::Input { .. } | Prompt::Browse(browse::Action { input: true, .. }))
            )
    }

    fn confirm_binding(&mut self, title: String, input: bool, run: browse::Run) {
        self.prompt(Prompt::Browse(browse::Action { title, input, run }));
    }

    fn commit_staged(&mut self) {
        if let Some(operation) = &self.operation {
            self.problem = if operation.allows(Recovery::Continue) {
                "Use F5 or , x c to finish the active Git operation"
            } else {
                "Finish the active operation in Git before committing here"
            }
            .into();
            return;
        }
        self.prompt(Prompt::Input {
            label: "Commit staged changes · message",
            action: crate::worktree::Change::Commit,
        });
    }

    fn prompt(&mut self, prompt: Prompt) {
        if self.pending.is_none() && self.status.is_some() {
            self.input.clear();
            self.prompt_return = self.mode;
            self.confirmation = Confirmation::default();
            self.prompt = Some(prompt);
            self.mode = Mode::Prompt;
        }
    }

    fn selected_action(&mut self, key: char) {
        if self.pending.is_some() {
            return;
        }
        let Some((status, entry)) = self.entry() else {
            return;
        };
        let root = status.root.clone();
        let path = entry.path.clone();
        match key {
            'e' => self.editor = Some(Editor::File(root, path)),
            'd' if entry.conflicted() => {
                self.problem = "Unmerged path: edit it and use s to mark it resolved".into();
            }
            'd' if entry.worktree != '.' => self.prompt(Prompt::Discard {
                path,
                label: entry.label.clone(),
                untracked: entry.worktree == '?',
            }),
            'i' if entry.worktree == '?' => {
                self.mutate(root, move |root| crate::worktree::ignore(root, &path))
            }
            _ => {}
        }
    }

    fn recover(&mut self, action: Recovery) {
        let Some(operation) = self.operation.clone() else {
            self.problem = "No resumable Git operation in this worktree".into();
            return;
        };
        if !operation.allows(action) {
            self.problem = format!(
                "{} does not support this recovery action",
                operation.label()
            );
            return;
        }
        let detail = match action {
            Recovery::Continue => "Continue with the staged resolution and Git's prepared message.",
            Recovery::Abort => {
                "Abort and let Git restore the pre-operation state.\nThis can discard conflict resolutions and other tracked edits."
            }
            Recovery::Skip => {
                "Skip the current commit and continue.\nThis discards its changes and any current conflict resolution."
            }
        };
        let status = self.status.as_ref().unwrap();
        self.prompt(Prompt::Browse(browse::Action {
            title: format!(
                "{} at {} · {}\n{}\n\n{detail}",
                operation.label(),
                operation.at(),
                status.branch,
                status::display(status.root.as_os_str().as_bytes())
            ),
            input: false,
            run: Box::new(move |root, _| operation.run(root, action)),
        }));
    }

    fn accept_prompt(&mut self) {
        let Some(root) = self.status.as_ref().map(|status| status.root.clone()) else {
            return;
        };
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        self.mode = Mode::Status;
        match prompt {
            Prompt::Input { action, .. } => {
                let input = std::mem::take(&mut self.input);
                if !input.trim().is_empty() {
                    self.mutate(root, move |root| action(input).run(root));
                }
            }
            Prompt::Discard {
                path, untracked, ..
            } => {
                self.mutate(root, move |root| {
                    crate::worktree::discard(root, &path, untracked)
                });
            }
            Prompt::Browse(action) => {
                let input = std::mem::take(&mut self.input);
                if !action.input || !input.trim().is_empty() {
                    self.mutate(root, move |root| (action.run)(root, input));
                }
            }
            Prompt::FinishEdit => {
                let Some(edit) = &self.edit else { return };
                if edit.root != root || self.pending.is_some() {
                    return;
                }
                let (commit, branch, tip) =
                    (edit.commit.clone(), edit.branch.clone(), edit.tip.clone());
                self.finishing_edit = true;
                self.mutate(root, move |root| {
                    crate::rewrite::Operation::Edit { commit }.run(root, &branch, &tip)
                });
            }
        }
    }

    fn switch_tab(&mut self, forward: bool) {
        self.select_tab(self.tab.next(forward));
    }

    fn select_tab(&mut self, tab: Tab) {
        let Some(status) = &self.status else { return };
        let root = &status.root;
        let filter: &str = match self.tab {
            Tab::Status => &self.filter,
            Tab::Reviews => self.reviews.as_ref().map_or("", hosted::Hosted::filter),
            _ => &self.browse.filter,
        };
        self.filters
            .insert((root.clone(), self.tab), filter.to_owned());
        if tab != self.tab {
            match self.tab {
                Tab::Status => self.loading = None,
                Tab::Reviews => {
                    if self
                        .reviews
                        .as_mut()
                        .is_some_and(hosted::Hosted::abandon_pending_read)
                    {
                        self.reviews = None;
                    }
                }
                _ if matches!(tab, Tab::Status | Tab::Reviews) => self.browse = Browse::default(),
                _ => {}
            }
        }
        self.tab = tab;
        let filter = self
            .filters
            .get(&(root.clone(), self.tab))
            .cloned()
            .unwrap_or_default();
        match tab {
            Tab::Status => {
                self.filter = filter;
                self.refilter(None);
            }
            Tab::Reviews => {
                if self.reviews.is_none() {
                    self.reviews = Some(hosted::Hosted::local_reviews(
                        self.launch.clone(),
                        root.clone(),
                        self.layout,
                        filter,
                    ));
                }
            }
            _ => self.browse.reset(root, tab, filter),
        }
        self.problem.clear();
    }

    fn browse_key(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char('q') => return true,
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('/') => {
                self.previous_filter.clone_from(&self.browse.filter);
                self.mode = Mode::Search;
            }
            KeyCode::Enter => self.browse.focus = true,
            KeyCode::Esc => self.browse.focus = false,
            KeyCode::Right | KeyCode::Char('l') if !self.browse.focus => self.switch_tab(true),
            KeyCode::Left | KeyCode::Char('h') if !self.browse.focus => self.switch_tab(false),
            KeyCode::Right | KeyCode::Char('l') => self.browse.move_horizontal(true),
            KeyCode::Left | KeyCode::Char('h') => self.browse.move_horizontal(false),
            KeyCode::Down | KeyCode::Char('j') => self.browse.move_selection(true),
            KeyCode::Up | KeyCode::Char('k') => self.browse.move_selection(false),
            KeyCode::Char(key @ ('[' | ']')) if self.tab == Tab::Commits && self.browse.focus => {
                self.browse.jump_hunk(self.layout, key == ']');
            }
            KeyCode::Char(key @ ('{' | '}')) if self.tab == Tab::Commits => {
                self.browse.file(key == '}');
            }
            KeyCode::Char(']') => self.browse.file(true),
            KeyCode::Char('[') => self.browse.file(false),
            KeyCode::Char('m') => self.browse.cycle_parent(),
            KeyCode::Char('M') => self.browse.toggle_mark(),
            KeyCode::Char('E') if self.edit.is_none() && self.pending.is_none() => {
                if let Some(status) = &self.status
                    && let Some((commit, tip)) = self.browse.edit_target()
                {
                    self.edit = Some(EditSession {
                        root: status.root.clone(),
                        branch: status.branch.clone(),
                        commit,
                        tip,
                    });
                    self.select_tab(Tab::Status);
                }
            }
            KeyCode::Char('n') if self.tab == Tab::Branches && self.pending.is_none() => {
                if let Some(status) = &self.status
                    && let Some((branch, sha)) = self.browse.local_branch()
                {
                    let mut hosted = hosted::Hosted::new(
                        self.launch.clone(),
                        Some(status.root.clone()),
                        self.layout,
                    );
                    hosted.set_source(branch, sha);
                    self.hosted = Some(hosted);
                }
            }
            KeyCode::Char('r') if self.pending.is_none() => {
                if let Some(status) = &self.status {
                    self.open(status.root.clone());
                }
            }
            KeyCode::Char(c) => {
                if let Some(status) = &self.status
                    && let Some(action) = self.browse.action(c, self.layout, &status.branch)
                {
                    self.prompt(Prompt::Browse(action));
                }
            }
            _ => {}
        }
        false
    }

    fn hosted_exit(&mut self, exit: hosted::Exit) -> bool {
        match exit {
            hosted::Exit::Stay => {}
            hosted::Exit::Quit => return true,
            hosted::Exit::Command => self.open_command(),
            hosted::Exit::ProjectUnavailable(problem) => {
                self.hosted = None;
                self.problem = status::display(problem.as_bytes());
            }
            hosted::Exit::Picker => {
                if let Some(hosted) = self.hosted.take() {
                    if hosted.project_label().is_some() {
                        self.retained_hosted = Some(hosted);
                        self.picker();
                    } else if self.mode != Mode::Picker {
                        self.hosted = self.retained_hosted.take();
                    }
                } else {
                    self.picker();
                }
            }
            hosted::Exit::Local(path) => {
                self.hosted = None;
                self.retained_hosted = None;
                self.open(path);
                self.command = None;
            }
        }
        false
    }

    fn key(&mut self, key: KeyCode) -> bool {
        if self.mutation.is_some() {
            return false;
        }
        if self.command.is_some() {
            self.command_key(key);
            return false;
        }
        if self.binding_key(key) {
            return false;
        }
        if let Some(hosted) = &mut self.hosted {
            let exit = hosted.key(key);
            return self.hosted_exit(exit);
        }
        if key == KeyCode::Char(':')
            && self.pending.is_none()
            && (self.mode == Mode::Preview
                || self.mode == Mode::Status
                    && (self.tab != Tab::Reviews || self.reviews.is_none())
                || self.mode == Mode::Picker && !self.manual && self.path.is_empty())
        {
            self.open_command();
            return false;
        }
        if self.tab == Tab::Status
            && matches!(self.mode, Mode::Status | Mode::Preview)
            && (self.operation.is_some() || self.edit.is_none())
            && let KeyCode::F(key @ (5..=7)) = key
        {
            if self.pending.is_none() {
                self.recover(match key {
                    5 => Recovery::Continue,
                    6 => Recovery::Abort,
                    _ => Recovery::Skip,
                });
            }
            return false;
        }
        if matches!(self.mode, Mode::Status | Mode::Preview) && self.edit.is_some() {
            match key {
                KeyCode::F(5)
                    if self.edit.as_ref().is_some_and(|edit| {
                        self.status
                            .as_ref()
                            .is_some_and(|status| status.root == edit.root)
                    }) =>
                {
                    self.prompt(Prompt::FinishEdit);
                    return false;
                }
                KeyCode::F(6) => {
                    self.edit = None;
                    self.problem = "Amendment canceled; working files and index retained".into();
                    return false;
                }
                _ => {}
            }
        }
        if self.mode == Mode::Status
            && self.tab == Tab::Reviews
            && let Some(reviews) = &mut self.reviews
        {
            if let Some(forward) = reviews.tab_direction(key) {
                self.switch_tab(forward);
                return false;
            }
            let exit = reviews.key(key);
            return self.hosted_exit(exit);
        }
        if self.mode == Mode::Status && self.tab != Tab::Status {
            return self.browse_key(key);
        }
        match self.mode {
            Mode::Status => match key {
                KeyCode::Char('q') => return true,
                KeyCode::Char('?') => self.mode = Mode::Help,
                KeyCode::Char('/') => {
                    self.previous_filter.clone_from(&self.filter);
                    self.mode = Mode::Search;
                }
                KeyCode::Right | KeyCode::Char('l') => self.switch_tab(true),
                KeyCode::Left | KeyCode::Char('h') => self.switch_tab(false),
                KeyCode::Tab => self.switch_layer(),
                KeyCode::Char('s') => self.stage_file(true),
                KeyCode::Char('u') => self.stage_file(false),
                KeyCode::Char('M') => self.toggle_path_mark(),
                KeyCode::Char(key @ ('e' | 'd' | 'i')) => self.selected_action(key),
                KeyCode::Char('c') => self.commit_staged(),
                KeyCode::Char('b') => self.prompt(Prompt::Input {
                    label: "Create and switch to branch · name",
                    action: crate::worktree::Change::NewBranch,
                }),
                KeyCode::Char('B') => self.prompt(Prompt::Input {
                    label: "Switch to branch · name",
                    action: crate::worktree::Change::SwitchBranch,
                }),
                KeyCode::Char('z') => self.prompt(Prompt::Input {
                    label: "Stash tracked and untracked changes · message",
                    action: crate::worktree::Change::Stash,
                }),
                KeyCode::Char('Z') => self.select_tab(Tab::Stash),
                KeyCode::Char('f') => self.prompt(Prompt::Input {
                    label: "Fetch without merging · remote name",
                    action: crate::worktree::Change::Fetch,
                }),
                KeyCode::Enter if self.entry().is_some() => self.mode = Mode::Preview,
                KeyCode::Char('r') if self.pending.is_none() => {
                    if let Some(status) = &self.status {
                        self.open(status.root.clone());
                    }
                }
                KeyCode::Down | KeyCode::Char('j') if !self.matches.is_empty() => {
                    self.list.select(Some(
                        (self.list.selected().unwrap_or(0) + 1).min(self.matches.len() - 1),
                    ));
                    self.prefer_changed_layer();
                }
                KeyCode::Up | KeyCode::Char('k') if !self.matches.is_empty() => {
                    self.list.select_previous();
                    self.prefer_changed_layer();
                }
                _ => {}
            },
            Mode::Preview => match key {
                KeyCode::Esc => self.mode = Mode::Status,
                KeyCode::Tab => self.switch_layer(),
                KeyCode::Char('e' | 's')
                    if self.entry().is_some_and(|(_, entry)| entry.conflicted()) =>
                {
                    if key == KeyCode::Char('e') {
                        self.selected_action('e');
                    } else {
                        self.stage_file(true);
                    }
                }
                KeyCode::Char('s') if self.layer == Layer::Unstaged => self.apply_hunk(),
                KeyCode::Char('u') if self.layer == Layer::Staged => self.apply_hunk(),
                KeyCode::Char(']') => self.jump_hunk(true),
                KeyCode::Char('[') => self.jump_hunk(false),
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(Ok(patch)) = &self.patch {
                        let rows = if self.layout == DiffLayout::Unified {
                            patch.unified.len()
                        } else {
                            patch.split.len()
                        };
                        self.scroll.0 = self
                            .scroll
                            .0
                            .saturating_add(1)
                            .min(rows.saturating_sub(1).min(u16::MAX as usize) as u16);
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => self.scroll.0 = self.scroll.0.saturating_sub(1),
                KeyCode::Right | KeyCode::Char('l') => {
                    self.scroll.1 = self.scroll.1.saturating_add(1)
                }
                KeyCode::Left | KeyCode::Char('h') => {
                    self.scroll.1 = self.scroll.1.saturating_sub(1)
                }
                _ => {}
            },
            Mode::Help => {
                if matches!(key, KeyCode::Esc | KeyCode::Char('?')) {
                    if self.status.is_none() && self.pending.is_none() {
                        self.picker();
                    } else {
                        self.mode = Mode::Status;
                    }
                }
            }
            Mode::Search => match key {
                KeyCode::Esc => {
                    let filter = std::mem::take(&mut self.previous_filter);
                    if self.tab == Tab::Status {
                        self.filter = filter;
                        self.refilter(None);
                    } else {
                        self.browse.filter = filter;
                        self.browse.refilter();
                    }
                    self.mode = Mode::Status;
                }
                KeyCode::Enter => self.mode = Mode::Status,
                KeyCode::Up | KeyCode::Down if self.tab != Tab::Status => {
                    let focus = std::mem::take(&mut self.browse.focus);
                    self.browse.move_selection(key == KeyCode::Down);
                    self.browse.focus = focus;
                }
                KeyCode::Up if !self.matches.is_empty() => {
                    self.list.select_previous();
                    self.prefer_changed_layer();
                }
                KeyCode::Down if !self.matches.is_empty() => {
                    self.list.select(Some(
                        (self.list.selected().unwrap_or(0) + 1).min(self.matches.len() - 1),
                    ));
                    self.prefer_changed_layer();
                }
                KeyCode::Backspace => {
                    if self.tab == Tab::Status {
                        self.filter.pop();
                        self.refilter(None);
                    } else {
                        self.browse.filter.pop();
                        self.browse.refilter();
                    }
                }
                KeyCode::Char(c) if !c.is_control() => {
                    if self.tab == Tab::Status {
                        self.filter.push(c);
                        self.refilter(None);
                    } else {
                        self.browse.filter.push(c);
                        self.browse.refilter();
                    }
                }
                _ => {}
            },
            Mode::Picker => match key {
                KeyCode::F(2) if self.pending.is_none() => {
                    self.hosted = Some(hosted::Hosted::new(
                        self.launch.clone(),
                        self.status.as_ref().map(|status| status.root.clone()),
                        self.layout,
                    ));
                }
                KeyCode::Esc if self.pending.is_none() => {
                    if let Some(hosted) = self.retained_hosted.take() {
                        self.hosted = Some(hosted);
                    } else if self.status.is_none() {
                        return true;
                    }
                    self.scan = None;
                    self.mode = self.picker_return;
                    self.problem.clear();
                }
                KeyCode::Tab if self.pending.is_none() => {
                    self.manual = !self.manual;
                    self.path.clear();
                    self.project_list
                        .select((self.project_count() != 0).then_some(0));
                }
                KeyCode::Enter if self.pending.is_none() => {
                    if self.manual {
                        if !self.path.is_empty() {
                            self.open(self.launch.join(&self.path));
                        }
                    } else if let Some((path, _)) = self
                        .project_list
                        .selected()
                        .and_then(|i| self.filtered_projects().nth(i))
                    {
                        if let Some(path) = path {
                            if self.retained_hosted.is_none()
                                && self
                                    .status
                                    .as_ref()
                                    .is_some_and(|status| &status.root == path)
                            {
                                self.mode = self.picker_return;
                                self.scan = None;
                                self.problem.clear();
                            } else {
                                self.open(path.clone());
                            }
                        } else {
                            self.hosted = self.retained_hosted.take();
                            self.scan = None;
                            self.mode = Mode::Status;
                        }
                    }
                }
                KeyCode::Down if !self.manual && self.pending.is_none() => {
                    let count = self.project_count();
                    if count != 0 {
                        self.project_list.select(Some(
                            (self.project_list.selected().unwrap_or(0) + 1).min(count - 1),
                        ));
                    }
                }
                KeyCode::Up if !self.manual && self.pending.is_none() => {
                    self.project_list.select_previous()
                }
                KeyCode::Backspace if self.pending.is_none() => {
                    self.path.pop();
                    self.project_list
                        .select((self.project_count() != 0).then_some(0));
                }
                KeyCode::Char(c) if self.pending.is_none() && !c.is_control() => {
                    self.path.push(c);
                    self.project_list
                        .select((self.project_count() != 0).then_some(0));
                }
                _ => {}
            },
            Mode::Prompt => match key {
                KeyCode::Esc => {
                    self.prompt = None;
                    self.mode = self.prompt_return;
                }
                KeyCode::Enter if self.confirmation.ready() => self.accept_prompt(),
                KeyCode::Up | KeyCode::Down => self.confirmation.scroll(key),
                KeyCode::Backspace => {
                    self.input.pop();
                }
                KeyCode::Char(c) if !c.is_control() => self.input.push(c),
                _ => {}
            },
        }
        false
    }

    fn draw(&mut self, frame: &mut Frame) {
        if let Some(hosted) = self.hosted.as_mut().filter(|hosted| !hosted.picking()) {
            hosted.draw(frame, None);
        } else {
            if let Some(hosted) = &mut self.retained_hosted {
                hosted.draw(frame, None);
            } else {
                self.draw_local(frame);
            }
            if let Some(hosted) = &mut self.hosted {
                hosted.draw_picker(frame);
            } else if self.mode == Mode::Picker {
                self.draw_picker(frame);
            }
        }
        self.draw_confirmation(frame);
        self.draw_binding_menu(frame);
        let sync = if self.command.is_some() {
            self.sync_hint()
        } else {
            String::new()
        };
        if let Some(command) = &mut self.command {
            command.draw(
                frame,
                &self.launch,
                self.status.as_ref().map(|s| s.root.as_path()),
                &sync,
            );
        }
    }

    fn draw_local(&mut self, frame: &mut Frame) {
        let [header, body, footer, commands] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(if frame.area().width < 76 { 2 } else { 1 }),
        ])
        .areas(frame.area());
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
                .areas(body);
        let mut title = Line::from(
            Tab::ALL
                .into_iter()
                .flat_map(|tab| header_tab(tab.label(), tab == self.tab))
                .collect::<Vec<_>>(),
        );
        if let Some(status) = &self.status {
            title.push_span(format!(
                "  ·  {}{}  ·  {}",
                status.branch,
                self.operation
                    .as_ref()
                    .map_or_else(String::new, |operation| format!(
                        " · {} in progress",
                        operation.label()
                    )),
                status::display(status.root.as_os_str().as_bytes())
            ));
        }
        if self.tab == Tab::Reviews
            && let Some(reviews) = &mut self.reviews
        {
            reviews.draw(frame, Some(title));
            return;
        }
        frame.render_widget(
            Paragraph::new(title).style(Style::new().add_modifier(Modifier::BOLD)),
            header,
        );
        if self.tab == Tab::Status {
            let entries = self
                .status
                .as_ref()
                .map_or(&[][..], |status| &status.entries);
            let rows = self.matches.iter().map(|&i| {
                let entry = &entries[i];
                let mark = if self.status_marks.contains(&entry.path) {
                    "*"
                } else {
                    " "
                };
                if entry.conflicted() {
                    format!(
                        "{mark}{} {}  {} · unmerged",
                        entry.index, entry.worktree, entry.label
                    )
                } else {
                    format!("{mark}{} {}  {}", entry.index, entry.worktree, entry.label)
                }
            });
            frame.render_stateful_widget(
                List::new(rows)
                    .block(theme::bordered().title(" Index / worktree "))
                    .highlight_symbol("› ")
                    .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                left,
                &mut self.list,
            );
            let preview = theme::bordered().title(format!(
                " {} {} ",
                if self.mode == Mode::Preview {
                    "›"
                } else {
                    ""
                },
                if self.entry().is_some_and(|(_, entry)| entry.conflicted()) {
                    "Unmerged · worktree"
                } else {
                    self.layer.title()
                }
            ));
            if self.entry().is_none() {
                let details = if self.pending.is_some() {
                    "Reading Git status…"
                } else if self.status.is_none() {
                    "No local project selected"
                } else if entries.is_empty() {
                    "Working tree clean"
                } else {
                    "No matching paths"
                };
                frame.render_widget(
                    Paragraph::new(details)
                        .wrap(Wrap { trim: false })
                        .block(preview),
                    right,
                );
            } else {
                let inner = preview.inner(right);
                frame.render_widget(preview, right);
                let [info, code] =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
                let (_, entry) = self.entry().unwrap();
                let mut label = format!(
                    "{} · index {} · worktree {}",
                    entry.label,
                    change(entry.index),
                    change(entry.worktree)
                );
                if let Some(original) = &entry.original {
                    label.push_str(" · from ");
                    label.push_str(&status::display(original.as_os_str().as_bytes()));
                }
                frame.render_widget(Paragraph::new(label), info);
                self.draw_patch(frame, code);
            }
        } else {
            let layout = if self.tab == Tab::Stash {
                DiffLayout::SideBySide
            } else {
                self.layout
            };
            self.browse.draw(frame, left, right, layout, self.tab);
        }
        let hint = if self.mode == Mode::Search {
            format!(
                " /{}",
                if self.tab == Tab::Status {
                    &self.filter
                } else {
                    &self.browse.filter
                }
            )
        } else if !self.problem.is_empty() && self.mode != Mode::Picker {
            self.problem.clone()
        } else if self.mutation.is_some() {
            " Running Git operation…".into()
        } else if self.pending.is_some() {
            " Reading Git status…".into()
        } else if let Some(operation) = self.operation.as_ref().filter(|_| self.tab == Tab::Status)
        {
            if !operation.allows(Recovery::Continue) {
                " Unsupported Git operation · resolve files in Status; finish in Git".into()
            } else if operation.allows(Recovery::Skip) {
                " e Edit · s Mark resolved · F5 Continue · F6 Abort · F7 Skip".into()
            } else {
                " e Edit · s Mark resolved · F5 Continue · F6 Abort".into()
            }
        } else if self.tab == Tab::Status
            && self.entry().is_some_and(|(_, entry)| entry.conflicted())
        {
            " Unmerged path · e Edit · s Mark resolved · no operation to continue".into()
        } else if let Some(edit) = &self.edit {
            format!(
                " Editing {} · stage changes in Status · F5 Continue · F6 Abort",
                &edit.commit[..12]
            )
        } else if self.mode == Mode::Preview {
            let action = match self.layer {
                Layer::Unstaged => "s Stage hunk",
                Layer::Staged => "u Unstage hunk",
            };
            format!(" j/k Scroll   [/] Hunk   {action}   Tab Layer   Esc Files   : Commands")
        } else if self.tab == Tab::Commits && self.browse.focus {
            " j/k Scroll   [/] Hunk   {/} File   Esc Commits   : Commands".into()
        } else if self.tab == Tab::Branches && self.browse.focus {
            " j/k Select commit   h/l Pan   Esc Branches   : Commands".into()
        } else if self.tab != Tab::Status {
            " h/l Tabs   Enter Preview   / Filter   : Commands   ? Help".into()
        } else {
            self.sync_hint()
        };
        frame.render_widget(Paragraph::new(hint), footer);
        let main = match (self.tab, self.mode, self.browse.focus) {
            (Tab::Status, Mode::Preview, _) => {
                "Space Menus · s/u Stage/unstage hunk · Tab Layer · Esc Files"
            }
            (Tab::Status, _, _) => {
                "Space Menus · h/l Tabs · M Mark · s/u Stage/unstage · c Commit · ? Help"
            }
            (Tab::Commits, _, true) => {
                "Space Menus · a/A Apply file/hunk · p Cherry-pick · {/} Files"
            }
            (Tab::Commits, _, false) => "Space Menus · M Mark · p Cherry-pick · b Branch · t Tag",
            (Tab::Branches, _, _) if self.browse.showing_tags() => {
                "Space t l Back to branches · Space t p Publish tag · Space t d Delete local tag"
            }
            (Tab::Branches, _, true) => "Space Menus · o Detach at commit · b Branch · t Tag",
            (Tab::Branches, _, false) => {
                "Space Menus · o Switch/track · d Delete merged · n Open review · t Tag"
            }
            (Tab::Stash, _, _) => "Space Menus · a Apply · p Pop · d Drop · [/] Files",
            (Tab::Reviews, _, _) => "Space Menus · r Reconnect · : Choose project",
        };
        bindings::draw_hints(frame, commands, main);
        match self.mode {
            Mode::Help if self.tab == Tab::Status => popup(frame, " Keybindings ", "h/l Tabs; j/k Files; Enter Preview\nM Mark; s/u Stage/unstage file or highlighted hunk\n[/] Select hunk; Tab Diff layer; e Editor; d Discard; i Ignore\nUnmerged paths: e Edit; s Mark resolved\nPaused Git: F5 Continue; F6 Abort; F7 Skip (except merge)\nc Commit; b/B Create/switch branch; f Fetch; z/Z Stash/browse\nSpace Action menus; / Filter; : Commands; r Refresh; q Quit\nF4 Appearance".into()),
            Mode::Help => {
                let detail = match self.tab {
                    Tab::Commits => "[/] File (hunk in preview); {/} File; m Merge parent\nR Reword; S Squash; E Pause to amend (F5/F6)",
                    Tab::Branches if self.browse.showing_tags() => "Space t Tag actions and return to branches",
                    Tab::Branches => "Enter Graph; j/k Select commit; h/l Pan\nSpace b Branch; Space m Merge; Space r Rebase; Space t Tags",
                    Tab::Stash => "[/] Changed files; Space z Stash actions",
                    Tab::Reviews | Tab::Status => "",
                };
                popup(frame, " Keybindings ", format!("{main}\n\n{detail}\n\nh/l Tabs; j/k Move; Esc Back\n/ Filter; : Commands; r Refresh; F4 Appearance"));
            }
            _ => {}
        }
    }

    fn draw_confirmation(&mut self, frame: &mut Frame) {
        if self.mode != Mode::Prompt {
            return;
        }
        let (title, text, approve) = match &self.prompt {
            Some(Prompt::Input { label, .. }) => (
                " Git action ",
                format!("{label}\n\n> {}\n\nCtrl-O New line", self.input),
                "Enter Apply",
            ),
            Some(Prompt::Discard {
                label, untracked, ..
            }) => (
                " Confirm discard ",
                format!(
                    "{}:\n{label}",
                    if *untracked {
                        "Delete this untracked file"
                    } else {
                        "Restore worktree from index; keep staged changes"
                    }
                ),
                "Enter Discard",
            ),
            Some(Prompt::Browse(action)) => (
                " Confirm Git action ",
                if action.input {
                    format!("{}\n\n> {}\n\nCtrl-O New line", action.title, self.input)
                } else {
                    action.title.clone()
                },
                "Enter Apply",
            ),
            Some(Prompt::FinishEdit) => {
                let Some(edit) = &self.edit else { return };
                (
                    " Continue commit amendment ",
                    format!(
                        "Apply current staged changes to {} on {}.\nRecovery: refs/sindri/recovery/{}",
                        edit.commit, edit.branch, edit.tip
                    ),
                    "Enter Apply",
                )
            }
            None => return,
        };
        self.confirmation.draw(frame, title, text, approve);
    }

    fn draw_patch(&self, frame: &mut Frame, area: Rect) {
        let patch = match &self.patch {
            Some(Ok(patch)) if !patch.unified.is_empty() => patch,
            state => {
                let message = match state {
                    Some(Ok(_)) => "No changes in this layer".into(),
                    Some(Err(error)) => status::display(error.to_string().as_bytes()),
                    None => "Loading diff…".into(),
                };
                frame.render_widget(Paragraph::new(message), area);
                return;
            }
        };
        let conflicted = self.entry().is_some_and(|(_, entry)| entry.conflicted());
        let layout = if conflicted {
            DiffLayout::Unified
        } else {
            self.layout
        };
        browse::draw_patch(frame, area, patch, layout, self.scroll);
        if self.mode == Mode::Preview && !conflicted {
            browse::highlight_hunk(frame, area, patch, self.layout, self.scroll.0);
        }
    }

    fn draw_picker(&mut self, frame: &mut Frame) {
        let [input, results, hint] = picker_popup(frame, " Open project ");
        frame.render_widget(
            Paragraph::new(format!(
                "{} > {}",
                if self.manual {
                    "Directory"
                } else {
                    "Fuzzy find"
                },
                self.path
            )),
            input,
        );
        if !self.manual {
            let rows: Vec<_> = self
                .filtered_projects()
                .map(|(_, label)| label.clone())
                .collect();
            if rows.is_empty() {
                frame.render_widget(
                    Paragraph::new(if self.scan.is_some() {
                        "Scanning directories…"
                    } else {
                        "No matching repositories"
                    }),
                    results,
                );
            } else {
                frame.render_stateful_widget(
                    List::new(rows)
                        .highlight_symbol("› ")
                        .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                    results,
                    &mut self.project_list,
                );
            }
        }
        let detail = if self.pending.is_some() {
            "Opening worktree…"
        } else {
            &self.problem
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{detail}\n↑/↓ or Ctrl-P/N · Enter Open · F2 Hosts · Tab Directory · Esc Cancel"
            )),
            hint,
        );
    }
}

fn local_project(path: PathBuf, current: bool) -> (Option<PathBuf>, String) {
    let mut label = status::display(path.as_os_str().as_bytes());
    if current {
        label.push_str("  · current");
    }
    (Some(path), label)
}

fn fuzzy_match(label: &str, lowercase_query: &str) -> bool {
    let mut label = label.chars().flat_map(char::to_lowercase);
    lowercase_query
        .chars()
        .filter(|c| !c.is_whitespace())
        .all(|needle| label.any(|c| c == needle))
}

fn picker_popup(frame: &mut Frame, title: impl Into<ratatui::text::Line<'static>>) -> [Rect; 3] {
    let area = centered(frame.area(), 90, 18);
    frame.render_widget(Clear, area);
    let block = theme::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(inner)
}

#[derive(Default)]
struct Confirmation {
    offset: u16,
    last: usize,
}

impl Confirmation {
    fn ready(&self) -> bool {
        usize::from(self.offset) >= self.last
    }

    fn scroll(&mut self, key: KeyCode) {
        match key {
            KeyCode::Up => self.offset = self.offset.saturating_sub(1),
            KeyCode::Down if !self.ready() => self.offset = self.offset.saturating_add(1),
            _ => {}
        }
    }

    fn draw(&mut self, frame: &mut Frame, title: &str, text: String, approve: &str) {
        let screen = frame.area();
        let width = screen.width.min(76);
        if width < 8 || screen.height < 3 {
            self.offset = 0;
            self.last = 1;
            return;
        }
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let rows = paragraph.line_count(width - 2);
        let height = screen
            .height
            .min(rows.saturating_add(2).clamp(6, 20) as u16);
        self.last = rows.saturating_sub(usize::from(height - 2));
        self.offset = usize::from(self.offset).min(self.last) as u16;
        let hint = if self.ready() {
            format!(" {approve} · Esc Cancel ")
        } else {
            " ↑/↓ Scroll to confirm · Esc Cancel ".into()
        };
        let area = centered(screen, width, height);
        frame.render_widget(Clear, area);
        frame.render_widget(
            paragraph
                .scroll((self.offset, 0))
                .block(theme::bordered().title(title).title_bottom(hint)),
            area,
        );
    }
}

fn popup(frame: &mut Frame, title: &str, text: String) {
    let screen = frame.area();
    let width = screen.width.min(76);
    let content_width = usize::from(width.saturating_sub(2).max(1));
    let rows: usize = text
        .split('\n')
        .map(|line| line.chars().count().max(1).div_ceil(content_width))
        .sum();
    let height = rows.saturating_add(3).clamp(12, usize::from(u16::MAX)) as u16;
    let area = centered(screen, width, height);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(theme::bordered().title(title)),
        area,
    );
}

fn centered(screen: Rect, width: u16, height: u16) -> Rect {
    let width = screen.width.min(width);
    let height = screen.height.min(height);
    Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    )
}

fn change(code: char) -> &'static str {
    match code {
        '.' => "Unchanged",
        'M' => "Modified",
        'A' => "Added",
        'D' => "Deleted",
        'R' => "Renamed",
        'C' => "Copied",
        'T' => "Type changed",
        'U' => "Unmerged",
        '?' => "Untracked",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_refresh_keeps_the_selected_path_or_nearest_row() {
        let root = PathBuf::from("/checkout");
        let mut app = App::new(root.clone(), DiffLayout::default());
        let refresh = |app: &mut App, paths: &[&str]| {
            let (send, receive) = std::sync::mpsc::channel();
            send.send(Ok((
                Some(Status {
                    root: root.clone(),
                    branch: "main".into(),
                    entries: paths
                        .iter()
                        .map(|&path| status::Entry {
                            index: '.',
                            worktree: 'M',
                            label: path.into(),
                            path: path.into(),
                            original: None,
                        })
                        .collect(),
                }),
                None,
            )))
            .unwrap();
            app.pending = Some(receive);
            app.receive();
        };

        refresh(&mut app, &["a", "b", "c"]);
        app.key(KeyCode::Char('j'));
        app.key(KeyCode::Char('j'));
        refresh(&mut app, &["a", "c", "b"]);
        assert_eq!(app.entry().unwrap().1.label, "c");

        refresh(&mut app, &["a", "b"]);
        assert_eq!(app.entry().unwrap().1.label, "b");
    }
}
