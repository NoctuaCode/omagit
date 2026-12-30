use std::{
    borrow::Cow,
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc::Receiver},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Borders, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    config::{Settings, keymap::Keymap},
    desktop::{self, Palette, Theme},
    pipeline::{self, Pipelines},
    preview::Preview,
    review::{
        self, Project, Reviews,
        pipeline_api::Kind as ForgeKind,
        projects::{Choice as ProjectChoice, Projects},
    },
    workspace::{
        self, Action, Branch, BranchSyncTarget, Change, CherryPick, CommitAction, CommitHead,
        Layer, Replay, ReplayState, Status, SyncAction, Workspace, path_label,
    },
};

mod hosted_settings;
pub(crate) mod panel_search;
mod remote_branches;
use hosted_settings::HostedSettings;
use panel_search::PanelSearch;
use remote_branches::RemoteBranches;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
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
    upstream_for: Option<Branch>,
}

impl Picker {
    fn new(branches: Vec<Branch>) -> Self {
        let mut picker = Self {
            branches,
            matches: Vec::new(),
            query: String::new(),
            cursor: 0,
            create: false,
            upstream_for: None,
        };
        picker.filter();
        picker
    }

    fn filter(&mut self) {
        let exact = self.branches.iter().any(|branch| branch.name == self.query);
        self.create = self.upstream_for.is_none() && !self.query.trim().is_empty() && !exact;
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
    ("/", "Fuzzy-find in the focused panel"),
    (
        "0",
        "Browse projects on configured servers or return to the local checkout",
    ),
    (
        "Enter",
        "Projects: open the selected server, toggle a group, or select a project",
    ),
    (
        "c",
        "Projects: clone the selected repository into a local directory",
    ),
    ("1", "Show the Changes tab"),
    (
        "2",
        "Show local branch history or browse the selected project's remote branches",
    ),
    ("R", "Projects and remote branches: refresh from the server"),
    ("j/k / ↑↓", "Select a branch to preview its commits"),
    ("Home / End", "Remote branches: select the first or last branch"),
    ("PgDn / PgUp / Ctrl+D / Ctrl+U", "Scroll the commit graph"),
    (
        "Enter / Tab / →",
        "Focus the commit graph from the branches list",
    ),
    ("Enter", "Open details from the focused commit graph"),
    (
        "Ctrl+C / y / c",
        "Commit preview: toggle the selected commit in Picks",
    ),
    (
        "C",
        "Commit preview: immediately cherry-pick the selected commit",
    ),
    (
        "Tab / Shift+Tab",
        "Branches: cycle focus between branch list, graph, and Picks",
    ),
    ("Delete / d", "Picks: remove the selected queued commit"),
    (
        "Ctrl+V / p",
        "Branches and Picks: paste queued commits into the selected local branch",
    ),
    ("v", "Commit preview: revert the selected commit"),
    (
        "s",
        "Commit preview: check out the selected commit (detached HEAD)",
    ),
    (
        "n",
        "Commit preview: create a branch at the selected commit",
    ),
    ("t", "Commit preview: create a lightweight or annotated tag"),
    (
        "d",
        "Commit preview: delete a local tag from the selected commit",
    ),
    ("Y", "Commit preview: copy the full commit hash"),
    (
        "a",
        "Commit preview: continue or abort a cherry-pick or revert",
    ),
    (
        "R",
        "Commit preview: soft or mixed reset to the selected commit",
    ),
    ("s", "Branches: switch to the selected branch"),
    ("n", "Branches: create a branch from the selection"),
    ("r", "Branches: rename the selected local branch"),
    ("d", "Branches: delete the selected merged local branch"),
    (
        "u",
        "Branches: set or unset the selected local branch's upstream",
    ),
    (
        "m",
        "Branches: merge the selected branch into the checked-out branch",
    ),
    (
        "R",
        "Branches: rebase the checked-out branch onto the selection",
    ),
    ("j/k / ↑↓", "Move through the tree"),
    ("h / ←", "Fold or move to the parent"),
    ("l / → / Enter", "Open a tree item or focus the diff"),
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
    ("q / Ctrl+C", "Quit Omagit"),
    ("?", "Search keybindings in hosted project, pipeline, settings, or branch views"),
    ("Enter", "Confirm or select in a command dialog"),
    ("j/k / ↑↓", "Scroll paths in a confirmation"),
    ("Esc", "Close a command dialog or popup"),
    ("PgUp / PgDn", "Pipelines / Actions: page through results or logs"),
    ("Home / End", "Pipelines / Actions: go to the start or end of the job log"),
];

const EDITOR_BINDINGS: &[(&str, &str)] = &[
    ("Alt+Enter", "Insert a line in the commit message"),
    ("↑↓ / Ctrl+N / Ctrl+P", "Move in the branch picker"),
    ("Ctrl+S", "Save a GitLab settings or variable edit"),
    ("Esc", "Cancel text entry or close keybinding help"),
];

const PREFIX_BINDINGS: &[(&str, &str)] = &[
    ("t", "Toggle diff layout"),
    ("T", "Toggle transparency"),
    ("y", "Copy path"),
    ("r", "Refresh the current panel"),
    ("p", "Open Pull options from the branch list"),
    ("?", "Search keybindings"),
];

struct KeybindSearch {
    bindings: Vec<(String, &'static str)>,
    query: String,
    matches: Vec<((u8, usize), usize)>,
    cursor: usize,
}

impl KeybindSearch {
    fn new(keymap: &Keymap, legacy_prefix: char) -> Self {
        let prefix = prefix_label(keymap.prefix(legacy_prefix));
        let direct = |&(keys, label): &(&'static str, &'static str)| {
            let keys = keymap.direct_caption(keys, legacy_prefix);
            (binding_label(&keys).to_owned(), label)
        };
        let mut search = Self {
            bindings: DIRECT_BINDINGS
                .iter()
                .map(direct)
                .chain(PREFIX_BINDINGS.iter().map(|&(key, label)| {
                    let keys = keymap.after_prefix.caption(key);
                    let chord = if keys.is_empty() {
                        binding_label(&keys).to_owned()
                    } else {
                        keys.split(" / ")
                            .map(|key| format!("{prefix} {key}"))
                            .collect::<Vec<_>>()
                            .join(" / ")
                    };
                    (chord, label)
                }))
                .chain(review::BINDINGS.iter().chain(pipeline::BINDINGS).chain(hosted_settings::BINDINGS).map(direct))
                .chain(EDITOR_BINDINGS.iter().map(|&(key, label)| (key.to_owned(), label)))
                .collect(),
            query: String::new(),
            matches: Vec::new(),
            cursor: 0,
        };
        search.filter();
        search
    }

