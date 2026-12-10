use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    config::Settings,
    desktop::{self, Palette, Theme},
    preview::Preview,
    workspace::{self, Action, Branch, Change, Layer, Status, SyncAction, Workspace, path_label},
};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Host(String),
    Local,
    Project,
    Folder(PathBuf),
    File(PathBuf),
}

impl Node {
    fn matches(&self, path: &Path) -> bool {
        match self {
            Self::Folder(folder) => path.starts_with(folder),
            Self::File(file) => path == file,
            _ => false,
        }
    }

    /// Whether the preview of this row includes `path`.
    fn covers(&self, path: &Path) -> bool {
        *self == Self::Project || self.matches(path)
    }
}

struct Row {
    node: Node,
    depth: usize,
    parent: Option<usize>,
    expandable: bool,
    open: bool,
}

#[derive(Default)]
struct Directory {
    folders: BTreeMap<OsString, Self>,
    files: BTreeSet<OsString>,
}

impl Directory {
    fn insert(&mut self, path: &Path) {
        let mut parts = path.components();
        let Some(file) = parts.next_back() else {
            return;
        };
        let mut folder = self;
        for part in parts {
            folder = folder
                .folders
                .entry(part.as_os_str().to_owned())
                .or_default();
        }
        folder.files.insert(file.as_os_str().to_owned());
    }

    fn rows(&self, app: &App, rows: &mut Vec<Row>, path: &Path, parent: usize) {
        let depth = rows[parent].depth + 1;
        for (name, children) in &self.folders {
            let folder = path.join(name);
            let node = Node::Folder(folder);
            let open = app.open(&node);
            let index = rows.len();
            rows.push(Row {
                node,
                depth,
                parent: Some(parent),
                expandable: true,
                open,
            });
            if open && let Node::Folder(path) = &rows[index].node {
                let path = path.clone();
                children.rows(app, rows, &path, index);
            }
        }
        for name in &self.files {
            rows.push(Row {
                node: Node::File(path.join(name)),
                depth,
                parent: Some(parent),
                expandable: false,
                open: false,
            });
        }
    }
}

struct Picker {
    branches: Vec<Branch>,
    matches: Vec<usize>,
    query: String,
    cursor: usize,
    create: bool,
}

impl Picker {
    fn new(branches: Vec<Branch>) -> Self {
        let mut picker = Self {
            branches,
            matches: Vec::new(),
            query: String::new(),
            cursor: 0,
            create: false,
        };
        picker.filter();
        picker
    }

    fn filter(&mut self) {
        let exact = self.branches.iter().any(|branch| branch.name == self.query);
        self.create = !self.query.trim().is_empty() && !exact;
        let mut ranked: Vec<_> = self
            .branches
            .iter()
            .enumerate()
            .filter_map(|(i, branch)| {
                rank(&branch.name, &self.query).map(|score| (score, branch.remote(), i))
            })
            .collect();
        ranked.sort_unstable();
        self.matches.clear();
        self.matches
            .extend(ranked.into_iter().map(|(_, _, index)| index));
        self.cursor = 0;
    }

    fn len(&self) -> usize {
        self.matches.len() + usize::from(self.create)
    }
}

fn rank(name: &str, query: &str) -> Option<(u8, usize)> {
    if query.is_empty() || name == query {
        return Some((0, 0));
    }
    let name = name.as_bytes();
    let query = query.as_bytes();
    if name
        .get(..query.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(query))
    {
        return Some((1, 0));
    }
    let mut tail = name;
    let mut start = 0;
    let mut end = 0;
    for (i, ch) in query.iter().enumerate() {
        let offset = tail.iter().position(|b| b.eq_ignore_ascii_case(ch))?;
        if i == 0 {
            start = offset;
        }
        tail = &tail[offset + 1..];
        end += offset + 1;
    }
    Some((if end - start == query.len() { 2 } else { 3 }, end))
}

const DIRECT_BINDINGS: &[(&str, &str)] = &[
    ("j/k / ↑↓", "Move through the tree"),
    ("h / ←", "Fold or move to the parent"),
    ("l / Enter", "Open a tree item or focus the diff"),
    ("Tab", "Focus the diff from the tree"),
    ("v", "Mark a file or folder"),
    ("Esc", "Clear tree marks"),
    ("Space", "Stage or unstage files"),
    ("d", "Discard changes"),
    ("s", "Stash changes"),
    ("c", "Commit options"),
    ("b", "Switch or create a branch"),
    ("f", "Fetch options"),
    ("p", "Pull options"),
    ("P", "Push options"),
    ("j/k / ↑↓", "Select a diff hunk"),
    ("Space", "Stage or unstage a hunk"),
    ("h / ← / Esc / Tab", "Return from the diff to the tree"),
    ("Ctrl+D / Ctrl+U", "Scroll the diff by half a page"),
    ("PgDn / PgUp", "Scroll the diff by a page"),
    ("q / Ctrl+C", "Quit Sindri"),
    ("Enter", "Confirm or select in a dialog"),
    ("Alt+Enter", "Insert a line in the commit message"),
    ("↑↓ / Ctrl+N/P", "Move in the branch picker"),
    ("j/k / ↑↓", "Scroll paths in a confirmation"),
    ("Esc", "Close a dialog or popup"),
];

const PREFIX_BINDINGS: &[(&str, &str)] = &[
    ("t", "Toggle diff layout"),
    ("T", "Toggle transparency"),
    ("y", "Copy path"),
    ("r", "Refresh changes"),
    ("?", "Search keybindings"),
];

struct KeybindSearch {
    prefix: String,
    query: String,
    matches: Vec<((u8, usize), usize)>,
    cursor: usize,
}

impl KeybindSearch {
    fn new(prefix: char) -> Self {
        let mut search = Self {
            prefix: format!("Ctrl+{}", prefix.to_ascii_uppercase()),
            query: String::new(),
            matches: Vec::new(),
            cursor: 0,
        };
        search.filter();
        search
    }

    fn filter(&mut self) {
        let query = self.query.trim();
        let suffix = query
            .get(..self.prefix.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(&self.prefix))
            .map_or(query, |_| query[self.prefix.len()..].trim_start());
        self.matches.clear();
        for (index, &(key, label)) in DIRECT_BINDINGS.iter().chain(PREFIX_BINDINGS).enumerate() {
            let key_query = if index < DIRECT_BINDINGS.len() {
                query
            } else {
                suffix
            };
            if let Some(score) = [rank(key, key_query), rank(label, query)]
                .into_iter()
                .flatten()
                .min()
            {
                self.matches.push((score, index));
            }
        }
        self.matches.sort_unstable();
        self.cursor = 0;
    }
}

struct SyncOption {
    key: KeyCode,
    label: &'static str,
    args: &'static [&'static str],
}

impl SyncOption {
    const fn new(key: KeyCode, label: &'static str, args: &'static [&'static str]) -> Self {
        Self { key, label, args }
    }
}

fn sync_options(action: SyncAction) -> &'static [SyncOption] {
    use KeyCode::{Char, Enter};
    match action {
        SyncAction::Fetch => {
            const {
                &[
                    SyncOption::new(Enter, "Fetch default remote", &[]),
                    SyncOption::new(Char('a'), "Append to FETCH_HEAD (-a)", &["-a"]),
                    SyncOption::new(Char('A'), "Fetch all remotes", &["--all"]),
                    SyncOption::new(Char('p'), "Prune stale remote-tracking refs", &["--prune"]),
                    SyncOption::new(Char('t'), "Fetch tags", &["--tags"]),
                ]
            }
        }
        SyncAction::Pull => {
            const {
                &[
                    SyncOption::new(Enter, "Fast-forward only", &["--no-rebase", "--ff-only"]),
                    SyncOption::new(Char('r'), "Rebase local commits", &["--rebase", "--ff"]),
                    SyncOption::new(
                        Char('m'),
                        "Merge if branches diverged",
                        &["--no-rebase", "--ff"],
                    ),
                ]
            }
        }
        SyncAction::Push => {
            const {
                &[
                    SyncOption::new(Enter, "Push using Git defaults", &[]),
                    SyncOption::new(Char('u'), "Push and set upstream", &["--set-upstream"]),
                    SyncOption::new(Char('t'), "Push tags", &["--tags"]),
                    SyncOption::new(Char('a'), "Push atomically", &["--atomic"]),
                    SyncOption::new(
                        Char('f'),
                        "Force with lease (rewrite upstream)",
                        &["--force-with-lease"],
                    ),
                ]
            }
        }
    }
}

const COMMIT_OPTIONS: &[SyncOption] = &[
    SyncOption::new(KeyCode::Enter, "Commit staged changes", &[]),
    SyncOption::new(KeyCode::Char('a'), "Amend last commit", &["--amend"]),
    SyncOption::new(
        KeyCode::Char('e'),
        "Allow an empty commit",
        &["--allow-empty"],
    ),
    SyncOption::new(KeyCode::Char('s'), "Sign off commit", &["--signoff"]),
];

enum Dialog {
    Confirm {
        action: Action,
        targets: BTreeMap<PathBuf, Change>,
        scroll: usize,
    },
    CommitOptions,
    Commit(&'static SyncOption, String),
    SyncOptions(SyncAction),
    Push(&'static SyncOption),
    Branch(Picker),
    WhichKey,
    Keybinds(KeybindSearch),
}

struct App {
    workspace: Option<Workspace>,
    hosts: BTreeSet<String>,
    status: Status,
    directory: Directory,
    rows: Vec<Row>,
    cursor: usize,
    toggled: BTreeSet<Node>,
    marks: BTreeSet<Node>,
    preview: Option<(Node, Preview)>,
    preview_scroll: usize,
    preview_height: usize,
    /// Selected hunk while the preview has focus.
    hunk: usize,
    in_preview: bool,
    /// The tree refreshed, so the loaded preview may be outdated.
    stale: bool,
    settings: Settings,
    dialog: Option<Dialog>,
    sync: Option<(SyncAction, JoinHandle<io::Result<()>>)>,
    message: String,
    theme: Theme,
}

pub(crate) fn run(terminal: &mut DefaultTerminal, directory: &Path) -> io::Result<()> {
    let mut app = App::new(directory);
    let config_path = desktop::config_home().map(|base| base.join("sindri/config.toml"));
    if let Some(path) = &config_path {
        match Settings::load(path) {
            Ok(settings) => app.settings = settings,
            Err(error) => app.message = format!("Could not load settings: {error}"),
        }
    }
    let mut dirty = true;
    let mut last_theme = Instant::now();
    loop {
        dirty |= app.finish_sync();
        // Load the hovered preview only once queued keys are handled, so held j/k stays responsive.
        if dirty && !event::poll(Duration::ZERO)? {
            app.sync_preview();
            terminal.draw(|frame| app.draw(frame))?;
            dirty = false;
        }
        let period = Duration::from_millis(750);
        let wait = period.saturating_sub(last_theme.elapsed());
        let wait = if app.sync.is_some() {
            wait.min(Duration::from_millis(50))
        } else {
            wait
        };
        if event::poll(wait)? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let previous = app.settings;
                    if app.key(key) {
                        return Ok(());
                    }
                    if app.settings != previous {
                        let result = config_path
                            .as_deref()
                            .ok_or_else(|| io::Error::other("no XDG_CONFIG_HOME or HOME"))
                            .and_then(|path| app.settings.save(path, previous));
                        if let Err(error) = result {
                            app.message = format!("Could not save settings: {error}");
                        }
                    }
                    dirty = true;
                }
                Event::Paste(text) => {
                    app.paste(&text);
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => (),
            }
        }
        if last_theme.elapsed() >= period {
            dirty |= app.theme.refresh();
            last_theme = Instant::now();
        }
    }
}

impl App {
    fn new(directory: &Path) -> Self {
        let mut app = Self {
            workspace: Workspace::discover(directory),
            hosts: desktop::hosts(),
            status: Status::default(),
            directory: Directory::default(),
            rows: Vec::new(),
            cursor: 0,
            toggled: BTreeSet::new(),
            marks: BTreeSet::new(),
            preview: None,
            preview_scroll: 0,
            preview_height: 1,
            hunk: 0,
            in_preview: false,
            stale: false,
            settings: Settings::default(),
            dialog: None,
            sync: None,
            message: String::new(),
            theme: Theme::new(),
        };
        app.refresh();
        if let Some(index) = app.rows.iter().position(|row| row.node == Node::Project) {
            app.cursor = index;
        }
        app
    }

    fn refresh(&mut self) {
        if let Some(workspace) = &self.workspace {
            match workspace.status() {
                Ok(status) => {
                    self.status = status;
                    self.directory = Directory::default();
                    for path in self.status.paths.keys() {
                        self.directory.insert(path);
                    }
                    self.marks
                        .retain(|node| self.status.paths.keys().any(|path| node.matches(path)));
                    self.stale = true;
                }
                Err(error) => self.message = error.to_string(),
            }
        }
        self.rebuild();
    }