    fn filter(&mut self) {
        let query = self.query.trim();
        self.matches.clear();
        for (index, (key, label)) in self.bindings.iter().enumerate() {
            if let Some(score) = [rank(key, query), rank(label, query)]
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

const BRANCH_PUSH_OPTIONS: &[SyncOption] = &[
    SyncOption::new(KeyCode::Enter, "Push checked-out branch", &[]),
    SyncOption::new(
        KeyCode::Char('u'),
        "Push and set upstream",
        &["--set-upstream"],
    ),
    SyncOption::new(KeyCode::Char('a'), "Push atomically", &["--atomic"]),
];

enum BranchOperation {
    Delete(Branch),
    Integrate {
        selected: Branch,
        current: String,
        rebase: bool,
    },
    Sync(SyncAction, BranchSyncTarget, &'static SyncOption),
}

impl BranchOperation {
    fn label(&self) -> &'static str {
        match self {
            Self::Delete(_) => "Delete branch",
            Self::Integrate { rebase: true, .. } => "Rebase",
            Self::Integrate { .. } => "Merge",
            Self::Sync(action, ..) => action.label(),
        }
    }

    fn question(&self) -> String {
        match self {
            Self::Delete(branch) => format!(
                "Delete local branch {} if fully merged?",
                branch.display_name()
            ),
            Self::Integrate {
                selected,
                current,
                rebase,
            } => {
                let current = workspace::label(current.as_bytes());
                let selected = selected.display_name();
                if *rebase {
                    format!("Rebase {current} onto {selected}? This can rewrite local commits.")
                } else {
                    format!("Merge {selected} into {current}?")
                }
            }
            Self::Sync(action, target, option) => {
                format!("{} · {}", target.description(*action), option.label)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum CommitName {
    Branch,
    Tag { annotated: bool },
}

enum MainlineAction {
    Replay(Replay, CommitHead),
    Queue(String),
}

enum CommitChoice {
    Mainline {
        action: MainlineAction,
        oid: String,
        parents: Vec<String>,
    },
    DeleteTag {
        oid: String,
        tags: Vec<OsString>,
    },
}

impl CommitChoice {
    fn len(&self) -> usize {
        match self {
            Self::Mainline { parents, .. } => parents.len(),
            Self::DeleteTag { tags, .. } => tags.len(),
        }
    }

    fn item(&self, index: usize) -> String {
        match self {
            Self::Mainline { parents, .. } => format!(" Parent {} · {}", index + 1, parents[index]),
            Self::DeleteTag { tags, .. } => {
                format!(" {}", workspace::label(tags[index].as_encoded_bytes()))
            }
        }
    }
}

enum CommitConfirmation {
    Action {
        action: CommitAction,
        head: CommitHead,
        oid: String,
        parent: Option<String>,
    },
    DeleteTag {
        oid: String,
        tag: OsString,
    },
    Recovery {
        head: CommitHead,
        replay: ReplayState,
        abort: bool,
    },
    PastePicks {
        destination: Branch,
        tip: String,
        from: CommitHead,
        count: usize,
    },
}

impl CommitConfirmation {
    fn title(&self) -> &'static str {
        match self {
            Self::Action { action, .. } => action.label(),
            Self::DeleteTag { .. } => "Delete local tag",
            Self::Recovery { abort: true, .. } => "Abort replay",
            Self::Recovery { .. } => "Continue replay",
            Self::PastePicks { .. } => "Paste picks",
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Action {
                action,
                head,
                oid,
                parent,
            } => {
                let head = head.display();
                match action {
                    CommitAction::Replay(replay, mainline) => {
                        let detail = match (mainline, parent) {
                            (Some(number), Some(parent)) => {
                                format!("\nMainline parent {number}:\n{parent}")
                            }
                            _ => String::new(),
                        };
                        format!("{} this commit onto {head}?\n{oid}{detail}", replay.label())
                    }
                    CommitAction::Checkout => {
                        format!("Check out this commit from {head}?\n{oid}\nHEAD will be detached.")
                    }
                    CommitAction::Reset { mixed } => {
                        let effect = if *mixed {
                            "Resets the index; working files stay unchanged."
                        } else {
                            "Keeps the index and working files unchanged."
                        };
                        format!("Move {head} to this commit?\n{oid}\n{effect}")
                    }
                }
            }
            Self::DeleteTag { oid, tag } => {
                let tag = workspace::label(tag.as_encoded_bytes());
                format!(
                    "Delete local tag {tag}, which points to:\n{oid}\nNo remote tag is changed."
                )
            }
            Self::Recovery {
                head,
                replay,
                abort,
            } => {
                let verb = if *abort { "Abort" } else { "Continue" };
                let label = replay.kind.label();
                let head = head.display();
                let oid = &replay.oid;
                let suffix = if *abort {
                    "\nGit restores the pre-operation state, discarding conflict resolutions."
                } else {
                    "\nResolve and stage any conflicts before continuing."
                };
                format!("{verb} {label} on {head}?\n{oid}{suffix}")
            }
            Self::PastePicks {
                destination,
                tip,
                from,
                count,
            } => {
                let branch = destination.display_name();
                let action = if from.reference.as_deref() == Some(destination.reference()) {
                    format!("Paste {count} queued commit(s) onto {branch}")
                } else {
                    format!("Switch to {branch} and paste {count} queued commit(s)")
                };
                format!(
                    "{action} in Picks order?\nTarget tip: {tip}\nStops on the first failure; unapplied picks remain queued."
                )
            }
        }
    }
}

enum CommitDialog {
    Confirm {
        operation: CommitConfirmation,
        visible: Cell<bool>,
    },
    Pick(CommitChoice, usize),
    Name {
        oid: String,
        kind: CommitName,
        input: String,
    },
    TagType(String),
    TagMessage {
        oid: String,
        tag: String,
        input: String,
    },
    Reset {
        oid: String,
        head: CommitHead,
    },
    Recovery {
        head: CommitHead,
        replay: ReplayState,
    },
}

impl CommitDialog {
    fn confirm(operation: CommitConfirmation) -> Self {
        Self::Confirm {
            operation,
            visible: Cell::new(false),
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Confirm { operation, .. } => operation.title(),
            Self::Pick(CommitChoice::Mainline { .. }, _) => "Choose mainline parent",
            Self::Pick(CommitChoice::DeleteTag { .. }, _) => "Choose local tag to delete",
            Self::Name {
                kind: CommitName::Branch,
                ..
            } => "Create branch at commit",
            Self::Name { .. } | Self::TagType(_) => "Create tag",
            Self::TagMessage { .. } => "Annotated tag message",
            Self::Reset { .. } => "Reset checked-out branch",
            Self::Recovery { .. } => "Recover cherry-pick or revert",
        }
    }

    fn help(&self) -> &'static str {
        match self {
            Self::Confirm { .. } => " Enter Confirm · Esc Cancel ",
            Self::Pick(..) => " ↑↓ / jk Move · Enter Select · Esc Cancel ",
            Self::Name { .. } => " Enter Save · Esc Cancel ",
            Self::TagMessage { .. } => " Enter Save · Alt+Enter New line · Esc Cancel ",
            Self::TagType(_) | Self::Reset { .. } | Self::Recovery { .. } => {
                " Choose a key · Esc Cancel "
            }
        }
    }

    fn height(&self) -> u16 {
        match self {
            Self::Confirm { .. } => 14,
            Self::Pick(choice, _) => (choice.len().clamp(1, 10) + 2) as u16,
            Self::TagMessage { .. } => 8,
            _ => 6,
        }
    }
}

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
    BranchName {
        source: Branch,
        rename: bool,
        input: String,
    },
    BranchConfirm(BranchOperation),
    CommitPreview(CommitDialog),
    WhichKey,
    Keybinds(KeybindSearch),
    PanelSearch(PanelSearch),
}

fn graph_line(raw: &[u8]) -> GraphRow {
    let mut fields = raw.splitn(6, |&byte| byte == 0);
    let mut lane = fields
        .next()
        .unwrap_or_default()
        .split(|&byte| byte == 0x1b);
    let mut line = Line::raw(workspace::label(lane.next().unwrap_or_default()));
    // Decode only Git's configured lane colors; commit metadata is always treated as text.
    let colors = [
        Color::Red,
        Color::Green,
        Color::Yellow,
        Color::LightBlue,
        Color::Magenta,
        Color::Cyan,
    ];
    for part in lane {
        match part {
            [b'[', b'3', index @ b'1'..=b'6', b'm', text @ ..] => {
                line.push_span(Span::styled(
                    workspace::label(text),
                    colors[(index - b'1') as usize],
                ));
            }
            [b'[', b'm', text @ ..] | [b'[', b'0', b'm', text @ ..] => {
                line.push_span(Span::raw(workspace::label(text)));
            }
            _ => {
                line.push_span(Span::raw(r"\u{1b}"));
                line.push_span(Span::raw(workspace::label(part)));
            }
        }
    }
    let oid = fields.next().map(workspace::label);
    let mut label = String::new();
    if let (Some(hash), Some(refs), Some(subject)) = (fields.next(), fields.next(), fields.next()) {
        let refs = workspace::label(refs);
        let subject = workspace::label(subject);
        label.push_str(&subject);
        label.push_str(&refs);
        line.push_span(Span::styled(workspace::label(hash), Color::Yellow));
        if !refs.is_empty() {
            line.push_span(Span::styled(refs, Color::Cyan));
        }
        line.push_span(Span::raw(" "));
        line.push_span(Span::raw(subject));
        if let Some(metadata) = fields.next() {
            let metadata = workspace::label(metadata);
            label.push_str(&metadata);
            line.push_span(Span::styled(metadata, Modifier::DIM));
        }
    }
    GraphRow {
        oid,
        label,
        paragraph: Paragraph::new(line).wrap(Wrap { trim: false }),
        start: 0,
    }
}

struct GraphRow {
    oid: Option<String>,
    label: String,
    paragraph: Paragraph<'static>,
    start: usize,
}

struct CommitDetails {
    text: String,
    diff: Preview,
    scroll: usize,
    max_scroll: usize,
    search_match: Option<usize>,
}

#[derive(Default)]
struct History {
    branches: Vec<Branch>,
    cursor: usize,
    loaded: Option<usize>,
    graph: Vec<GraphRow>,
    graph_focused: bool,
    picks_focused: bool,
    selected_commit: Option<usize>,
    details: Option<CommitDetails>,
    scroll: usize,
    height: usize,
    graph_width: u16,
    graph_rows: usize,
}

impl History {
    fn active_commit(&self) -> Option<usize> {
        self.selected_commit.or_else(|| {
            let first = self
                .graph
                .partition_point(|row| row.start <= self.scroll)
                .saturating_sub(1);
            if self.graph_width == 0 {
                return self.graph.iter().position(|row| row.oid.is_some());
            }
            self.graph[first..]
                .iter()
                .position(|row| row.oid.is_some())
                .map(|index| index + first)
                .or_else(|| {
                    self.graph[..first]
                        .iter()
                        .rposition(|row| row.oid.is_some())
                })
        })
    }

    fn move_commit(&mut self, down: bool) {
        let Some(current) = self.active_commit() else {
            return;
        };
        let next = if down {
            self.graph[current + 1..]
                .iter()
                .position(|row| row.oid.is_some())
                .map(|index| index + current + 1)
        } else {
            self.graph[..current]
                .iter()
                .rposition(|row| row.oid.is_some())
        };
        if next.is_some() {
            self.selected_commit = next;
        }
    }
}

struct Pick {
    commit: CherryPick,
    subject: String,
}

struct PendingPick {
    head: CommitHead,
    oid: String,
}

enum PickJob {
    Paste {
        applied: Receiver<()>,
        destination: Branch,
    },
    Recovery {
        oid: String,
        abort: bool,
    },
}

#[derive(Default)]
struct Picks {
    entries: Vec<Pick>,
    cursor: usize,
    pending: Option<PendingPick>,
    job: Option<PickJob>,
}

impl Picks {
    fn remove(&mut self, index: usize) {
        let removed = self.entries.remove(index);
        if self
            .pending
            .as_ref()
            .is_some_and(|pick| pick.oid == removed.commit.oid)
        {
            self.pending = None;
        }
        self.clamp_cursor();
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.entries.len().saturating_sub(1));
    }
}

fn prefix_label(prefix: char) -> String {
    format!("Ctrl+{}", prefix.to_ascii_uppercase())
}

fn binding_label(keys: &str) -> &str {
    if keys.is_empty() { "Unbound" } else { keys }
}

struct App {
    launch_directory: PathBuf,
    workspace: Option<Workspace>,
    projects: Projects,
    in_projects: bool,
    remote_project: Option<Arc<Project>>,
    submodules: BTreeSet<PathBuf>,
    status: Status,
    directory: Directory,
    rows: Vec<Row>,
    cursor: usize,
    toggled: BTreeSet<Node>,
    marks: BTreeSet<Node>,
    preview: Option<(Node, Preview)>,
    history: Option<History>,
    local_branch_count: Option<usize>,
    remote_branches: RemoteBranches,
    reviews: Reviews,
    in_reviews: bool,
    pipelines: Pipelines,
    in_pipelines: bool,
    hosted_settings: HostedSettings,
    in_hosted_settings: bool,
    picks: Picks,
    preview_scroll: usize,
    preview_height: usize,
    /// Selected hunk while the preview has focus.
    hunk: usize,
    in_preview: bool,
    /// The tree refreshed, so the loaded preview may be outdated.
    stale: bool,
    settings: Settings,
    keymap: Keymap,
    dialog: Option<Dialog>,
    sync: Option<(&'static str, JoinHandle<io::Result<()>>)>,
    message: String,
    theme: Theme,
}

pub(crate) fn run(terminal: &mut DefaultTerminal, directory: &Path) -> io::Result<()> {
    let mut app = App::new(directory);
    let config_path = desktop::config_home().map(|base| base.join("omagit/config.toml"));
    if let Some(path) = &config_path {
        match Settings::load_with_appearance(path) {
            Ok((settings, appearance)) => {
                app.settings = settings;
                match appearance {
                    Ok(theme) => app.theme = theme,
                    Err(error) => app.message = format!("Could not load appearance: {error}"),
                }
            }
            Err(error) => app.message = format!("Could not load settings: {error}"),
        }
        app.theme.refresh();
    }
    if let Some(path) = &config_path {
        match Keymap::load(&path.with_file_name("keymap.toml"), app.settings.prefix) {
            Ok(keymap) => app.keymap = keymap,
            Err(error) => {
                if !app.message.is_empty() {
                    app.message.push_str(" · ");
                }
                let _ = write!(app.message, "Could not load keymap.toml: {error}");
            }
        }
    }
    let mut dirty = true;
    let mut last_theme = Instant::now();
    loop {
        // Load the hovered preview only once queued keys are handled, so held j/k stays responsive.
        let queued_keys = event::poll(Duration::ZERO)?;
        // Don't reorder search results between displaying them and handling a queued key.
        if !queued_keys || !matches!(app.dialog, Some(Dialog::PanelSearch(_))) {
            dirty |= app.finish_sync();
            dirty |= app.projects.tick(app.in_projects && !queued_keys);
            dirty |= app.reviews.tick(app.in_reviews && !queued_keys);
            dirty |= app.pipelines.tick(app.in_pipelines && !queued_keys);
            dirty |= app.hosted_settings.tick();
            dirty |= app
                .remote_branches
                .tick(app.remote_project.as_ref().filter(|_| !queued_keys));
        }
        if dirty && !queued_keys {
            app.sync_preview();
            terminal.draw(|frame| app.draw(frame))?;
            dirty = false;
        }
        let period = Duration::from_millis(750);
        let wait = period.saturating_sub(last_theme.elapsed());
        let wait = if app.sync.is_some()
            || app.projects.busy()
            || app.reviews.busy()
            || app.pipelines.busy()
            || app.hosted_settings.busy()
            || app.remote_branches.busy()
        {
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
            launch_directory: directory.into(),
            workspace: Workspace::discover(directory),
            projects: Projects::default(),
            in_projects: false,
            remote_project: None,
            submodules: BTreeSet::new(),
            status: Status::default(),
            directory: Directory::default(),
            rows: Vec::new(),
            cursor: 0,
            toggled: BTreeSet::new(),
            marks: BTreeSet::new(),
            preview: None,
            history: None,
            local_branch_count: None,
            remote_branches: RemoteBranches::default(),
            reviews: Reviews::default(),
            in_reviews: false,
            pipelines: Pipelines::default(),
            in_pipelines: false,
            hosted_settings: HostedSettings::default(),
            in_hosted_settings: false,
            picks: Picks::default(),
            preview_scroll: 0,
            preview_height: 1,
            hunk: 0,
            in_preview: false,
            stale: false,
            settings: Settings::default(),
            keymap: Keymap::default(),
            dialog: None,
            sync: None,
            message: String::new(),
            theme: Theme::new(),
        };
        app.refresh();
        app.pipelines.open(
            app.workspace
                .as_ref()
                .map(|workspace| workspace.root.as_path()),
        );
        app
    }

    fn select_project(&mut self, choice: ProjectChoice) {
        if self.sync.is_some() || self.reviews.applying() || self.pipelines.applying() {
            self.message = "Wait for the current operation before switching projects.".into();
            return;
        }
        let project = match choice {
            ProjectChoice::Local => {
                self.pipelines.open(
                    self.workspace
                        .as_ref()
                        .map(|workspace| workspace.root.as_path()),
                );
                None
            }
            ProjectChoice::Remote(project) => {
                if let Err(error) = self.pipelines.open_remote(&project, &self.launch_directory) {
                    self.message = format!("Could not select project: {error}");
                    return;
                }
                Some(Arc::new(project))
            }
        };
        self.reviews.select_remote(project.clone());
        self.remote_project = project;
        self.remote_branches = RemoteBranches::default();
        self.hosted_settings = HostedSettings::default();
        self.message.clear();
    }

    fn showing_remote_branches(&self) -> bool {
        self.remote_project.is_some()
            && !self.in_projects
            && !self.in_reviews
            && !self.in_pipelines
            && !self.in_hosted_settings
    }

    fn refresh(&mut self) {
        if let Some(workspace) = &self.workspace {
            match workspace
                .status()
                .and_then(|status| Ok((status, workspace.submodules()?)))
            {
                Ok((status, submodules)) => {
                    self.status = status;
                    self.submodules = submodules;
                    self.directory = Directory::default();
                    for path in self.status.paths.keys().chain(
                        self.submodules
                            .iter()
                            .filter(|path| !self.status.paths.contains_key(*path)),
                    ) {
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
        self.refresh_history();
    }

    fn refresh_history(&mut self) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        let mut branches = match workspace.branches() {
            Ok(branches) => branches,
            Err(error) => {
                self.local_branch_count = None;
                if let Some(history) = &mut self.history {
                    self.message = error.to_string();
                    history.branches.clear();
                    history.graph.clear();
                    history.cursor = 0;
                    history.loaded = None;
                }
                return;
            }
        };
        if !branches
            .iter()
            .any(|branch| branch.is_current(&self.status))
            && let Some(detached) = self.status.detached_branch()
        {
            branches.insert(0, detached);
        }
        self.local_branch_count = Some(branches.len());
        let Some(history) = &mut self.history else {
            return;
        };
        history.cursor = history
            .branches
            .get(history.cursor)
            .and_then(|selected| {
                branches.iter().position(|branch| {
                    branch.name == selected.name && branch.remote() == selected.remote()
                })
            })
            .or_else(|| {
                branches
                    .iter()
                    .position(|branch| branch.is_current(&self.status))
            })
            .unwrap_or(0);
        history.branches = branches;
        history.loaded = None;
    }

    fn open(&self, node: &Node) -> bool {
        !matches!(node, Node::Folder(_)) ^ self.toggled.contains(node)
    }

    fn rebuild(&mut self) {
        let focus = self.rows.get(self.cursor).map(|row| row.node.clone());
        let mut rows = Vec::new();
        if self.workspace.is_some() {
            let expandable = !self.status.paths.is_empty() || !self.submodules.is_empty();
            let open = expandable && self.open(&Node::Project);
            rows.push(Row {
                node: Node::Project,
                depth: 0,
                parent: None,
                expandable,
                open,
            });
            if open {
                self.directory.rows(self, &mut rows, Path::new(""), 0);
            }
        }
        self.rows = rows;
        self.cursor = focus
            .and_then(|node| self.rows.iter().position(|row| row.node == node))
            .unwrap_or_else(|| self.cursor.min(self.rows.len().saturating_sub(1)));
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

    /// Loads the focused branch or diff once queued input has been handled.
    fn sync_preview(&mut self) {
        if self.in_projects
            || self.in_reviews
            || self.in_pipelines
            || self.in_hosted_settings
            || self.remote_project.is_some()
        {
            return;
        }
        if let Some(history) = &mut self.history {
            if history.loaded != Some(history.cursor) {
                history.loaded = Some(history.cursor);
                history.scroll = 0;
                history.selected_commit = None;
                history.details = None;
                history.graph_width = 0;
                history.graph = match (&self.workspace, history.branches.get(history.cursor)) {
                    (Some(workspace), Some(branch)) => match workspace.commit_graph(branch) {
                        Ok(graph) => graph
                            .strip_suffix(b"\n")
                            .unwrap_or(&graph)
                            .split(|&byte| byte == b'\n')
                            .map(graph_line)
                            .collect(),
                        Err(error) => vec![GraphRow {
                            oid: None,
                            label: String::new(),
                            paragraph: Paragraph::new(format!("Could not load history: {error}"))
                                .wrap(Wrap { trim: false }),
                            start: 0,
                        }],
                    },
                    _ => Vec::new(),
                };
            }
            return;
        }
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

    fn open_commit(&mut self) {
        self.sync_preview();
        let (Some(history), Some(workspace)) = (&mut self.history, &self.workspace) else {
            return;
        };
        let Some(oid) = history
            .active_commit()
            .and_then(|index| history.graph[index].oid.as_deref())
        else {
            return;
        };
        let (text, patches) = workspace
            .commit_details(oid)
            .unwrap_or_else(|error| (format!("Could not load commit: {error}"), Vec::new()));
        history.graph_focused = true;
        history.details = Some(CommitDetails {
            text,
            diff: Preview::new(patches),
            scroll: 0,
            max_scroll: 0,
            search_match: None,
        });
    }

    fn scroll(&mut self, down: bool, amount: usize) {
        if let Some(history) = &mut self.history {
            if let Some(details) = &mut history.details {
                details.search_match = None;
                details.scroll = if down {
                    (details.scroll + amount).min(details.max_scroll)
                } else {
                    details.scroll.saturating_sub(amount)
                };
                return;
            }
            history.scroll = if down {
                (history.scroll + amount).min(history.graph_rows.saturating_sub(history.height))
            } else {
                history.scroll.saturating_sub(amount)
            };
            history.selected_commit = None;
            return;
        }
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
        if self.in_hosted_settings && self.dialog.is_none() {
            self.hosted_settings.paste(text);
            return;
        }
        if self.in_projects && self.dialog.is_none() {
            self.projects.paste(text);
            return;
        }
        if self.in_pipelines && self.dialog.is_none() {
            self.pipelines.paste(text);
            return;
        }
        if self.in_reviews && self.dialog.is_none() {
            self.reviews.paste(text);
            return;
        }
        match &mut self.dialog {
            Some(
                Dialog::Commit(_, message)
                | Dialog::CommitPreview(CommitDialog::TagMessage { input: message, .. }),
            ) => message.extend(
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
            Some(
                Dialog::BranchName { input, .. }
                | Dialog::CommitPreview(CommitDialog::Name { input, .. }),
            ) => {
                input.extend(text.trim().chars().filter(|ch| !ch.is_control()));
            }
            Some(Dialog::Keybinds(search)) => {
                search
                    .query
                    .extend(text.trim().chars().filter(|ch| !ch.is_control()));
                search.filter();
            }
            Some(Dialog::PanelSearch(search)) => search.paste(text),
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
            Ok(job) => self.sync = Some((action.label(), job)),
            Err(error) => self.message = format!("{} failed: {error}", action.label()),
        }
    }

    fn finish_sync(&mut self) -> bool {
        if !self.sync.as_ref().is_some_and(|(_, job)| job.is_finished()) {
            return false;
        }
        let (label, job) = self.sync.take().expect("finished Git operation");
        let result = job.join();
        let success = matches!(result, Ok(Ok(())));
        self.message = match result {
            Ok(Ok(())) => {
                if label == CommitAction::Checkout.label()
                    && let Some(history) = &mut self.history
                {
                    history.branches.clear();
                }
                format!("{label} complete")
            }
            Ok(Err(error))
                if matches!(label, "Cherry-pick" | "Revert")
                    && self.workspace.as_ref().is_some_and(|workspace| {
                        workspace
                            .pending_replay()
                            .is_ok_and(|replay| replay.is_some())
                    }) =>
            {
                format!(
                    "{label} stopped. Press a in the commit preview to continue or abort. {error}"
                )
            }
            Ok(Err(error)) => format!("{label} failed: {error}"),
            Err(_) => format!("{label} worker failed"),
        };
        self.finish_pick_job(success);
        self.refresh();
        true
    }

    fn finish_pick_job(&mut self, success: bool) {
        match self.picks.job.take() {
            Some(PickJob::Paste {
                applied,
                destination,
            }) => {
                let applied = applied.try_iter().count();
                self.picks.entries.drain(..applied);
                self.picks.pending = None;
                if success {
                    self.message = format!(
                        "Pasted {applied} pick(s) onto {}",
                        destination.display_name()
                    );
                } else {
                    let remaining = self.picks.entries.len();
                    if let (Some(workspace), Some(first)) =
                        (&self.workspace, self.picks.entries.first())
                        && let Ok(Some(replay)) = workspace.pending_replay()
                        && replay.kind == Replay::CherryPick
                        && replay.oid == first.commit.oid
                        && let Ok(head) = workspace.commit_head()
                        && head.reference.as_deref() == Some(destination.reference())
                    {
                        self.picks.pending = Some(PendingPick {
                            head,
                            oid: replay.oid,
                        });
                        self.message = format!(
                            "Applied {applied}; {remaining} still queued. Press a in the commit preview to continue or abort. {}",
                            self.message
                        );
                    } else {
                        self.message = format!(
                            "Applied {applied}; {remaining} still queued. {}",
                            self.message
                        );
                    }
                }
            }
            Some(PickJob::Recovery { oid, abort }) if success => {
                self.picks.pending = None;
                if !abort
                    && let Some(index) = self
                        .picks
                        .entries
                        .iter()
                        .position(|pick| pick.commit.oid == oid)
                {
                    self.picks.remove(index);
                }
            }
            _ => (),
        }
        self.picks.clamp_cursor();
        if self.picks.entries.is_empty()
            && let Some(history) = &mut self.history
        {
            history.picks_focused = false;
        }
    }

    fn paste_picks_dialog(&mut self) {
        let result = (|| -> io::Result<CommitConfirmation> {
            if self.picks.entries.is_empty() {
                return Err(io::Error::other(
                    "No commits queued. Press Ctrl+C or y in the commit preview to pick one.",
                ));
            }
            let (Some(workspace), Some(history)) = (&self.workspace, &self.history) else {
                return Err(io::Error::other("No Git checkout."));
            };
            let branch = history
                .branches
                .get(history.cursor)
                .filter(|branch| branch.local())
                .ok_or_else(|| io::Error::other("Select a local destination branch."))?;
            Ok(CommitConfirmation::PastePicks {
                destination: branch.clone(),
                tip: workspace.pick_destination_tip(branch)?,
                from: workspace.commit_head()?,
                count: self.picks.entries.len(),
            })
        })();
        match result {
            Ok(operation) => {
                self.dialog = Some(Dialog::CommitPreview(CommitDialog::confirm(operation)))
            }
            Err(error) => self.message = error.to_string(),
        }
    }

    fn add_pick(&mut self, oid: String, mainline: Option<usize>, subject: String) {
        self.picks.entries.push(Pick {
            commit: CherryPick { oid, mainline },
            subject,
        });
        self.message = format!(
            "Queued {} pick(s). Select a branch and press Ctrl+V to paste.",
            self.picks.entries.len()
        );
    }

    fn preview_command(&mut self, ch: char) -> io::Result<Option<CommitDialog>> {
        self.sync_preview();
        let Some(workspace) = &self.workspace else {
            return Err(io::Error::other("No Git checkout."));
        };
        if ch == 'a' {
            let replay = workspace
                .pending_replay()?
                .ok_or_else(|| io::Error::other("No cherry-pick or revert in progress."))?;
            return Ok(Some(CommitDialog::Recovery {
                head: workspace.commit_head()?,
                replay,
            }));
        }
        let oid = self
            .history
            .as_ref()
            .and_then(|history| {
                history
                    .active_commit()
                    .and_then(|index| history.graph[index].oid.as_deref())
            })
            .ok_or_else(|| io::Error::other("Select a commit first."))?;
        let dialog = match ch {
            'Y' => {
                desktop::copy_text(oid)?;
                self.message = format!("Copied {oid}");
                return Ok(None);
            }
            'c' | 'y' => {
                if let Some(index) = self
                    .picks
                    .entries
                    .iter()
                    .position(|pick| pick.commit.oid == oid)
                {
                    self.picks.remove(index);
                    self.message = format!("Unpicked {oid}");
                    return Ok(None);
                }
                let oid = oid.to_owned();
                let (subject, parents) = workspace.pick_info(&oid)?;
                if parents.len() > 1 {
                    CommitDialog::Pick(
                        CommitChoice::Mainline {
                            action: MainlineAction::Queue(subject),
                            oid,
                            parents,
                        },
                        0,
                    )
                } else {
                    self.add_pick(oid, None, subject);
                    return Ok(None);
                }
            }
            'C' | 'v' => {
                let replay = if ch == 'C' {
                    Replay::CherryPick
                } else {
                    Replay::Revert
                };
                let head = workspace.commit_head()?;
                let parents = workspace.commit_parents(oid)?;
                if parents.len() > 1 {
                    CommitDialog::Pick(
                        CommitChoice::Mainline {
                            action: MainlineAction::Replay(replay, head),
                            oid: oid.into(),
                            parents,
                        },
                        0,
                    )
                } else {
                    CommitDialog::confirm(CommitConfirmation::Action {
                        action: CommitAction::Replay(replay, None),
                        head,
                        oid: oid.into(),
                        parent: None,
                    })
                }
            }
            's' => CommitDialog::confirm(CommitConfirmation::Action {
                action: CommitAction::Checkout,
                head: workspace.commit_head()?,
                oid: oid.into(),
                parent: None,
            }),
            'R' => CommitDialog::Reset {
                oid: oid.into(),
                head: workspace.commit_head()?,
            },
            'n' => CommitDialog::Name {
                oid: oid.into(),
                kind: CommitName::Branch,
                input: String::new(),
            },
            't' => CommitDialog::TagType(oid.into()),
            'd' => {
                let tags = workspace.commit_tags(oid)?;
                if tags.is_empty() {
                    return Err(io::Error::other("No local tags point to this commit."));
                }
                CommitDialog::Pick(
                    CommitChoice::DeleteTag {
                        oid: oid.into(),
                        tags,
                    },
                    0,
                )
            }
            _ => return Ok(None),
        };
        Ok(Some(dialog))
    }

    fn confirm_commit(&mut self, operation: &CommitConfirmation) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        let (label, result) = match operation {
            CommitConfirmation::Action {
                action, head, oid, ..
            } => (
                action.label(),
                workspace.start_commit_action(*action, oid, head),
            ),
            CommitConfirmation::Recovery {
                head,
                replay,
                abort,
            } => (
                if *abort { "Abort" } else { "Continue" },
                workspace.start_replay_recovery(replay, head, *abort),
            ),
            CommitConfirmation::DeleteTag { oid, tag } => {
                match workspace.delete_commit_tag(oid, tag) {
                    Ok(()) => {
                        self.message =
                            format!("Deleted tag {}", workspace::label(tag.as_encoded_bytes()));
                        self.refresh_commit_refs(oid);
                    }
                    Err(error) => self.message = error.to_string(),
                }
                return;
            }
            CommitConfirmation::PastePicks {
                destination,
                tip,
                from,
                ..
            } => {
                let picks = self
                    .picks
                    .entries
                    .iter()
                    .map(|pick| pick.commit.clone())
                    .collect();
                match workspace.start_paste_picks(destination, tip, from, picks) {
                    Ok((job, applied)) => {
                        self.picks.job = Some(PickJob::Paste {
                            applied,
                            destination: destination.clone(),
                        });
                        self.sync = Some(("Paste picks", job));
                    }
                    Err(error) => self.message = format!("Paste picks failed: {error}"),
                }
                return;
            }
        };
        match result {
            Ok(job) => {
                if let CommitConfirmation::Recovery {
                    head,
                    replay,
                    abort,
                } = operation
                    && replay.kind == Replay::CherryPick
                    && self
                        .picks
                        .pending
                        .as_ref()
                        .is_some_and(|pick| pick.oid == replay.oid && pick.head == *head)
                {
                    self.picks.job = Some(PickJob::Recovery {
                        oid: replay.oid.clone(),
                        abort: *abort,
                    });
                }
                self.sync = Some((label, job));
            }
            Err(error) => self.message = format!("{label} failed: {error}"),
        }
    }

    fn refresh_commit_refs(&mut self, oid: &str) {
        let reopen = self
            .history
            .as_ref()
            .is_some_and(|history| history.details.is_some());
        self.refresh();
        self.sync_preview();
        if let Some(history) = &mut self.history {
            history.selected_commit = history
                .graph
                .iter()
                .position(|row| row.oid.as_deref() == Some(oid));
            if reopen && history.selected_commit.is_some() {
                self.open_commit();
            }
        }
    }

    fn commit_dialog_key(&mut self, dialog: CommitDialog, key: KeyEvent) -> Option<Dialog> {
        let press = key.kind == KeyEventKind::Press && key.modifiers.is_empty();
        let enter = press && key.code == KeyCode::Enter;
        let dialog = match dialog {
            CommitDialog::Confirm { operation, visible } if enter => {
                if !visible.get() {
                    self.message = "Show the full confirmation before continuing (resize the terminal if needed).".into();
                    CommitDialog::Confirm { operation, visible }
                } else {
                    self.confirm_commit(&operation);
                    return None;
                }
            }
            CommitDialog::Pick(choice, cursor) if enter => {
                let operation = match choice {
                    CommitChoice::Mainline {
                        action,
                        oid,
                        mut parents,
                    } => match action {
                        MainlineAction::Replay(replay, head) => CommitConfirmation::Action {
                            action: CommitAction::Replay(replay, Some(cursor + 1)),
                            head,
                            oid,
                            parent: Some(parents.swap_remove(cursor)),
                        },
                        MainlineAction::Queue(subject) => {
                            self.add_pick(oid, Some(cursor + 1), subject);
                            return None;
                        }
                    },
                    CommitChoice::DeleteTag { oid, mut tags } => CommitConfirmation::DeleteTag {
                        oid,
                        tag: tags.swap_remove(cursor),
                    },
                };
                CommitDialog::confirm(operation)
            }
            CommitDialog::Pick(choice, cursor) => {
                let cursor = match key.code {
                    KeyCode::Char('j') | KeyCode::Down => (cursor + 1).min(choice.len() - 1),
                    KeyCode::Char('k') | KeyCode::Up => cursor.saturating_sub(1),
                    _ => cursor,
                };
                CommitDialog::Pick(choice, cursor)
            }
            CommitDialog::TagType(oid) if enter || (press && key.code == KeyCode::Char('a')) => {
                CommitDialog::Name {
                    oid,
                    kind: CommitName::Tag { annotated: !enter },
                    input: String::new(),
                }
            }
            CommitDialog::Reset { oid, head }
                if enter || (press && key.code == KeyCode::Char('m')) =>
            {
                CommitDialog::confirm(CommitConfirmation::Action {
                    action: CommitAction::Reset { mixed: !enter },
                    head,
                    oid,
                    parent: None,
                })
            }
            CommitDialog::Recovery { head, replay }
                if enter || (press && key.code == KeyCode::Char('a')) =>
            {
                CommitDialog::confirm(CommitConfirmation::Recovery {
                    head,
                    replay,
                    abort: !enter,
                })
            }
            CommitDialog::Name {
                oid,
                kind,
                mut input,
            } => {
                if enter && !input.is_empty() {
                    let workspace = self.workspace.as_ref()?;
                    let result = match kind {
                        CommitName::Branch => workspace.create_branch_at_commit(&oid, &input),
                        CommitName::Tag { annotated: false } => {
                            workspace.create_commit_tag(&oid, &input, None)
                        }
                        CommitName::Tag { annotated: true } => {
                            return Some(Dialog::CommitPreview(CommitDialog::TagMessage {
                                oid,
                                tag: input,
                                input: String::new(),
                            }));
                        }
                    };
                    match result {
                        Ok(()) => {
                            self.message =
                                format!("Created {}", workspace::label(input.as_bytes()));
                            self.refresh_commit_refs(&oid);
                            return None;
                        }
                        Err(error) => self.message = error.to_string(),
                    }
                } else {
                    edit_commit_input(&mut input, key, false);
                }
                CommitDialog::Name { oid, kind, input }
            }
            CommitDialog::TagMessage {
                oid,
                tag,
                mut input,
            } => {
                if enter && !input.trim().is_empty() {
                    match self
                        .workspace
                        .as_ref()?
                        .create_commit_tag(&oid, &tag, Some(&input))
                    {
                        Ok(()) => {
                            self.message =
                                format!("Created tag {}", workspace::label(tag.as_bytes()));
                            self.refresh_commit_refs(&oid);
                            return None;
                        }
                        Err(error) => self.message = error.to_string(),
                    }
                } else {
                    edit_commit_input(&mut input, key, true);
                }
                CommitDialog::TagMessage { oid, tag, input }
            }
            dialog => dialog,
        };
        Some(Dialog::CommitPreview(dialog))
    }

    fn repo_menu(&mut self, ch: char) {
        let Some(workspace) = &self.workspace else {
            self.message = "No Git checkout.".into();
            return;
        };
        self.dialog = match ch {
            'b' => match workspace.branches() {
                Ok(branches) => Some(Dialog::Branch(Picker::new(branches))),
                Err(error) => {
                    self.message = error.to_string();
                    None
                }
            },
            'f' => Some(Dialog::SyncOptions(SyncAction::Fetch)),
            'p' => Some(Dialog::SyncOptions(SyncAction::Pull)),
            'P' => Some(Dialog::SyncOptions(SyncAction::Push)),
            _ => return,
        };
    }

    fn branch_command(&mut self, ch: char) {
        if matches!(ch, 'b' | 'f' | 'p' | 'P') {
            self.repo_menu(ch);
            return;
        }
        let (Some(workspace), Some(history)) = (&self.workspace, &mut self.history) else {
            self.message = "No Git checkout.".into();
            return;
        };
        let Some(branch) = history.branches.get(history.cursor) else {
            self.message = "Select a branch first.".into();
            return;
        };
        if matches!(ch, 'r' | 'd' | 'u') && !branch.local() {
            self.message = "Select a local branch.".into();
            return;
        }
        self.dialog = match ch {
            's' => {
                if branch.local() || branch.remote() {
                    self.message = match workspace.switch(branch) {
                        Ok(()) => {
                            history.branches.clear();
                            "Switched branch".into()
                        }
                        Err(error) => error.to_string(),
                    };
                    self.refresh();
                } else {
                    self.message = "Select a local or remote-tracking branch.".into();
                }
                None
            }
            'n' | 'r' => Some(Dialog::BranchName {
                source: branch.clone(),
                rename: ch == 'r',
                input: String::new(),
            }),
            'd' => Some(Dialog::BranchConfirm(BranchOperation::Delete(
                branch.clone(),
            ))),
            'u' => {
                let mut picker = Picker::new(
                    history
                        .branches
                        .iter()
                        .filter(|candidate| {
                            (candidate.local() || candidate.remote())
                                && candidate.reference() != branch.reference()
                        })
                        .cloned()
                        .collect(),
                );
                picker.upstream_for = Some(branch.clone());
                Some(Dialog::Branch(picker))
            }
            'm' | 'R' => match workspace.current_branch_ref() {
                Ok(current)
                    if current == branch.reference() || !branch.local() && !branch.remote() =>
                {
                    self.message = "Select another local or remote-tracking branch.".into();
                    None
                }
                Ok(current) => Some(Dialog::BranchConfirm(BranchOperation::Integrate {
                    selected: branch.clone(),
                    current,
                    rebase: ch == 'R',
                })),
                Err(error) => {
                    self.message = error.to_string();
                    None
                }
            },
            _ => None,
        };
    }

    fn sync_menu_options(&self, action: SyncAction) -> &'static [SyncOption] {
        if self.history.is_some() && matches!(action, SyncAction::Push) {
            BRANCH_PUSH_OPTIONS
        } else {
            sync_options(action)
        }
    }

    fn confirm_branch(&mut self, operation: &BranchOperation) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        let label = operation.label();
        let result = match operation {
            BranchOperation::Delete(branch) => {
                self.message = match workspace.delete_branch(branch) {
                    Ok(()) => format!("Deleted {}", branch.display_name()),
                    Err(error) => error.to_string(),
                };
                self.refresh();
                return;
            }
            BranchOperation::Integrate {
                selected,
                current,
                rebase,
            } => workspace.integrate_branch(selected, current, *rebase),
            BranchOperation::Sync(action, target, option) => {
                workspace.start_branch_sync(*action, target, option.args)
            }
        };
        match result {
            Ok(job) => self.sync = Some((label, job)),
            Err(error) => self.message = format!("{label} failed: {error}"),
        }
    }

    fn prefix(&self) -> char {
        self.keymap.prefix(self.settings.prefix)
    }

    fn keybind_search(&self) -> Dialog {
        Dialog::Keybinds(KeybindSearch::new(&self.keymap, self.settings.prefix))
    }

    fn editing_text(&self) -> bool {
        match &self.dialog {
            Some(Dialog::Branch(_) | Dialog::BranchName { .. } | Dialog::Commit(..)
                | Dialog::Keybinds(_) | Dialog::PanelSearch(_)
                | Dialog::CommitPreview(CommitDialog::Name { .. } | CommitDialog::TagMessage { .. })) => true,
            Some(_) => false,
            None => (self.in_projects && self.projects.modal())
                || (self.in_pipelines && self.pipelines.editing_text())
                || (self.in_reviews && self.reviews.editing_text())
                || (self.in_hosted_settings && self.hosted_settings.editing()),
        }
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        if self.in_hosted_settings && self.hosted_settings.terminal_editing() {
            self.hosted_settings.key(key);
            return false;
        }
        let which_key = matches!(self.dialog, Some(Dialog::WhichKey));
        let main_screen = self.dialog.is_none()
            && !(self.in_hosted_settings && self.hosted_settings.captures_keys()
                || self.in_projects && self.projects.modal()
                || self.in_pipelines && self.pipelines.modal()
                || self.in_reviews && self.reviews.modal());
        if (main_screen || which_key)
            && key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char(self.prefix())
        {
            if key.kind == KeyEventKind::Press {
                self.dialog = Some(Dialog::WhichKey);
            }
            return false;
        }
        let key = if self.editing_text() {
            key
        } else {
            let map = if which_key { &self.keymap.after_prefix } else { &self.keymap.direct };
            let Some(key) = map.remap(key) else {
                return false;
            };
            key
        };
        // A held search confirmation must not activate the underlying row.
        if key.code == KeyCode::Enter && key.kind != KeyEventKind::Press {
            return false;
        }
        if self.in_hosted_settings && self.dialog.is_none() && self.hosted_settings.captures_keys()
        {
            self.hosted_settings.key(key);
            return false;
        }
        if self.in_projects && self.dialog.is_none() && self.projects.modal() {
            self.projects
                .key(key, &self.launch_directory, self.workspace.is_some());
            return false;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if self.dialog.is_none()
                && self
                    .history
                    .as_ref()
                    .is_some_and(|history| history.graph_focused)
            {
                if self.sync.is_none() && key.kind == KeyEventKind::Press {
                    match self.preview_command('y') {
                        Ok(dialog) => self.dialog = dialog.map(Dialog::CommitPreview),
                        Err(error) => self.message = error.to_string(),
                    }
                }
                return false;
            }
            return self.sync.is_none()
                && !self.projects.cloning()
                && !self.reviews.applying()
                && !self.pipelines.applying();
        }
        if self.in_pipelines && self.dialog.is_none() && self.pipelines.modal() {
            self.pipelines.key(key);
            return false;
        }
        if self.in_reviews && self.dialog.is_none() && self.reviews.modal() {
            self.reviews.key(key, self.sync.is_some());
            return false;
        }
        if let Some(dialog) = self.dialog.take() {
            self.dialog = self.dialog_key(dialog, key);
            return false;
        }
        if key.code == KeyCode::Char('/')
            && key.kind == KeyEventKind::Press
            && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
            if !(self.in_reviews && self.reviews.applying()
                || self.in_pipelines && self.pipelines.applying())
            {
                self.sync_preview();
                self.dialog = Some(Dialog::PanelSearch(PanelSearch::default()));
            }
            return false;
        }
        if key.code == KeyCode::Char('q')
            && key.modifiers.is_empty()
            && (self.projects.cloning() || self.reviews.applying() || self.pipelines.applying())
        {
            return false;
        }
        if key.code == KeyCode::Char('5')
            && key.modifiers.is_empty()
            && !self.pipelines.supports_gitlab_tabs()
        {
            return false;
        }
        let tab = key.modifiers.is_empty() && matches!(key.code, KeyCode::Char('0'..='5'));
        if self.in_hosted_settings && (!tab || key.code == KeyCode::Char('5')) {
            match key.code {
                KeyCode::Char('q') if key.modifiers.is_empty() => return self.sync.is_none(),
                KeyCode::Char('?') if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                    self.dialog = Some(self.keybind_search());
                }
                _ => self.hosted_settings.key(key),
            }
            return false;
        }
        if self.in_projects && !tab {
            match key.code {
                KeyCode::Char('q') if key.modifiers.is_empty() => return self.sync.is_none(),
                KeyCode::Char('?') if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                    self.dialog = Some(self.keybind_search());
                }
                _ => {
                    if let Some(choice) =
                        self.projects
                            .key(key, &self.launch_directory, self.workspace.is_some())
                    {
                        self.select_project(choice);
                    }
                }
            }
            return false;
        }
        if self.in_reviews && (!tab || key.code == KeyCode::Char('3')) {
            if key.code == KeyCode::Char('q') && key.modifiers.is_empty() {
                return self.sync.is_none();
            }
            self.reviews.key(key, self.sync.is_some());
            return false;
        }
        if self.in_pipelines && (!tab || key.code == KeyCode::Char('4')) {
            match key.code {
                KeyCode::Char('q') if key.modifiers.is_empty() => return self.sync.is_none(),
                KeyCode::Char('?') if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                    self.dialog = Some(self.keybind_search());
                }
                _ => self.pipelines.key(key),
            }
            return false;
        }
        if self.showing_remote_branches() && !tab {
            match key.code {
                KeyCode::Char('q') if key.modifiers.is_empty() => return self.sync.is_none(),
                KeyCode::Char('?') if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                    self.dialog = Some(self.keybind_search());
                }
                _ => self.remote_branches.key(key),
            }
            return false;
        }
        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('v')
            && self
                .history
                .as_ref()
                .is_some_and(|history| !history.graph_focused)
        {
            if key.kind == KeyEventKind::Press && self.sync.is_none() {
                self.paste_picks_dialog();
            }
            return false;
        }
        if key.modifiers == KeyModifiers::CONTROL
            && let KeyCode::Char(ch @ ('d' | 'u')) = key.code
        {
            let height = self
                .history
                .as_ref()
                .map_or(self.preview_height, |h| h.height);
            self.scroll(ch == 'd', (height / 2).max(1));
            return false;
        }
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return false;
        }
        if tab {
            if self.remote_project.is_some() && key.code == KeyCode::Char('1') {
                self.message = if self.workspace.is_some() {
                    "This tab needs a local checkout. Select Local checkout in Projects (0)."
                } else {
                    "This tab needs a local checkout. Clone the project and open Omagit there."
                }
                .into();
                return false;
            }
            if self.in_projects {
                self.message.clear();
            }
            self.in_projects = key.code == KeyCode::Char('0');
            self.in_hosted_settings = key.code == KeyCode::Char('5');
            match key.code {
                KeyCode::Char('0') => {
                    self.history = None;
                    self.in_reviews = false;
                    self.in_pipelines = false;
                    self.message.clear();
                    self.projects.open();
                    return false;
                }
                KeyCode::Char('1') => {
                    self.in_reviews = false;
                    self.in_pipelines = false;
                    self.history = None;
                    return false;
                }
                KeyCode::Char('2') => {
                    self.in_reviews = false;
                    self.in_pipelines = false;
                    if self.remote_project.is_some() {
                        self.message.clear();
                    } else if self.history.is_none() {
                        self.history = Some(History::default());
                        self.refresh_history();
                    }
                    return false;
                }
                KeyCode::Char('3') => {
                    self.history = None;
                    self.in_pipelines = false;
                    self.in_reviews = true;
                    self.message.clear();
                    self.reviews.open(
                        self.workspace
                            .as_ref()
                            .map(|workspace| workspace.root.as_path()),
                    );
                    return false;
                }
                KeyCode::Char('4') => {
                    self.history = None;
                    self.in_reviews = false;
                    self.in_pipelines = true;
                    self.message.clear();
                    return false;
                }
                KeyCode::Char('5') => {
                    self.history = None;
                    self.in_reviews = false;
                    self.in_pipelines = false;
                    self.message.clear();
                    self.hosted_settings.open(
                        self.workspace
                            .as_ref()
                            .map(|workspace| workspace.root.clone()),
                        self.remote_project.as_deref().cloned(),
                    );
                    return false;
                }
                _ => (),
            }
        }
        if let Some(history) = &mut self.history {
            if history.picks_focused {
                match key.code {
                    KeyCode::Char('q') => return self.sync.is_none(),
                    KeyCode::Tab | KeyCode::Esc | KeyCode::Left => history.picks_focused = false,
                    KeyCode::BackTab | KeyCode::Right => {
                        history.picks_focused = false;
                        history.graph_focused = true;
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        self.picks.cursor =
                            (self.picks.cursor + 1).min(self.picks.entries.len().saturating_sub(1));
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.picks.cursor = self.picks.cursor.saturating_sub(1)
                    }
                    KeyCode::Char('d') | KeyCode::Delete
                        if key.kind == KeyEventKind::Press
                            && self.sync.is_none()
                            && !self.picks.entries.is_empty() =>
                    {
                        self.picks.remove(self.picks.cursor);
                        if self.picks.entries.is_empty() {
                            history.picks_focused = false;
                        }
                    }
                    KeyCode::Char('p')
                        if key.kind == KeyEventKind::Press && self.sync.is_none() =>
                    {
                        self.paste_picks_dialog()
                    }
                    _ => (),
                }
                return false;
            }
            match key.code {
                KeyCode::Char('q') => return self.sync.is_none(),
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                    if history.details.take().is_none() {
                        history.graph_focused = false;
                        history.selected_commit = None;
                    }
                }
                KeyCode::Enter | KeyCode::Right
                    if !history.graph_focused && history.details.is_none() =>
                {
                    history.graph_focused = true;
                }
                KeyCode::Tab if history.details.is_none() => {
                    history.picks_focused = history.graph_focused && !self.picks.entries.is_empty();
                    history.graph_focused = !history.graph_focused;
                    history.selected_commit = None;
                }
                KeyCode::BackTab if history.details.is_none() => {
                    history.picks_focused =
                        !history.graph_focused && !self.picks.entries.is_empty();
                    history.graph_focused = false;
                    history.selected_commit = None;
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press && history.details.is_none() => {
                    self.open_commit();
                }
                KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up
                    if history.details.is_some() || history.graph_focused =>
                {
                    let down = matches!(key.code, KeyCode::Char('j') | KeyCode::Down);
                    if history.details.is_some() {
                        self.scroll(down, 1);
                    } else {
                        history.move_commit(down);
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    history.cursor =
                        (history.cursor + 1).min(history.branches.len().saturating_sub(1));
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    history.cursor = history.cursor.saturating_sub(1);
                }
                KeyCode::Char(
                    ch @ ('c' | 'C' | 'v' | 's' | 'n' | 't' | 'd' | 'y' | 'Y' | 'a' | 'R'),
                ) if key.kind == KeyEventKind::Press
                    && self.sync.is_none()
                    && history.graph_focused =>
                {
                    match self.preview_command(ch) {
                        Ok(dialog) => self.dialog = dialog.map(Dialog::CommitPreview),
                        Err(error) => self.message = error.to_string(),
                    }
                }
                KeyCode::Char(
                    ch @ ('b' | 's' | 'n' | 'r' | 'd' | 'u' | 'f' | 'p' | 'P' | 'm' | 'R'),
                ) if key.kind == KeyEventKind::Press
                    && self.sync.is_none()
                    && !history.graph_focused
                    && history.details.is_none() =>
                {
                    if ch == 'p' && !self.picks.entries.is_empty() {
                        self.paste_picks_dialog();
                    } else {
                        self.branch_command(ch);
                    }
                }
                KeyCode::PageDown | KeyCode::PageUp => {
                    let height = history.height;
                    self.scroll(key.code == KeyCode::PageDown, height);
                }
                _ => (),
            }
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
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => {
                if let Some(row) = focused {
                    match &row.node {
                        Node::File(_) => self.enter_preview(),
                        _ if row.open => self.cursor += 1,
                        _ if row.expandable => self.flip(row.node.clone()),
                        _ => self.message = "No changes under this row.".into(),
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
            KeyCode::Char(ch @ ('b' | 'f' | 'p' | 'P'))
                if key.kind == KeyEventKind::Press && self.sync.is_none() =>
            {
                self.repo_menu(ch);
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
            KeyCode::Char('y')
                if self.history.is_none()
                    && self.remote_project.is_none()
                    && !self.in_projects
                    && !self.in_reviews
                    && !self.in_pipelines
                    && !self.in_hosted_settings =>
            {
                if let (Some(row), Some(workspace)) = (self.rows.get(self.cursor), &self.workspace)
                {
                    let path = match &row.node {
                        Node::File(path) | Node::Folder(path) => workspace.root.join(path),
                        Node::Project => workspace.root.clone(),
                    };
                    self.message = match desktop::copy_path(&path) {
                        Ok(()) => format!("Copied {}", path_label(&path)),
                        Err(error) => error.to_string(),
                    };
                }
            }
            KeyCode::Char('r') => {
                self.message.clear();
                if self.in_projects {
                    self.projects.key(
                        KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE),
                        &self.launch_directory,
                        self.workspace.is_some(),
                    );
                } else if self.in_reviews {
                    self.reviews.refresh();
                } else if self.in_pipelines {
                    self.pipelines
                        .key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
                } else if self.in_hosted_settings {
                    self.hosted_settings.refresh();
                } else if self.showing_remote_branches() {
                    self.remote_branches.refresh();
                } else {
                    self.refresh();
                }
            }
            KeyCode::Char('p')
                if self.sync.is_none()
                    && self.workspace.is_some()
                    && self.history.as_ref().is_some_and(|history| {
                        !history.graph_focused && !history.picks_focused
                    }) =>
            {
                return Some(Dialog::SyncOptions(SyncAction::Pull));
            }
            KeyCode::Char('?') => {
                return Some(self.keybind_search());
            }
            _ => (),
        }
        None
    }

    fn dialog_key(&mut self, mut dialog: Dialog, key: KeyEvent) -> Option<Dialog> {
        if key.code == KeyCode::Esc {
            return None;
        }
        if let Dialog::CommitPreview(dialog) = dialog {
            return self.commit_dialog_key(dialog, key);
        }
        if let Dialog::PanelSearch(search) = dialog {
            return search.key(self, key);
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut dialog {
            Dialog::CommitPreview(_) | Dialog::PanelSearch(_) => unreachable!("handled above"),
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
                let Some(option) = self
                    .sync_menu_options(*action)
                    .iter()
                    .find(|option| option.key == key.code)
                else {
                    return Some(dialog);
                };
                if self.history.is_some() && !matches!(action, SyncAction::Fetch) {
                    match self.workspace.as_ref()?.branch_sync_target(*action) {
                        Ok(target) => {
                            return Some(Dialog::BranchConfirm(BranchOperation::Sync(
                                *action, target, option,
                            )));
                        }
                        Err(error) => {
                            self.message = error.to_string();
                            return None;
                        }
                    }
                }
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
            Dialog::BranchConfirm(operation)
                if key.code == KeyCode::Enter
                    && key.kind == KeyEventKind::Press
                    && key.modifiers.is_empty() =>
            {
                self.confirm_branch(operation);
                return None;
            }
            Dialog::BranchConfirm(_) => (),
            Dialog::BranchName {
                source,
                rename,
                input,
            } => match key.code {
                KeyCode::Enter if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                    let workspace = self.workspace.as_ref()?;
                    let result = if *rename {
                        workspace.rename_branch(source, input)
                    } else {
                        workspace.create_branch_from(source, input)
                    };
                    match result {
                        Ok(()) => {
                            self.message = format!(
                                "{} {}",
                                if *rename { "Renamed to" } else { "Created" },
                                workspace::label(input.as_bytes())
                            );
                            self.refresh();
                            return None;
                        }
                        Err(error) => self.message = error.to_string(),
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(ch)
                    if key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                        && !ch.is_control() =>
                {
                    input.push(ch)
                }
                _ => (),
            },
            Dialog::Branch(picker) => match key.code {
                KeyCode::Delete if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                    if let Some(branch) = &picker.upstream_for {
                        match self.workspace.as_ref()?.branch_upstream(branch, None) {
                            Ok(()) => {
                                self.message =
                                    format!("Unset upstream for {}", branch.display_name());
                                self.refresh();
                                return None;
                            }
                            Err(error) => self.message = error.to_string(),
                        }
                    }
                }
                KeyCode::Down | KeyCode::Char('n') if control || key.code == KeyCode::Down => {
                    picker.cursor = (picker.cursor + 1).min(picker.len().saturating_sub(1));
                }
                KeyCode::Up | KeyCode::Char('p') if control || key.code == KeyCode::Up => {
                    picker.cursor = picker.cursor.saturating_sub(1);
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    let workspace = self.workspace.as_ref()?;
                    let result = if let Some(&index) = picker.matches.get(picker.cursor) {
                        let selected = &picker.branches[index];
                        if let Some(branch) = &picker.upstream_for {
                            workspace.branch_upstream(branch, Some(selected))
                        } else {
                            workspace.switch(selected)
                        }
                    } else if picker.create {
                        workspace.create_branch(&picker.query)
                    } else {
                        return Some(dialog);
                    };
                    match result {
                        Ok(()) => {
                            self.message = if let Some(branch) = &picker.upstream_for {
                                format!("Set upstream for {}", branch.display_name())
                            } else {
                                if let Some(history) = &mut self.history {
                                    history.branches.clear();
                                }
                                "Switched branch".into()
                            };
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
        let local = self.remote_project.is_none();
        let remote_branches = self.showing_remote_branches();
        let review_tab = match self.remote_project.as_deref().map(Project::ci_kind) {
            Some(ForgeKind::Github) => " 3 PRs ",
            Some(ForgeKind::Gitlab) => " 3 MRs ",
            None => " 3 Reviews ",
        };
        let has_checkout = self.workspace.is_some();
        let changes = (local && has_checkout).then(|| {
            self.status.paths.len()
                + self
                    .submodules
                    .iter()
                    .filter(|path| !self.status.paths.contains_key(*path))
                    .count()
        });
        let branches = if local {
            self.local_branch_count
        } else {
            self.remote_branches.branch_count()
        };
        let tabs = [
            (
                " 0 Projects ",
                Some(self.projects.project_count() + usize::from(has_checkout)),
                self.in_projects,
                true,
            ),
            (
                " 1 Changes ",
                changes,
                !self.in_projects
                    && !self.in_reviews
                    && !self.in_pipelines
                    && !self.in_hosted_settings
                    && self.history.is_none()
                    && !remote_branches,
                local,
            ),
            (
                " 2 Branches ",
                branches,
                self.history.is_some() || remote_branches,
                true,
            ),
            (
                review_tab,
                self.reviews.request_count(),
                self.in_reviews,
                true,
            ),
            (
                self.pipelines.tab_title(),
                self.pipelines.run_count(),
                self.in_pipelines,
                true,
            ),
            (" 5 Settings ", None, self.in_hosted_settings, true),
        ];
        let visible_tab_count = tabs.len() - usize::from(!self.pipelines.supports_gitlab_tabs());
        let brand = " Omagit ";
        let find = match self.keymap.direct.caption("/") {
            Cow::Borrowed(_) => Cow::Borrowed(" / Find "),
            Cow::Owned(keys) if keys.is_empty() => Cow::Borrowed(""),
            Cow::Owned(keys) => Cow::Owned(format!(" {keys} Find ")),
        };
        let tab_keys = ["0", "1", "2", "3", "4", "5"].map(|key| self.keymap.direct.caption(key));
        let tab_labels: [_; 6] = std::array::from_fn(|index| {
            let title = tabs[index].0.trim_end();
            match &tab_keys[index] {
                Cow::Borrowed(_) => Cow::Borrowed(title),
                Cow::Owned(keys) => {
                    let name = &title[2..]; // Keep the space after the default digit.
                    if keys.is_empty() {
                        Cow::Borrowed(name)
                    } else {
                        Cow::Owned(format!(" {keys}{name}"))
                    }
                }
            }
        });
        let tabs = &tabs[..visible_tab_count];
        let outer = palette
            .block(Borders::ALL)
            .style(base)
            .border_style(border);
        let title_width = outer.inner(area).width;
        let width = usize::from(title_width);
        let labels_width = tab_labels[..visible_tab_count].iter().map(|label| label.width()).sum::<usize>();
        let counts_width = tabs
            .iter()
            .filter_map(|tab| tab.1)
            .map(|n| 4 + n.checked_ilog10().unwrap_or(0) as usize)
            .sum::<usize>();
        let show_brand = brand.trim_end().len() + labels_width + counts_width <= width;
        let show_counts = labels_width + counts_width <= width;
        let title = Line::from(
            show_brand
                .then(|| Span::styled(brand.trim_end(), base.fg(palette.accent)))
                .into_iter()
                .chain(
                    tabs.iter()
                        .copied()
                        .enumerate()
                        .map(|(index, (_, count, selected, enabled))| {
                            let style = if !enabled {
                                border.add_modifier(Modifier::CROSSED_OUT)
                            } else if selected {
                                base.fg(palette.background).bg(palette.accent)
                            } else {
                                border
                            };
                            if labels_width > width && !selected && !tab_keys[index].is_empty() {
                                Span::styled(format!(" {}", tab_keys[index]), style)
                            } else if let Some(n) = count.filter(|_| show_counts) {
                                Span::styled(format!("{} ({n})", tab_labels[index]), style)
                            } else {
                                Span::styled(tab_labels[index].as_ref(), style)
                            }
                        }),
                )
                .collect::<Vec<_>>(),
        );
        let show_find = !find.is_empty() && title.width() + find.width() <= width;
        let mut outer = outer
            .title(title)
            .title_bottom(self.bindings(title_width, palette));
        if show_find {
            outer = outer.title(Line::styled(find, border).alignment(Alignment::Right));
        }
        let mut body = outer.inner(area);
        frame.render_widget(outer, area);
        let progress = self
            .sync
            .as_ref()
            .map(|(action, _)| format!("{action} in progress…"));
        let message = progress.as_deref().unwrap_or(&self.message);
        if !message.is_empty() && body.height > 1 {
            body.height -= 1;
            frame.render_widget(
                Paragraph::new(message).style(base.fg(palette.yellow)),
                Rect::new(body.x, body.bottom(), body.width, 1),
            );
        }
        let left_width = area
            .width
            .div_ceil(6)
            .max(26.min(body.width / 2))
            .min(body.width);
        let left = Rect::new(body.x, body.y, left_width, body.height);
        let right = Rect::new(left.right(), body.y, body.width - left_width, body.height);
        if self.in_projects {
            let local = self.workspace.as_ref().map(|_| self.project_name());
            let remote = self.remote_project.as_deref().map(Project::scope_label);
            let current = remote
                .as_deref()
                .or(local.as_deref())
                .unwrap_or("No project selected");
            self.projects.draw(
                frame,
                left,
                right,
                self.settings,
                palette,
                current,
                local.as_deref(),
            );
        } else if self.in_hosted_settings {
            self.hosted_settings
                .draw(frame, body, left_width, base, palette);
        } else if self.in_pipelines {
            self.pipelines
                .draw(frame, left, right, self.settings, palette);
        } else if self.in_reviews {
            self.reviews
                .draw(frame, left, right, self.settings, palette);
        } else if let Some(project) = &self.remote_project {
            self.remote_branches
                .draw(frame, left, right, project, base, palette);
        } else if self.history.is_some() {
            self.draw_history(frame, left, right, palette);
        } else {
            self.draw_changes(frame, left, right, palette, base);
        }
        if let Some(dialog) = &self.dialog {
            self.draw_dialog(frame, dialog, palette);
        }
    }

    fn draw_changes(
        &mut self,
        frame: &mut Frame<'_>,
        left: Rect,
        right: Rect,
        palette: Palette,
        base: Style,
    ) {
        let border = base.fg(palette.muted);
        let stacked = self.settings.stacked;
        self.draw_tree(frame, left, palette);
        let preview_title = if let Some((node, _)) = &self.preview {
            let name = match node {
                Node::File(path) | Node::Folder(path) => path_label(path),
                Node::Project => self.project_name(),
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
        let panel = palette
            .block(Borders::LEFT | Borders::TOP)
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
    }

    fn draw_history(&mut self, frame: &mut Frame<'_>, left: Rect, right: Rect, palette: Palette) {
        let history = self.history.as_mut().expect("Branches tab");
        let accent = Style::default().fg(palette.accent);
        let muted = Style::default().fg(palette.muted);
        let mut left = left;
        if left.height >= 5 {
            let height = if self.picks.entries.is_empty() {
                2
            } else {
                (left.height / 3).clamp(3, 7).min(left.height - 2)
            };
            left.height -= height;
            let area = Rect::new(left.x, left.bottom(), left.width, height);
            let block = palette
                .block(Borders::TOP)
                .border_style(if history.picks_focused { accent } else { muted })
                .title(Span::styled(
                    format!(" Picks ({}) ", self.picks.entries.len()),
                    accent,
                ));
            let inner = block.inner(area);
            frame.render_widget(block, area);
            if self.picks.entries.is_empty() {
                frame.render_widget(Paragraph::new(" No picks queued.").style(muted), inner);
            } else {
                let height = usize::from(inner.height);
                let first = self.picks.cursor.saturating_sub(height.saturating_sub(1));
                let rows: Vec<_> = self
                    .picks
                    .entries
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(height)
                    .map(|(index, pick)| {
                        let style = if history.picks_focused && index == self.picks.cursor {
                            Style::default().bg(palette.accent).fg(palette.background)
                        } else {
                            Style::default()
                        };
                        let subject = if pick.subject.is_empty() {
                            "(no subject)"
                        } else {
                            &pick.subject
                        };
                        let mut text = format!(" {}", &pick.commit.oid[..8]);
                        if let Some(parent) = pick.commit.mainline {
                            let _ = write!(text, "^{parent}");
                        }
                        text.push_str("  ");
                        text.push_str(subject);
                        Line::styled(text, style)
                    })
                    .collect();
                frame.render_widget(Paragraph::new(rows), inner);
            }
        }
        let list = palette
            .block(Borders::TOP)
            .border_style(muted)
            .title(Span::styled(" Branches ", accent));
        let list_area = list.inner(left);
        frame.render_widget(list, left);
        let height = usize::from(list_area.height);
        let start = history.cursor.saturating_sub(height.saturating_sub(1));
        let rows: Vec<_> = history
            .branches
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
            .map(|(index, branch)| {
                let style = if index == history.cursor {
                    accent.add_modifier(Modifier::REVERSED)
                } else if branch.remote() {
                    muted
                } else {
                    Style::default()
                };
                let marker = if branch.is_current(&self.status) {
                    "*"
                } else {
                    " "
                };
                Line::styled(
                    format!(" {marker} {}", workspace::label(branch.name.as_bytes())),
                    style,
                )
            })
            .collect();
        if history.branches.is_empty() {
            frame.render_widget(Paragraph::new(" No branches.").style(muted), list_area);
        } else {
            frame.render_widget(Paragraph::new(rows), list_area);
        }

        let panel = palette
            .block(Borders::LEFT | Borders::TOP)
            .border_style(muted)
            .title(Span::styled(
                if history.details.is_some() {
                    " Commit details "
                } else {
                    " Commit graph "
                },
                accent,
            ));
        let inner = panel.inner(right);
        frame.render_widget(panel, right);
        history.height = usize::from(inner.height.max(1));
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if let Some(details) = &mut history.details {
            let wrap = Wrap { trim: false };
            let paragraph = Paragraph::new(details.text.as_str()).wrap(wrap);
            let metadata_rows = paragraph.line_count(inner.width);
            let mut matched_row = None;
            let mut matched_hunk = None;
            let has_diff = details.diff.len() != 0;
            let panes_height = |area: Rect| {
                let height = if area.height >= 2 && (self.settings.stacked || area.width == 1) {
                    area.height / 2
                } else {
                    area.height
                };
                usize::from(height.saturating_sub(u16::from(height >= 2)))
            };
            if has_diff {
                details.diff.layout(inner, self.settings.stacked, 0);
                details.max_scroll =
                    metadata_rows + details.diff.len().saturating_sub(panes_height(inner));
            } else {
                details.max_scroll = metadata_rows.saturating_sub(history.height);
            }
            if let Some(index) = details.search_match {
                let text_lines = details.text.lines().count();
                if index < text_lines {
                    let rows = if index == 0 {
                        0
                    } else {
                        let before = details
                            .text
                            .lines()
                            .take(index)
                            .map(Line::raw)
                            .collect::<Vec<_>>();
                        Paragraph::new(before).wrap(wrap).line_count(inner.width)
                    };
                    matched_row = Some(rows);
                    details.scroll = rows;
                } else {
                    let hunk = index - text_lines;
                    matched_hunk = Some(hunk);
                    details.scroll = metadata_rows + details.diff.hunk_line(hunk);
                }
            }
            details.scroll = details.scroll.min(details.max_scroll);
            let metadata = metadata_rows
                .saturating_sub(details.scroll)
                .min(history.height) as u16;
            if metadata != 0 {
                frame.render_widget(
                    paragraph.scroll((details.scroll.min(usize::from(u16::MAX)) as u16, 0)),
                    Rect::new(inner.x, inner.y, inner.width, metadata),
                );
                if let Some(row) = matched_row
                    && row - details.scroll < usize::from(metadata)
                {
                    frame.buffer_mut().set_style(
                        Rect::new(
                            inner.x,
                            inner.y + (row - details.scroll) as u16,
                            inner.width,
                            1,
                        ),
                        Style::default().add_modifier(Modifier::REVERSED),
                    );
                }
            }
            let area = Rect::new(
                inner.x,
                inner.y + metadata,
                inner.width,
                inner.height - metadata,
            );
            if has_diff && (area.height >= 2 || (area.height != 0 && metadata == 0)) {
                let scroll = if metadata == 0 {
                    details.scroll.saturating_sub(metadata_rows)
                } else {
                    0
                };
                let scroll = scroll.min(details.diff.len().saturating_sub(panes_height(area)));
                details
                    .diff
                    .draw(frame, area, self.settings, scroll, matched_hunk, palette);
            }
            return;
        }
        if history.graph.is_empty() {
            let hint = if self.workspace.is_some() {
                "No commits to show."
            } else {
                "No Git checkout in the current directory."
            };
            frame.render_widget(Paragraph::new(hint).style(muted), inner);
            history.graph_rows = 0;
            return;
        }
        if history.graph_width != inner.width {
            history.graph_width = inner.width;
            history.graph_rows = 0;
            for row in &mut history.graph {
                row.start = history.graph_rows;
                history.graph_rows += row.paragraph.line_count(inner.width).max(1);
            }
        }
        if let Some(index) = history.selected_commit {
            let start = history.graph[index].start;
            history.scroll = history
                .scroll
                .clamp((start + 1).saturating_sub(history.height), start);
        }
        let last = history.graph_rows.saturating_sub(history.height);
        history.scroll = history.scroll.min(last);
        let first = history
            .graph
            .partition_point(|row| row.start <= history.scroll)
            .saturating_sub(1);
        let selected = if history.graph_focused {
            history.active_commit()
        } else {
            None
        };
        for index in first..history.graph.len() {
            let end = history
                .graph
                .get(index + 1)
                .map_or(history.graph_rows, |next| next.start);
            let row = &mut history.graph[index];
            let offset = row.start.saturating_sub(history.scroll);
            if offset >= history.height {
                break;
            }
            let height = (end - history.scroll.max(row.start)).min(history.height - offset);
            let skip = history
                .scroll
                .saturating_sub(row.start)
                .min(usize::from(u16::MAX));
            row.paragraph = std::mem::take(&mut row.paragraph).scroll((skip as u16, 0));
            let area = Rect::new(inner.x, inner.y + offset as u16, inner.width, height as u16);
            frame.render_widget(&row.paragraph, area);
            if selected == Some(index) {
                frame.buffer_mut().set_style(
                    area,
                    Style::default()
                        .bg(palette.accent)
                        .fg(palette.background)
                        .add_modifier(Modifier::BOLD)
                        .remove_modifier(Modifier::DIM),
                );
            }
            if row
                .oid
                .as_deref()
                .is_some_and(|oid| self.picks.entries.iter().any(|pick| pick.commit.oid == oid))
            {
                frame.render_widget(
                    Span::styled("+", accent.add_modifier(Modifier::BOLD)),
                    Rect::new(area.x - 1, area.y, 1, 1),
                );
            }
        }
    }

    fn bindings(&self, width: u16, palette: Palette) -> Line<'static> {
        if !self.keymap.direct.is_default() {
            return Line::styled(
                format!(" {} More ", prefix_label(self.prefix())),
                Style::default().fg(palette.foreground),
            ).alignment(Alignment::Center);
        }
        if self.in_projects {
            return self.projects.bindings();
        }
        if self.in_pipelines {
            return self.pipelines.bindings(width, palette);
        }
        if self.in_hosted_settings {
            return self.hosted_settings.bindings(width);
        }
        if self.in_reviews {
            return self.reviews.bindings(width, self.prefix());
        }
        if self.showing_remote_branches() {
            return Line::from(" ↑↓/jk Select branch · PgUp/PgDn Page · R Refresh ")
                .alignment(Alignment::Center);
        }
        let active = Style::default().fg(palette.foreground);
        let muted = Style::default().fg(palette.muted);
        let width = usize::from(width);
        let commit = if self.workspace.is_some() && self.sync.is_none() {
            active
        } else {
            muted
        };
        let more = Span::styled(
            format!(" {} More ", prefix_label(self.prefix())),
            active,
        );
        if let Some(history) = &self.history {
            let help = if history.picks_focused {
                " ↑↓/jk Select pick  Delete Remove  p Paste to selected branch  Tab Branches "
            } else if history.details.is_some() {
                " ↑↓/jk Scroll  Esc Graph  Ctrl+C/y Pick/Unpick  Y Copy hash "
            } else if history.graph_focused {
                " ↑↓/jk Select commit  Enter Details  Ctrl+C/y Pick/Unpick  Tab Picks  Y Copy hash "
            } else if self.prefix() == 'v' {
                " Enter Graph  p Paste queued picks  Shift+Tab Picks  b/s/n/r/d/u/m/R Branch  f/P Sync "
            } else {
                " Enter Graph  Ctrl+V/p Paste picks  b/s/n/r/d/u/m/R Branch  f/P Sync "
            };
            return if help.width() + more.width() <= width {
                Line::from(vec![Span::styled(help, active), more])
            } else {
                let compact = if history.picks_focused {
                    " ↑↓/jk  Del Remove  p Paste  Tab Branches "
                } else if history.graph_focused {
                    " ↑↓/jk  Ctrl+C/y Pick/Unpick  Tab Picks "
                } else if self.prefix() == 'v' {
                    " Enter Graph · p Paste picks "
                } else {
                    " Enter Graph · Ctrl+V/p Paste picks "
                };
                if compact.width() + more.width() <= width {
                    Line::from(vec![Span::styled(compact, active), more])
                } else {
                    Line::from(more)
                }
            }
            .alignment(Alignment::Center);
        }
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
                    " ↑↓/jk Move  h/← Fold  l/→/↵ Open  Tab Diff  v Mark  Space Stage/Unstage  d Discard  s Stash  ",
                    "  b Branch  f Fetch  p Pull  P Push  ^d/^u Scroll  q Quit ",
                    "c Commit",
                ),
                (
                    " jk/↑↓  h/← Fold  l/→/↵ Open  v Mark  ␣ Stage±  d Discard  s Stash  ",
                    "  b Branch  f Fetch  p Pull  P Push  q Quit ",
                    "c Commit",
                ),
                (" jk↑↓ h← l→↵ v ␣ d s ", " b f/p/P q ", "c"),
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
                Paragraph::new("No Git checkout").style(base.fg(palette.muted)),
                area,
            );
            return;
        }
        let start = self.cursor.saturating_sub(height - 1);
        for (offset, row) in self.rows[start..].iter().take(height).enumerate() {
            let (icon, icon_color, name, badge, color) = match &row.node {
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
                    let change = self.status.paths.get(path);
                    let is_repository = self.submodules.contains(path)
                        || change.is_some_and(Change::is_nested_repository);
                    let (icon, icon_color) = if is_repository {
                        ("", None)
                    } else {
                        file_icon(path)
                    };
                    (
                        icon,
                        icon_color,
                        path_label(Path::new(path.file_name().expect("file name"))),
                        change.map_or("", Change::badge),
                        change.map_or(palette.accent, |change| stage_color(palette, [change])),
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
                // Non-mono Nerd Font glyphs can extend into the next cell.
                Span::styled(format!(" {badge} "), status_style),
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
            Some((ahead, behind)) => {
                if badges.len() > 1 {
                    badges.push(' ');
                }
                let _ = write!(badges, "↑{ahead} ↓{behind}");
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
            Dialog::SyncOptions(action) => (
                action.label(),
                self.sync_menu_options(*action).len() as u16 + 2,
            ),
            Dialog::Push(_) => ("Confirm push", 3),
            Dialog::Branch(picker) => (
                if picker.upstream_for.is_some() {
                    "Set upstream"
                } else {
                    "Switch branch"
                },
                14,
            ),
            Dialog::BranchName { rename, .. } => (
                if *rename {
                    "Rename branch"
                } else {
                    "Create branch"
                },
                6,
            ),
            Dialog::BranchConfirm(operation) => (operation.label(), 7),
            Dialog::CommitPreview(dialog) => (dialog.title(), dialog.height()),
            Dialog::WhichKey => ("Which-Key", PREFIX_BINDINGS.len() as u16 + 2),
            Dialog::Keybinds(_) => ("Keybindings", 16),
            Dialog::PanelSearch(_) => ("Find in panel", 16),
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
            Dialog::Branch(picker) if picker.upstream_for.is_some() => {
                " ↑↓ Move · Enter Set · Delete Unset · Esc Cancel "
            }
            Dialog::Branch(_) => " ↑↓ / Ctrl+n/p Move · Enter Select · Esc Cancel ",
            Dialog::BranchName { .. } => " Enter Save · Esc Cancel ",
            Dialog::BranchConfirm(_) => " Enter Confirm · Esc Cancel ",
            Dialog::CommitPreview(dialog) => dialog.help(),
            Dialog::Confirm { .. } => " Enter Confirm · Esc Cancel · ↑↓ Scroll ",
            Dialog::WhichKey => " Esc Cancel ",
            Dialog::Keybinds(_) => " ↑↓ Browse · Esc Close ",
            Dialog::PanelSearch(_) => " ↑↓ Pick · Enter Jump · Esc Cancel ",
        };
        let command_hint = |pairs: &[(&str, &str)]| {
            let hints = pairs.iter().filter_map(|&(keys, action)| {
                let keys = self.keymap.direct.caption(keys);
                (!keys.is_empty()).then(|| format!("{keys} {action}"))
            }).collect::<Vec<_>>();
            format!(" {} ", hints.join(" · "))
        };
        let custom_help = if which_key && !self.keymap.after_prefix.is_default() {
            let cancel = self.keymap.after_prefix.caption("Esc");
            Some(if cancel.is_empty() { String::new() } else { format!(" {cancel} Cancel ") })
        } else if !self.keymap.direct.is_default() && !self.editing_text() && !which_key {
            Some(match dialog {
                Dialog::Confirm { .. } => command_hint(&[("Enter", "Confirm"), ("Esc", "Cancel"), ("↑↓", "Scroll")]),
                Dialog::Push(_) => command_hint(&[("Enter", "Push"), ("Esc", "Cancel")]),
                Dialog::BranchConfirm(_) | Dialog::CommitPreview(CommitDialog::Confirm { .. }) => {
                    command_hint(&[("Enter", "Confirm"), ("Esc", "Cancel")])
                }
                Dialog::CommitPreview(CommitDialog::Pick(..)) => {
                    command_hint(&[("↑↓ / j/k", "Move"), ("Enter", "Select"), ("Esc", "Cancel")])
                }
                _ => command_hint(&[("Esc", "Cancel")]),
            })
        } else {
            None
        };
        let help = custom_help.as_deref().unwrap_or(help);
        let title = if which_key {
            format!(" {name} · {} ", prefix_label(self.prefix()))
        } else {
            format!(" {name} ")
        };
        let popup = palette
            .block(Borders::ALL)
            .style(base)
            .border_style(accent)
            .title(Span::styled(title, accent))
            .title_bottom(Line::styled(help, base.fg(palette.muted)).alignment(Alignment::Center));
        let body = popup.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(popup, area);
        match dialog {
            Dialog::PanelSearch(search) => search.draw(self, frame, body, base, palette),
            Dialog::CommitPreview(dialog) => {
                draw_commit_dialog(frame, dialog, body, base, palette, &self.keymap)
            }
            Dialog::WhichKey => {
                let lines: Vec<_> = PREFIX_BINDINGS
                    .iter()
                    .take(usize::from(body.height))
                    .map(|(key, label)| {
                        Line::from(vec![
                            Span::styled(format!(" {}  ", binding_label(&self.keymap.after_prefix.caption(key))), accent),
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
                    let (key, label) = &search.bindings[index];
                    let text = format!(" {key}  ·  {label}");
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
                    Dialog::SyncOptions(action) => self.sync_menu_options(*action),
                    _ => COMMIT_OPTIONS,
                };
                let lines: Vec<_> = options
                    .iter()
                    .take(usize::from(body.height))
                    .map(|option| {
                        let mut character = [0; 4];
                        let logical = match option.key {
                            KeyCode::Char(' ') => "Space",
                            KeyCode::Char(ch) => ch.encode_utf8(&mut character),
                            _ => "Enter",
                        };
                        let keys = self.keymap.direct.caption(logical);
                        let key = format!(" {}  ", binding_label(&keys));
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
            Dialog::BranchConfirm(operation) => {
                frame.render_widget(
                    Paragraph::new(operation.question())
                        .style(base.fg(palette.yellow))
                        .wrap(Wrap { trim: false }),
                    body,
                );
            }
            Dialog::BranchName {
                source,
                rename,
                input,
            } => {
                let description = if *rename {
                    "Rename"
                } else {
                    "Create a branch from"
                };
                let input = workspace::label(input.as_bytes());
                frame.render_widget(
                    Paragraph::new(format!(
                        "{description} {}\nName: {input}▏",
                        source.display_name()
                    ))
                    .style(base)
                    .wrap(Wrap { trim: false }),
                    body,
                );
            }
            Dialog::Branch(picker) => {
                let query = if picker.query.is_empty() {
                    if let Some(branch) = &picker.upstream_for {
                        format!("Search for an upstream for {}", branch.display_name())
                    } else {
                        "Search local and remote branches".into()
                    }
                } else {
                    format!("» {}▏", picker.query)
                };
                let mut lines = vec![Line::styled(query, accent)];
                let height = usize::from(body.height.saturating_sub(1));
                if picker.len() == 0 {
                    lines.push(Line::styled(
                        if picker.upstream_for.is_some() {
                            "No matching upstream branches."
                        } else {
                            "No branches. Type a name to create one."
                        },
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

fn edit_commit_input(input: &mut String, key: KeyEvent, multiline: bool) {
    match key.code {
        KeyCode::Enter if multiline && key.modifiers == KeyModifiers::ALT => input.push('\n'),
        KeyCode::Backspace if key.modifiers.is_empty() => {
            input.pop();
        }
        KeyCode::Char(ch)
            if !ch.is_control() && key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
        {
            input.push(ch);
        }
        _ => (),
    }
}

fn draw_commit_dialog(
    frame: &mut Frame<'_>,
    dialog: &CommitDialog,
    body: Rect,
    base: Style,
    palette: Palette,
    keymap: &Keymap,
) {
    let option = |key: &str, action: &str| {
        let keys = keymap.direct.caption(key);
        Line::from(format!(" {:<6} {action}", binding_label(&keys)))
    };
    let widget = match dialog {
        CommitDialog::Confirm { operation, visible } => {
            let widget = Paragraph::new(operation.text()).style(base.fg(palette.yellow)).wrap(Wrap { trim: false });
            visible.set(body.width != 0 && widget.line_count(body.width) <= usize::from(body.height));
            widget
        }
        CommitDialog::Pick(choice, cursor) => {
            let height = usize::from(body.height);
            let start = cursor.saturating_sub(height.saturating_sub(1));
            let rows: Vec<_> = (start..choice.len()).take(height)
                .map(|index| {
                    let style = if index == *cursor { base.fg(palette.background).bg(palette.accent) } else { base };
                    Line::styled(choice.item(index), style)
                })
                .collect();
            Paragraph::new(rows)
        }
        CommitDialog::Name { oid, input, .. } => {
            let input = workspace::label(input.as_bytes());
            Paragraph::new(format!("Commit: {oid}\nName: {input}▏"))
                .style(base).wrap(Wrap { trim: false })
        }
        CommitDialog::TagMessage { tag, input, .. } => {
            let tag = workspace::label(tag.as_bytes());
            let message = input.split('\n').map(|line| workspace::label(line.as_bytes()))
                .collect::<Vec<_>>().join("\n");
            let widget = Paragraph::new(format!("Tag: {tag}\n{message}▏"))
                .style(base).wrap(Wrap { trim: false });
            let offset = widget.line_count(body.width).saturating_sub(usize::from(body.height));
            widget.scroll((offset.min(usize::from(u16::MAX)) as u16, 0))
        }
        CommitDialog::TagType(_) => Paragraph::new(vec![
            option("Enter", "Lightweight tag"),
            option("a", "Annotated tag"),
        ]).style(base),
        CommitDialog::Reset { .. } => Paragraph::new(vec![
            option("Enter", "Soft reset (keep index and working files)"),
            option("m", "Mixed reset (reset index, keep working files)"),
        ]).style(base),
        CommitDialog::Recovery { replay, .. } => Paragraph::new(vec![
            option("Enter", &format!("Continue {}", replay.kind.label())),
            option("a", &format!("Abort {}", replay.kind.label())),
        ]).style(base),
    };
    frame.render_widget(widget, body);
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