    fn open(&self, node: &Node) -> bool {
        !matches!(node, Node::Folder(_)) ^ self.toggled.contains(node)
    }

    fn rebuild(&mut self) {
        let focus = self.rows.get(self.cursor).map(|row| row.node.clone());
        let mut rows = Vec::new();
        let host = self
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.host.as_ref())
            .filter(|host| self.hosts.contains(*host));
        for name in &self.hosts {
            self.host_rows(&mut rows, Node::Host(name.clone()), host == Some(name));
        }
        if self.workspace.is_some() && host.is_none() {
            self.host_rows(&mut rows, Node::Local, true);
        }
        self.rows = rows;
        self.cursor = focus
            .and_then(|node| self.rows.iter().position(|row| row.node == node))
            .unwrap_or_else(|| self.cursor.min(self.rows.len().saturating_sub(1)));
    }

    fn host_rows(&self, rows: &mut Vec<Row>, node: Node, has_project: bool) {
        let open = has_project && self.open(&node);
        let parent = rows.len();
        rows.push(Row {
            node,
            depth: 0,
            parent: None,
            expandable: has_project,
            open,
        });
        if open {
            let expandable = !self.status.paths.is_empty();
            let open = expandable && self.open(&Node::Project);
            let index = rows.len();
            rows.push(Row {
                node: Node::Project,
                depth: 1,
                parent: Some(parent),
                expandable,
                open,
            });
            if open {
                self.directory.rows(self, rows, Path::new(""), index);
            }
        }
    }

    fn flip(&mut self, node: Node) {
        if !self.toggled.remove(&node) {
            self.toggled.insert(node);
        }
        self.rebuild();
    }

    fn selected(&self) -> BTreeMap<PathBuf, Change> {
        let focus = self.rows.get(self.cursor).map(|row| &row.node);
        self.status
            .paths
            .iter()
            .filter(|(path, _)| {
                if self.marks.is_empty() {
                    focus.is_some_and(|node| node.matches(path))
                } else {
                    self.marks.iter().any(|node| node.matches(path))
                }
            })
            .map(|(path, change)| (path.clone(), change.clone()))
            .collect()
    }

    fn change(&mut self, action: Action, targets: &BTreeMap<PathBuf, Change>) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        let result = workspace.apply(action, targets);
        let message = match result {
            Ok(()) => format!("{} complete · {} path(s)", action.label(), targets.len()),
            Err(error) => error.to_string(),
        };
        self.message = message;
        self.refresh();
    }

    /// Loads the diff of the focused file, folder or project when focus moved or the tree refreshed.
    fn sync_preview(&mut self) {
        let focus = self.rows.get(self.cursor).map(|row| row.node.clone());
        let same = focus.is_some() && self.preview.as_ref().map(|(node, _)| node) == focus.as_ref();
        if same && !self.stale {
            return;
        }
        self.stale = false;
        if !same {
            self.preview_scroll = 0;
            self.hunk = 0;
            self.in_preview = false;
        }
        if let Some((_, preview)) = &self.preview {
            self.preview_scroll = preview.logical_row(self.preview_scroll);
        }
        self.preview = None;
        let (Some(workspace), Some(node)) = (&self.workspace, focus) else {
            return;
        };
        if !matches!(node, Node::File(_) | Node::Folder(_) | Node::Project) {
            return;
        }
        let mut patches = Vec::new();
        for (path, change) in self
            .status
            .paths
            .iter()
            .filter(|(path, _)| node.covers(path))
            .take(PREVIEW_FILES)
        {
            if let Err(error) = workspace.preview(path, change, &mut patches) {
                self.message = error.to_string();
                return;
            }
        }
        let preview = Preview::new(patches);
        self.hunk = self.hunk.min(preview.hunk_count().saturating_sub(1));
        self.preview = Some((node, preview));
    }

    fn enter_preview(&mut self) {
        self.sync_preview();
        let Some((_, preview)) = &self.preview else {
            return;
        };
        if preview.hunk_count() == 0 {
            self.message = "No text hunks to review here.".into();
            return;
        }
        let index = preview.hunk_at(self.preview_scroll);
        self.in_preview = true;
        self.select_hunk(index);
    }

    fn select_hunk(&mut self, index: usize) {
        if let Some((_, preview)) = &self.preview {
            self.hunk = index;
            self.preview_scroll = preview.reveal(index, self.preview_scroll, self.preview_height);
        }
    }

    fn scroll(&mut self, down: bool, amount: usize) {
        let Some((_, preview)) = &self.preview else {
            return;
        };
        self.preview_scroll = if down {
            (self.preview_scroll + amount).min(preview.len().saturating_sub(self.preview_height))
        } else {
            self.preview_scroll.saturating_sub(amount)
        };
        // Keep the selection on screen so Space never stages a hunk the user cannot see.
        if self.in_preview {
            self.hunk = preview.hunk_at(self.preview_scroll);
        }
    }

    fn stage_hunk(&mut self) {
        let (Some(workspace), Some((_, preview))) = (&self.workspace, &self.preview) else {
            return;
        };
        let Some((patch, bytes)) = preview.hunk_patch(self.hunk) else {
            self.message = "This hunk cannot be staged on its own.".into();
            return;
        };
        self.message = match workspace.apply_hunk(patch, &bytes) {
            Ok(()) if patch.layer == Layer::Staged => "Unstaged hunk".into(),
            Ok(()) => "Staged hunk".into(),
            Err(error) => error.to_string(),
        };
        self.refresh();
    }

    /// Handles a key while the preview has focus; `false` passes it on to the global keys.
    fn preview_key(&mut self, key: KeyEvent) -> bool {
        let last = self
            .preview
            .as_ref()
            .map_or(0, |(_, preview)| preview.hunk_count().saturating_sub(1));
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.select_hunk((self.hunk + 1).min(last)),
            KeyCode::Char('k') | KeyCode::Up => self.select_hunk(self.hunk.saturating_sub(1)),
            KeyCode::Char(' ') if key.kind == KeyEventKind::Press => self.stage_hunk(),
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Esc | KeyCode::Tab => {
                self.in_preview = false
            }
            KeyCode::Char('q' | 'c' | 'b' | 'f' | 'p' | 'P')
            | KeyCode::PageUp
            | KeyCode::PageDown => {
                return false;
            }
            _ => (),
        }
        true
    }

    fn project_name(&self) -> String {
        self.workspace
            .as_ref()
            .map_or_else(String::new, |workspace| {
                path_label(
                    workspace
                        .root
                        .file_name()
                        .map_or(workspace.root.as_path(), Path::new),
                )
            })
    }

    fn paste(&mut self, text: &str) {
        match &mut self.dialog {
            Some(Dialog::Commit(_, message)) => message.extend(
                text.replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .chars()
                    .filter(|ch| matches!(ch, '\n' | '\t') || !ch.is_control()),
            ),
            Some(Dialog::Branch(picker)) => {
                picker
                    .query
                    .extend(text.trim().chars().filter(|ch| !ch.is_control()));
                picker.filter();
            }
            Some(Dialog::Keybinds(search)) => {
                search
                    .query
                    .extend(text.trim().chars().filter(|ch| !ch.is_control()));
                search.filter();
            }
            _ => (),
        }
    }

    fn can_commit(&self) -> bool {
        self.status.paths.values().any(Change::staged)
    }

    fn start_sync(&mut self, action: SyncAction, option: &SyncOption) {
        let Some(workspace) = &self.workspace else {
            self.message = "No Git checkout.".into();
            return;
        };
        match workspace.start_sync(action, option.args) {
            Ok(job) => self.sync = Some((action, job)),
            Err(error) => self.message = format!("{} failed: {error}", action.label()),
        }
    }

    fn finish_sync(&mut self) -> bool {
        if !self.sync.as_ref().is_some_and(|(_, job)| job.is_finished()) {
            return false;
        }
        let (action, job) = self.sync.take().expect("finished Git operation");
        let label = action.label();
        self.message = match job.join() {
            Ok(Ok(())) => format!("{label} complete"),
            Ok(Err(error)) => format!("{label} failed: {error}"),
            Err(_) => format!("{label} worker failed"),
        };
        self.refresh();
        true
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.sync.is_none();
        }
        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char(self.settings.prefix)
            && matches!(self.dialog, None | Some(Dialog::WhichKey))
        {
            if key.kind == KeyEventKind::Press {
                self.dialog = Some(Dialog::WhichKey);
            }
            return false;
        }
        if let Some(dialog) = self.dialog.take() {
            self.dialog = self.dialog_key(dialog, key);
            return false;
        }
        if key.modifiers == KeyModifiers::CONTROL
            && let KeyCode::Char(ch @ ('d' | 'u')) = key.code
        {
            self.scroll(ch == 'd', (self.preview_height / 2).max(1));
            return false;
        }
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return false;
        }
        // A pull can change the index and HEAD; don't mutate either from another binding.
        if self.sync.is_some()
            && matches!(key.code, KeyCode::Char(' ' | 'd' | 's' | 'b' | 'c' | 'q'))
        {
            return false;
        }
        if self.in_preview && self.preview_key(key) {
            return false;
        }
        let focused = self.rows.get(self.cursor);
        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Char('j') | KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(self.rows.len().saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('h') | KeyCode::Left => {
                if let Some(row) = focused {
                    if row.open {
                        self.flip(row.node.clone());
                    } else if let Some(parent) = row.parent {
                        self.cursor = parent;
                    }
                }
            }
            KeyCode::Char('l') | KeyCode::Enter => {
                if let Some(row) = focused {
                    match &row.node {
                        Node::File(_) => self.enter_preview(),
                        _ if row.open => self.cursor += 1,
                        _ if row.expandable => self.flip(row.node.clone()),
                        _ => self.message = "No project or changes under this row".into(),
                    }
                }
            }
            KeyCode::Char('v') => {
                if let Some(row) = focused
                    && matches!(row.node, Node::File(_) | Node::Folder(_))
                    && !self.marks.remove(&row.node)
                {
                    self.marks.insert(row.node.clone());
                }
            }
            KeyCode::Esc => {
                self.marks.clear();
                self.message.clear();
            }
            KeyCode::Char(' ' | 'd' | 's') if key.kind == KeyEventKind::Press => {
                let targets = self.selected();
                if targets.is_empty() {
                    self.message = "Focus or mark a changed file or folder.".into();
                } else if key.code == KeyCode::Char(' ') {
                    let action = if targets.values().any(Change::unstaged) {
                        Action::Stage
                    } else {
                        Action::Unstage
                    };
                    self.change(action, &targets);
                } else {
                    let action = if key.code == KeyCode::Char('d') {
                        Action::Discard
                    } else {
                        Action::Stash
                    };
                    self.dialog = Some(Dialog::Confirm {
                        action,
                        targets,
                        scroll: 0,
                    });
                }
            }
            KeyCode::Tab => self.enter_preview(),
            KeyCode::PageDown => self.scroll(true, self.preview_height),
            KeyCode::PageUp => self.scroll(false, self.preview_height),
            KeyCode::Char('c') if key.kind == KeyEventKind::Press => {
                if self.workspace.is_some() {
                    self.dialog = Some(Dialog::CommitOptions);
                } else {
                    self.message = "No Git checkout.".into();
                }
            }
            KeyCode::Char('b') => {
                if let Some(workspace) = &self.workspace {
                    match workspace.branches() {
                        Ok(branches) => self.dialog = Some(Dialog::Branch(Picker::new(branches))),
                        Err(error) => self.message = error.to_string(),
                    }
                }
            }
            KeyCode::Char(ch @ ('f' | 'p' | 'P'))
                if key.kind == KeyEventKind::Press && self.sync.is_none() =>
            {
                if self.workspace.is_some() {
                    let action = match ch {
                        'f' => SyncAction::Fetch,
                        'p' => SyncAction::Pull,
                        _ => SyncAction::Push,
                    };
                    self.dialog = Some(Dialog::SyncOptions(action));
                } else {
                    self.message = "No Git checkout.".into();
                }
            }
            _ => (),
        }
        false
    }

    fn prefixed_key(&mut self, key: KeyEvent) -> Option<Dialog> {
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        match key.code {
            KeyCode::Char('t') => self.settings.stacked = !self.settings.stacked,
            KeyCode::Char('T') => {
                self.settings.transparent = !self.settings.transparent;
                self.message = if self.settings.transparent {
                    "Terminal transparency on".into()
                } else {
                    "Terminal transparency off".into()
                };
            }
            KeyCode::Char('y') => {
                if let (Some(row), Some(workspace)) = (self.rows.get(self.cursor), &self.workspace)
                {
                    let path = match &row.node {
                        Node::File(path) | Node::Folder(path) => workspace.root.join(path),
                        Node::Project => workspace.root.clone(),
                        _ => return None,
                    };
                    self.message = match desktop::copy_path(&path) {
                        Ok(()) => format!("Copied {}", path_label(&path)),
                        Err(error) => error.to_string(),
                    };
                }
            }
            KeyCode::Char('r') => {
                self.message.clear();
                self.refresh();
            }
            KeyCode::Char('?') => {
                return Some(Dialog::Keybinds(KeybindSearch::new(self.settings.prefix)));
            }
            _ => (),
        }
        None
    }

    fn dialog_key(&mut self, mut dialog: Dialog, key: KeyEvent) -> Option<Dialog> {
        if key.code == KeyCode::Esc {
            return None;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut dialog {
            Dialog::WhichKey if key.kind == KeyEventKind::Press => return self.prefixed_key(key),
            Dialog::WhichKey => (),
            Dialog::Keybinds(search) => match key.code {
                KeyCode::Down => {
                    search.cursor = (search.cursor + 1).min(search.matches.len().saturating_sub(1));
                }
                KeyCode::Up => search.cursor = search.cursor.saturating_sub(1),
                KeyCode::Backspace => {
                    search.query.pop();
                    search.filter();
                }
                KeyCode::Char(ch) if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                    search.query.push(ch);
                    search.filter();
                }
                _ => (),
            },
            Dialog::Confirm {
                action,
                targets,
                scroll,
            } => match key.code {
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    self.change(*action, targets);
                    return None;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = (*scroll + 1).min(targets.len().saturating_sub(1))
                }
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                _ => (),
            },
            Dialog::SyncOptions(action)
                if key.kind == KeyEventKind::Press
                    && key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
            {
                let Some(option) = sync_options(*action)
                    .iter()
                    .find(|option| option.key == key.code)
                else {
                    return Some(dialog);
                };
                if matches!(action, SyncAction::Push) {
                    return Some(Dialog::Push(option));
                }
                self.start_sync(*action, option);
                return None;
            }
            Dialog::Push(option)
                if key.code == KeyCode::Enter
                    && key.modifiers.is_empty()
                    && key.kind == KeyEventKind::Press =>
            {
                self.start_sync(SyncAction::Push, option);
                return None;
            }
            Dialog::SyncOptions(_) | Dialog::Push(_) => (),
            Dialog::CommitOptions
                if key.kind == KeyEventKind::Press && key.modifiers.is_empty() =>
            {
                let Some(option) = COMMIT_OPTIONS.iter().find(|option| option.key == key.code)
                else {
                    return Some(dialog);
                };
                let message = match key.code {
                    KeyCode::Char('a') => match self.workspace.as_ref()?.last_commit_message() {
                        Ok(message) => message,
                        Err(error) => {
                            self.message = error.to_string();
                            return None;
                        }
                    },
                    KeyCode::Char('e') => String::new(),
                    _ if self.can_commit() => String::new(),
                    _ => {
                        self.message = "No staged changes to commit.".into();
                        return None;
                    }
                };
                return Some(Dialog::Commit(option, message));
            }
            Dialog::CommitOptions => (),
            Dialog::Commit(option, message) => match key.code {
                KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => message.push('\n'),
                KeyCode::Enter if !message.trim().is_empty() && key.kind == KeyEventKind::Press => {
                    let workspace = self.workspace.as_ref()?;
                    match workspace.commit(message, option.args) {
                        Ok(()) => {
                            self.message = "Commit complete".into();
                            self.refresh();
                            return None;
                        }
                        Err(error) => {
                            self.message = error.to_string();
                            self.refresh();
                        }
                    }
                }
                KeyCode::Backspace => {
                    message.pop();
                }
                KeyCode::Char(ch) if !control => message.push(ch),
                _ => (),
            },
            Dialog::Branch(picker) => match key.code {
                KeyCode::Down | KeyCode::Char('n') if control || key.code == KeyCode::Down => {
                    picker.cursor = (picker.cursor + 1).min(picker.len().saturating_sub(1));
                }
                KeyCode::Up | KeyCode::Char('p') if control || key.code == KeyCode::Up => {
                    picker.cursor = picker.cursor.saturating_sub(1);
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    let workspace = self.workspace.as_ref()?;
                    let result = if let Some(&index) = picker.matches.get(picker.cursor) {
                        workspace.switch(&picker.branches[index])
                    } else if picker.create {
                        workspace.create_branch(&picker.query)
                    } else {
                        return Some(dialog);
                    };
                    match result {
                        Ok(()) => {
                            self.message = "Switched branch".into();
                            self.refresh();
                            return None;
                        }
                        Err(error) => self.message = error.to_string(),
                    }
                }
                KeyCode::Backspace => {
                    picker.query.pop();
                    picker.filter();
                }
                KeyCode::Char(ch) if !control => {
                    picker.query.push(ch);
                    picker.filter();
                }
                _ => (),
            },
        }
        Some(dialog)
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let palette = self.theme.palette;
        let base = Style::default()
            .fg(palette.foreground)
            .bg(palette.surface(self.settings.transparent));
        let border = base.fg(palette.muted);
        let title = " Sindri ";
        let outer = Block::bordered()
            .style(base)
            .border_style(border)
            .title(Span::styled(title, base.fg(palette.accent)))
            .title_bottom(self.bindings(area.width.saturating_sub(2), palette));
        let mut body = outer.inner(area);
        frame.render_widget(outer, area);
        let progress = self
            .sync
            .as_ref()
            .map(|(action, _)| format!("{} in progress…", action.label()));
        let message = progress.as_deref().unwrap_or(&self.message);
        if !message.is_empty() && body.height > 1 {
            body.height -= 1;
            frame.render_widget(
                Paragraph::new(message).style(base.fg(palette.yellow)),
                Rect::new(body.x, body.bottom(), body.width, 1),
            );
        }
        let stacked = self.settings.stacked;
        let left_width = area
            .width
            .div_ceil(6)
            .max(26.min(body.width / 2))
            .min(body.width);
        let left = Rect::new(body.x, body.y, left_width, body.height);
        let right = Rect::new(left.right(), body.y, body.width - left_width, body.height);
        self.draw_tree(frame, left, palette);
        let preview_title = if let Some((node, _)) = &self.preview {
            let name = match node {
                Node::File(path) | Node::Folder(path) => path_label(path),
                _ => self.project_name(),
            };
            let files = if matches!(node, Node::File(_)) {
                String::new()
            } else {
                let total = self
                    .status
                    .paths
                    .keys()
                    .filter(|path| node.covers(path))
                    .count();
                if total > PREVIEW_FILES {
                    format!(" · first {PREVIEW_FILES} of {total} files")
                } else {
                    format!(" · {total} files")
                }
            };
            let layout = if stacked { "stacked" } else { "side by side" };
            format!(" {name}{files} · {layout} ")
        } else {
            " Preview ".into()
        };
        let panel = Block::new()
            .borders(ratatui::widgets::Borders::LEFT | ratatui::widgets::Borders::TOP)
            .border_style(if self.in_preview {
                base.fg(palette.accent)
            } else {
                border
            })
            .title(Span::styled(preview_title, base.fg(palette.accent)));
        let inner = panel.inner(right);
        frame.render_widget(panel, right);
        let panes_height = if inner.height >= 2 && (stacked || inner.width == 1) {
            inner.height / 2
        } else {
            inner.height
        };
        self.preview_height = usize::from(
            panes_height
                .saturating_sub(u16::from(panes_height >= 2))
                .max(1),
        );
        if let Some((_, preview)) = &mut self.preview {
            self.preview_scroll = preview.layout(inner, stacked, self.preview_scroll);
            self.preview_scroll = self
                .preview_scroll
                .min(preview.len().saturating_sub(self.preview_height));
            if preview.len() != 0 {
                preview.draw(
                    frame,
                    inner,
                    self.settings,
                    self.preview_scroll,
                    self.in_preview.then_some(self.hunk),
                    palette,
                );
            } else {
                frame.render_widget(Paragraph::new("No textual changes.").style(border), inner);
            }
        } else {
            let hint = if self.workspace.is_none() {
                "No Git checkout in the current directory."
            } else if self.status.paths.is_empty() {
                "Working tree clean."
            } else {
                "Hover a changed file or folder to preview its diff."
            };
            frame.render_widget(
                Paragraph::new(hint).style(border).wrap(Wrap { trim: true }),
                inner,
            );
        }
        if let Some(dialog) = &self.dialog {
            self.draw_dialog(frame, dialog, palette);
        }
    }

    fn bindings(&self, width: u16, palette: Palette) -> Line<'static> {
        let active = Style::default().fg(palette.foreground);
        let muted = Style::default().fg(palette.muted);
        let width = usize::from(width);
        let commit = if self.workspace.is_some() && self.sync.is_none() {
            active
        } else {
            muted
        };
        let more = Span::styled(
            format!(" Ctrl+{} More ", self.settings.prefix.to_ascii_uppercase()),
            active,
        );
        let candidates: [(&str, &str, &str); 3] = if self.in_preview {
            [
                (
                    " ↑↓/jk Hunk  Space Stage/Unstage hunk  ^d/^u Scroll  h/Esc/Tab Tree  ",
                    "  b Branch  f Fetch  p Pull  P Push  q Quit ",
                    "c Commit",
                ),
                (
                    " jk Hunk  ␣ Stage±  ^d^u Scroll  h Tree  ",
                    "  b Branch  f Fetch  p Pull  P Push  q Quit ",
                    "c Commit",
                ),
                (" jk ␣ ^d^u h ", " b f/p/P q ", "c"),
            ]
        } else {
            [
                (
                    " ↑↓/jk Move  h/← Fold  l/↵ Open  Tab Diff  v Mark  Space Stage/Unstage  d Discard  s Stash  ",
                    "  b Branch  f Fetch  p Pull  P Push  ^d/^u Scroll  q Quit ",
                    "c Commit",
                ),
                (
                    " jk/↑↓  h/← Fold  l/↵ Open  v Mark  ␣ Stage±  d Discard  s Stash  ",
                    "  b Branch  f Fetch  p Pull  P Push  q Quit ",
                    "c Commit",
                ),
                (" jk↑↓ h l↵ v ␣ d s ", " b f/p/P q ", "c"),
            ]
        };
        for (start, end, label) in candidates {
            if start.width() + label.width() + end.width() + more.width() <= width {
                return Line::from(vec![
                    Span::styled(start, active),
                    Span::styled(label, commit),
                    Span::styled(end, active),
                    more,
                ])
                .alignment(Alignment::Center);
            }
        }
        Line::from(more).alignment(Alignment::Center)
    }

    fn draw_tree(&self, frame: &mut Frame<'_>, area: Rect, palette: Palette) {
        let height = usize::from(area.height);
        if height == 0 || area.width == 0 {
            return;
        }
        let base = Style::default()
            .fg(palette.foreground)
            .bg(palette.surface(self.settings.transparent));
        if self.rows.is_empty() {
            frame.render_widget(
                Paragraph::new("No hosts").style(base.fg(palette.muted)),
                area,
            );
            return;
        }
        let start = self.cursor.saturating_sub(height - 1);
        for (offset, row) in self.rows[start..].iter().take(height).enumerate() {
            let (icon, icon_color, name, badge, color) = match &row.node {
                Node::Host(name) => ("󰒋", None, name.clone(), "", palette.accent),
                Node::Local => ("󰌢", None, "Local".into(), "", palette.accent),
                Node::Project => ("", None, self.project_name(), "", palette.accent),
                Node::Folder(path) => {
                    let changes = self
                        .status
                        .paths
                        .iter()
                        .filter(|(file, _)| file.starts_with(path))
                        .map(|(_, change)| change);
                    (
                        if row.open { "" } else { "" },
                        None,
                        path_label(Path::new(path.file_name().expect("folder name"))),
                        "",
                        stage_color(palette, changes),
                    )
                }
                Node::File(path) => {
                    let change = &self.status.paths[path];
                    let (icon, icon_color) = file_icon(path);
                    (
                        icon,
                        icon_color,
                        path_label(Path::new(path.file_name().expect("file name"))),
                        change.badge(),
                        stage_color(palette, [change]),
                    )
                }
            };
            let marked = self.marks.contains(&row.node)
                || match &row.node {
                    Node::File(path) | Node::Folder(path) => self
                        .marks
                        .iter()
                        .any(|node| matches!(node, Node::Folder(_)) && node.matches(path)),
                    _ => false,
                };
            let focused = start + offset == self.cursor;
            let marker = if marked {
                "◆"
            } else if focused {
                "›"
            } else {
                " "
            };
            let fold = if row.open {
                "▾"
            } else if row.expandable {
                "▸"
            } else {
                " "
            };
            let pad = " ".repeat((2 * row.depth).min(usize::from(area.width.saturating_sub(10))));
            let mut line_area = Rect::new(area.x, area.y + offset as u16, area.width, 1);
            let background = if focused {
                base.bg(palette.accent).fg(palette.background)
            } else if marked {
                base.fg(palette.accent).add_modifier(Modifier::BOLD)
            } else {
                base
            };
            let (status_style, icon_style) = if focused || marked {
                (background, background)
            } else {
                (
                    background.fg(color),
                    background.fg(icon_color.unwrap_or(color)),
                )
            };
            let head = if badge.is_empty() {
                format!("{marker}{pad}{fold}")
            } else {
                format!("{marker}{pad}")
            };
            let line = Line::from(vec![
                Span::styled(head, status_style),
                Span::styled(icon, icon_style),
                Span::styled(format!("{badge} "), status_style),
                Span::styled(name, background),
            ]);
            frame.buffer_mut().set_style(line_area, background);
            if row.node == Node::Project && !self.status.branch.is_empty() {
                let style = if focused {
                    background
                } else {
                    background.fg(palette.muted)
                };
                let branch = format!(" {}", self.status.branch);
                let status = self.branch_badges();
                // Keep at least four cells of the project name; trim the branch before the badges.
                let name = line.spans[3].width();
                let room =
                    usize::from(line_area.width).saturating_sub(line.width() - name + name.min(4));
                let status_width = status.width().min(room);
                let branch_width = branch.width().min(room - status_width);
                line_area.width -= (status_width + branch_width) as u16;
                let slot = Rect::new(line_area.right(), line_area.y, branch_width as u16, 1);
                frame.render_widget(
                    Paragraph::new(branch).style(style.add_modifier(Modifier::ITALIC)),
                    slot,
                );
                frame.render_widget(
                    Paragraph::new(status).style(style),
                    Rect::new(slot.right(), slot.y, status_width as u16, 1),
                );
            }
            frame.render_widget(Paragraph::new(line), line_area);
        }
    }

    fn branch_badges(&self) -> String {
        let mut badges = String::from(" ");
        if self.can_commit() {
            badges.push('+');
        }
        if self.status.paths.values().any(Change::unstaged) {
            badges.push('*');
        }
        match self.status.ahead_behind {
            Some((0, 0)) => badges.push('='),
            Some((ahead, behind)) => {
                if ahead > 0 {
                    let _ = write!(badges, "↑{ahead}");
                }
                if behind > 0 {
                    let _ = write!(badges, "↓{behind}");
                }
            }
            None if self.status.has_upstream => badges.push('?'),
            None if self.status.branch != "(detached)" => badges.push('–'),
            None => (),
        }
        badges.push(' ');
        badges
    }

    fn draw_dialog(&self, frame: &mut Frame<'_>, dialog: &Dialog, palette: Palette) {
        let term = frame.area();
        let which_key = matches!(dialog, Dialog::WhichKey);
        let shortcut_popup = which_key || matches!(dialog, Dialog::Keybinds(_));
        let width = term
            .width
            .saturating_sub(2)
            .min(if which_key { 38 } else { 76 });
        let (name, requested_height) = match dialog {
            Dialog::Confirm {
                action, targets, ..
            } => (action.label(), 3 + targets.len().clamp(1, 10) as u16),
            Dialog::CommitOptions => ("Commit", COMMIT_OPTIONS.len() as u16 + 2),
            Dialog::Commit(option, _) => (option.label, 8),
            Dialog::SyncOptions(action) => (action.label(), sync_options(*action).len() as u16 + 2),
            Dialog::Push(_) => ("Confirm push", 3),
            Dialog::Branch(_) => ("Switch branch", 14),
            Dialog::WhichKey => ("Which-Key", PREFIX_BINDINGS.len() as u16 + 2),
            Dialog::Keybinds(_) => ("Keybindings", 16),
        };
        let top = if which_key {
            term.height.saturating_sub(requested_height + 1).max(1)
        } else {
            (u32::from(term.height) * 2 / 7) as u16
        };
        let max_height = term.height.saturating_sub(top + u16::from(shortcut_popup));
        if width < 3 || max_height < 3 {
            return;
        }
        let area = Rect::new(
            term.x + (term.width - width) / 2,
            term.y + top,
            width,
            max_height.min(requested_height),
        );
        let base = Style::default()
            .fg(palette.foreground)
            .bg(palette.surface(self.settings.transparent));
        let accent = base.fg(palette.accent);
        let help = match dialog {
            Dialog::Commit(_, _) => " Enter Commit · Alt+Enter New line · Esc Cancel ",
            Dialog::SyncOptions(_) | Dialog::CommitOptions => " Choose a key · Esc Cancel ",
            Dialog::Push(_) => " Enter Push · Esc Cancel ",
            Dialog::Branch(_) => " ↑↓ / Ctrl+n/p Move · Enter Select · Esc Cancel ",
            Dialog::Confirm { .. } => " Enter Confirm · Esc Cancel · ↑↓ Scroll ",
            Dialog::WhichKey => " Esc Cancel ",
            Dialog::Keybinds(_) => " ↑↓ Browse · Esc Close ",
        };
        let title = if which_key {
            format!(
                " {name} · Ctrl+{} ",
                self.settings.prefix.to_ascii_uppercase()
            )
        } else {
            format!(" {name} ")
        };
        let popup = Block::bordered()
            .style(base)
            .border_style(accent)
            .title(Span::styled(title, accent))
            .title_bottom(Line::styled(help, base.fg(palette.muted)).alignment(Alignment::Center));
        let body = popup.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(popup, area);
        match dialog {
            Dialog::WhichKey => {
                let lines: Vec<_> = PREFIX_BINDINGS
                    .iter()
                    .take(usize::from(body.height))
                    .map(|(key, label)| {
                        Line::from(vec![
                            Span::styled(format!(" {key}  "), accent),
                            Span::raw(*label),
                        ])
                    })
                    .collect();
                frame.render_widget(Paragraph::new(lines).style(base), body);
            }
            Dialog::Keybinds(search) => {
                let query = if search.query.is_empty() {
                    " Search keybindings".into()
                } else {
                    format!(" » {}▏", search.query)
                };
                let mut lines = vec![Line::styled(query, accent)];
                let height = usize::from(body.height.saturating_sub(1));
                let start = search.cursor.saturating_sub(height.saturating_sub(1));
                for (offset, &(_, index)) in
                    search.matches.iter().skip(start).take(height).enumerate()
                {
                    let text = if let Some(&(key, label)) = DIRECT_BINDINGS.get(index) {
                        format!(" {key}  ·  {label}")
                    } else {
                        let (key, label) = PREFIX_BINDINGS[index - DIRECT_BINDINGS.len()];
                        format!(" {} {key}  ·  {label}", search.prefix)
                    };
                    let style = if start + offset == search.cursor {
                        base.fg(palette.background).bg(palette.accent)
                    } else {
                        base
                    };
                    lines.push(Line::styled(text, style));
                }
                if search.matches.is_empty() {
                    lines.push(Line::styled(
                        " No matching keybindings",
                        base.fg(palette.muted),
                    ));
                }
                frame.render_widget(Paragraph::new(lines).style(base), body);
            }
            Dialog::SyncOptions(_) | Dialog::CommitOptions => {
                let options = match dialog {
                    Dialog::SyncOptions(action) => sync_options(*action),
                    _ => COMMIT_OPTIONS,
                };
                let lines: Vec<_> = options
                    .iter()
                    .take(usize::from(body.height))
                    .map(|option| {
                        let key = match option.key {
                            KeyCode::Char(ch) => format!(" {ch}  "),
                            _ => " Enter  ".into(),
                        };
                        Line::from(vec![Span::styled(key, accent), Span::raw(option.label)])
                    })
                    .collect();
                frame.render_widget(Paragraph::new(lines).style(base), body);
            }
            Dialog::Push(option) => frame.render_widget(
                Paragraph::new(if option.args.contains(&"--force-with-lease") {
                    format!(
                        " Rewrite the upstream of {} if the lease still matches?",
                        self.status.branch
                    )
                } else {
                    format!(" {} using the configured Git destination?", option.label)
                })
                .style(base.fg(palette.yellow)),
                body,
            ),
            Dialog::Confirm {
                action,
                targets,
                scroll,
            } => {
                let warning = if *action == Action::Discard {
                    "Permanently discard staged, unstaged, and untracked changes"
                } else {
                    "Save changes to a recoverable Git stash and remove them"
                };
                let mut lines = vec![Line::styled(
                    format!("{warning} · {} path(s)", targets.len()),
                    base.fg(palette.yellow),
                )];
                let height = usize::from(body.height.saturating_sub(1));
                let start = (*scroll).min(targets.len().saturating_sub(height));
                lines.extend(
                    targets
                        .keys()
                        .skip(start)
                        .take(height)
                        .map(|path| Line::from(path_label(path))),
                );
                frame.render_widget(Paragraph::new(lines).style(base), body);
            }
            Dialog::Commit(_, message) => {
                let input = if message.is_empty() {
                    "Commit message ▏".into()
                } else {
                    format!("{message}▏")
                };
                let widget = Paragraph::new(input)
                    .style(if message.is_empty() { accent } else { base })
                    .wrap(Wrap { trim: false });
                // Keep the end of a multiline message visible.
                let offset = input_lines(message).saturating_sub(usize::from(body.height));
                frame.render_widget(
                    widget.scroll((offset.min(u16::MAX as usize) as u16, 0)),
                    body,
                );
            }
            Dialog::Branch(picker) => {
                let query = if picker.query.is_empty() {
                    "Search local and remote branches".into()
                } else {
                    format!("» {}▏", picker.query)
                };
                let mut lines = vec![Line::styled(query, accent)];
                let height = usize::from(body.height.saturating_sub(1));
                if picker.len() == 0 {
                    lines.push(Line::styled(
                        "No branches. Type a name to create one.",
                        base.fg(palette.muted),
                    ));
                }
                let start = picker.cursor.saturating_sub(height.saturating_sub(1));
                for index in start..(start + height).min(picker.len()) {
                    let focused = index == picker.cursor;
                    let text = if let Some(&matched) = picker.matches.get(index) {
                        let branch = &picker.branches[matched];
                        let kind = if branch.remote() {
                            "remote"
                        } else if branch.name == self.status.branch {
                            "current"
                        } else {
                            "local"
                        };
                        format!(" {}  [{kind}]", workspace::label(branch.name.as_bytes()))
                    } else {
                        format!(" Create {} from {}", picker.query, self.status.branch)
                    };
                    let style = if focused {
                        base.fg(palette.background).bg(palette.accent)
                    } else {
                        base
                    };
                    lines.push(Line::styled(text, style));
                }
                frame.render_widget(Paragraph::new(lines).style(base), body);
            }
        }
    }
}

/// Folders beyond this many changed files preview only the first ones, to keep hovering instant.
const PREVIEW_FILES: usize = 50;

/// Green when fully staged, orange when partly staged, yellow when nothing is staged.
fn stage_color<'a>(palette: Palette, changes: impl IntoIterator<Item = &'a Change>) -> Color {
    let (mut staged, mut unstaged) = (false, false);
    for change in changes {
        staged |= change.staged();
        unstaged |= change.unstaged();
    }
    match (staged, unstaged) {
        (true, false) => palette.green,
        (true, true) => palette.orange,
        _ => palette.yellow,
    }
}

fn input_lines(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count() + 1
}

/// Nerd Font glyph and brand color (nvim-web-devicons palette) for a file; `None` keeps the status color.
fn file_icon(path: &Path) -> (&'static str, Option<Color>) {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let (icon, rgb) = if name == "Dockerfile" {
        ("", 0x458ee6)
    } else if name.starts_with(".git") {
        ("", 0xf14c28)
    } else {
        match path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
        {
            "rs" => ("", 0xdea584),
            "py" => ("", 0xffbc03),
            "js" | "mjs" | "cjs" | "jsx" => ("", 0xcbcb41),
            "ts" | "tsx" => ("", 0x519aba),
            "go" => ("", 0x00add8),
            "c" | "h" => ("", 0x599eff),
            "cpp" | "cc" | "hpp" => ("", 0x519aba),
            "java" => ("", 0xcc3e44),
            "lua" => ("", 0x51a0cf),
            "rb" => ("", 0xc12127),
            "php" => ("", 0xa074c4),
            "html" | "htm" => ("", 0xe44d26),
            "css" | "scss" => ("", 0x42a5f5),
            "md" => ("", 0xdddddd),
            "json" => ("", 0xcbcb41),
            "toml" | "yaml" | "yml" | "ini" | "conf" => ("", 0x6d8086),
            "sh" | "bash" | "zsh" | "fish" => ("", 0x89e051),
            "lock" => ("", 0xbbbbbb),
            "sql" => ("", 0xdad8d8),
            "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" => ("", 0xa074c4),
            "txt" => ("", 0x89e051),
            _ => return ("󰈔", None),
        }
    };
    (icon, Some(Color::from_u32(rgb)))
}

#[cfg(test)]
#[path = "ui_tests.rs"]
mod tests;
