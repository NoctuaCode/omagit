use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle},
};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

mod provider;
mod view;

pub(crate) use provider::pipeline as pipeline_api;

use provider::{
    Account, Anchor, Details, DraftComment, Filter, Mutation, Project, Repository, Request, Server,
    Side, Summary, discover_servers,
};
use view::DetailView;

pub(crate) const BINDINGS: &[(&str, &str)] = &[
    ("3", "Show merge and pull requests"),
    (
        "s",
        "Reviews: focus the server list; Enter selects a server or the current project",
    ),
    (
        "Enter / Esc",
        "Reviews: open a repository or return to the server catalog",
    ),
    ("o / x / g", "Reviews: show open / closed / merged requests"),
    (
        "Tab / ↑↓ / j/k",
        "Reviews: cycle focus between servers, results, and preview; move selection",
    ),
    ("← / →", "Reviews: choose the old or new diff line"),
    (
        "f / F",
        "Reviews: fold selected thread / fold or unfold all threads",
    ),
    ("a", "Reviews: queue approval"),
    ("m", "Reviews: queue merge"),
    ("d", "Reviews: queue draft or ready"),
    ("X", "Reviews: queue close"),
    ("@", "Reviews: queue assignee"),
    ("e", "Reviews: queue description change"),
    ("A", "Reviews: queue auto-merge"),
    ("w", "Reviews: queue detached worktree"),
    ("c / i", "Reviews: draft a global / inline comment"),
    ("r", "Reviews: queue resolution of the selected thread"),
    (
        "P / C",
        "Reviews: queue publishing / discarding drafts for this request",
    ),
    ("Delete", "Reviews: queue discarding the selected draft"),
    (
        "p",
        "Reviews: open pending actions; Enter reviews one action, then Enter confirms it",
    ),
    ("R", "Reviews: refresh from the provider"),
];

#[derive(Default)]
pub(crate) struct Reviews {
    root: Option<PathBuf>,
    current: Option<Arc<Project>>,
    project: Option<Arc<Project>>,
    catalog: Option<Catalog>,
    servers: Option<ServerList>,
    account: Option<Account>,
    generation: u64,
    filter: Filter,
    requests: Vec<Summary>,
    selected: usize,
    list_top: usize,
    detail: Option<DetailView>,
    focus: Focus,
    side: Side,
    list_needed: bool,
    detail_needed: bool,
    status: String,
    load_error: Option<String>,
    job: Option<JoinHandle<JobResult>>,
    applying: bool,
    modal: Option<Modal>,
    queue: Vec<Pending>,
    queue_cursor: usize,
    drafts: Vec<LocalDraft>,
    next_draft: u64,
    fold_all: bool,
    fold_exceptions: HashSet<FoldKey>,
}

#[derive(PartialEq, Eq, Hash)]
enum FoldKey {
    Thread(String),
    Draft(u64),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Focus {
    Servers,
    #[default]
    List,
    Preview,
}

struct ServerList {
    entries: Vec<Server>,
    cursor: usize,
    top: usize,
    warning: String,
}

struct Catalog {
    server: Server,
    repositories: Vec<Repository>,
    cursor: usize,
    top: usize,
}

enum JobResult {
    Catalog(u64, io::Result<Vec<Repository>>),
    List(u64, io::Result<Vec<Summary>>),
    Detail(u64, u64, io::Result<(Account, Details)>),
    Apply {
        completed: Vec<u64>,
        result: io::Result<String>,
    },
}

#[derive(Clone)]
struct LocalDraft {
    id: u64,
    target: ReviewTarget,
    comment: DraftComment,
}

#[derive(Clone)]
struct ReviewTarget {
    project: Arc<Project>,
    account: Account,
    request: Arc<Request>,
}

impl ReviewTarget {
    fn matches(&self, project: &Project, account: &Account, request: &Request) -> bool {
        self.account.id == account.id
            && self.request.number == request.number
            && self.request.identity == request.identity
            && self.project.same_scope(project)
    }

    fn label(&self) -> String {
        let scope = self.project.scope_label();
        if self.account.name.is_empty() {
            format!("{scope} · account {}", self.account.id)
        } else {
            format!("{scope} · @{}", self.account.name)
        }
    }
}

struct Pending {
    target: ReviewTarget,
    kind: PendingKind,
}

#[derive(Clone)]
enum PendingKind {
    Remote(Mutation),
    Resolve {
        id: String,
        author: String,
        body: String,
    },
    Worktree(PathBuf),
    Publish(Vec<u64>),
    Cancel(Vec<u64>),
}

impl PendingKind {
    fn label(&self) -> &'static str {
        match self {
            Self::Remote(action) => match action {
                Mutation::Approve => "Approve",
                Mutation::Merge => "Merge",
                Mutation::Draft(true) => "Mark as draft",
                Mutation::Draft(false) => "Mark ready",
                Mutation::Close => "Close",
                Mutation::Assign(_) => "Assign",
                Mutation::Description(_) => "Update description",
                Mutation::AutoMerge => "Schedule auto-merge",
                Mutation::Resolve(_) | Mutation::Comment(_) => {
                    unreachable!("thread actions keep their preview separately")
                }
            },
            Self::Resolve { .. } => "Resolve thread",
            Self::Worktree(_) => "Create detached worktree",
            Self::Publish(_) => "Publish drafts",
            Self::Cancel(_) => "Discard drafts",
        }
    }
}

enum Modal {
    Input {
        target: ReviewTarget,
        kind: InputKind,
        text: String,
    },
    Queue,
    Confirm {
        scroll: usize,
        shown: bool,
    },
}

enum InputKind {
    Assign,
    Description,
    Comment(Option<Anchor>),
}

impl InputKind {
    fn label(&self) -> &'static str {
        match self {
            Self::Assign => "Assignee username",
            Self::Description => "Description",
            Self::Comment(None) => "Global comment",
            Self::Comment(Some(_)) => "Inline comment",
        }
    }
}

impl Reviews {
    pub(crate) fn open(&mut self, root: Option<&Path>) {
        if self.servers.is_none() {
            self.refresh_servers();
            if root.is_none() {
                self.focus = Focus::Servers;
            }
        }
        if self.root.is_none()
            && let Some(root) = root
        {
            self.root = Some(root.into());
            if self.catalog.is_none() {
                self.current_scope();
            }
        }
    }

    pub(crate) fn refresh(&mut self) {
        self.refresh_servers();
        if self.catalog.is_none() {
            self.current_scope();
        } else {
            self.reload();
        }
    }

    fn refresh_servers(&mut self) {
        let (entries, warning) = discover_servers();
        let cursor = self
            .servers
            .as_ref()
            .and_then(|list| {
                list.cursor
                    .checked_sub(1)
                    .and_then(|index| list.entries.get(index))
            })
            .and_then(|server| entries.iter().position(|entry| entry == server))
            .map_or(0, |index| index + 1);
        self.servers = Some(ServerList {
            entries,
            cursor,
            top: 0,
            warning,
        });
    }

    fn select_server(&mut self) {
        let Some(list) = &self.servers else {
            return;
        };
        if list.cursor == 0 {
            self.current_scope();
        } else if let Some(server) = list.entries.get(list.cursor - 1) {
            if self
                .catalog
                .as_ref()
                .is_some_and(|catalog| catalog.server == *server)
                && self.project.is_none()
            {
                self.focus = Focus::List;
                return;
            }
            self.catalog = Some(Catalog {
                server: server.clone(),
                repositories: Vec::new(),
                cursor: 0,
                top: 0,
            });
            self.set_project(None);
        }
    }

    fn cycle_focus(&mut self, backwards: bool) {
        self.focus = match (self.focus, backwards, self.detail.is_some()) {
            (Focus::Servers, true, true) | (Focus::List, false, true) => Focus::Preview,
            (Focus::Servers, _, _) | (Focus::Preview, true, _) => Focus::List,
            _ => Focus::Servers,
        };
    }

    pub(crate) fn reload(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.list_needed = self.project.is_some() || self.catalog.is_some();
        self.detail_needed = false;
        self.detail = None;
        self.account = None;
        self.load_error = None;
        if self.list_needed {
            self.status.clear();
        }
    }

    fn set_project(&mut self, project: Option<Arc<Project>>) {
        self.project = project;
        self.requests.clear();
        self.selected = 0;
        self.list_top = 0;
        self.focus = if self.project.is_some() || self.catalog.is_some() {
            Focus::List
        } else {
            Focus::Servers
        };
        self.fold_exceptions.clear();
        self.status.clear();
        self.reload();
    }

    fn current_scope(&mut self) {
        self.catalog = None;
        let project = self.root.as_deref().map(Project::discover).transpose();
        match project {
            Ok(project) => {
                self.current = project.map(Arc::new);
                self.set_project(self.current.clone());
            }
            Err(error) => {
                self.current = None;
                self.set_project(None);
                self.load_error = Some(error.to_string());
            }
        }
    }

    fn enter_catalog_repository(&mut self) {
        if self.list_needed || self.busy() {
            return;
        }
        if let Some(catalog) = &self.catalog
            && let Some(repo) = catalog.repositories.get(catalog.cursor)
        {
            let project = catalog.server.project(&repo.path, self.current.as_deref());
            self.set_project(Some(Arc::new(project)));
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.job.is_some()
    }
    pub(crate) fn applying(&self) -> bool {
        self.applying
    }
    pub(crate) fn modal(&self) -> bool {
        self.modal.is_some()
    }

    pub(crate) fn tick(&mut self, active: bool) -> bool {
        let mut changed = false;
        if self.job.as_ref().is_some_and(|job| job.is_finished()) {
            let result = self.job.take().unwrap().join();
            changed = true;
            match result {
                Ok(JobResult::Catalog(generation, result)) if generation == self.generation => {
                    if let Some(catalog) = &mut self.catalog {
                        match result {
                            Ok(repositories) => {
                                let previous = catalog
                                    .repositories
                                    .get(catalog.cursor)
                                    .map(|repo| &repo.path);
                                catalog.cursor = previous
                                    .and_then(|path| {
                                        repositories.iter().position(|repo| &repo.path == path)
                                    })
                                    .unwrap_or(0);
                                catalog.repositories = repositories;
                            }
                            Err(error) => {
                                catalog.repositories.clear();
                                catalog.cursor = 0;
                                self.load_error =
                                    Some(format!("Could not list repositories: {error}"));
                            }
                        }
                    }
                }
                Ok(JobResult::List(generation, result)) if generation == self.generation => {
                    match result {
                        Ok(requests) => {
                            let previous = self
                                .requests
                                .get(self.selected)
                                .map(|request| request.number);
                            self.selected = previous
                                .and_then(|number| {
                                    requests.iter().position(|request| request.number == number)
                                })
                                .unwrap_or(0);
                            self.requests = requests;
                            self.detail_needed = !self.requests.is_empty();
                            if self.requests.is_empty() && self.focus == Focus::Preview {
                                self.focus = Focus::List;
                            }
                        }
                        Err(error) => {
                            self.requests.clear();
                            self.detail_needed = false;
                            self.load_error = Some(format!("Could not list requests: {error}"));
                        }
                    }
                }
                Ok(JobResult::Detail(generation, number, result))
                    if generation == self.generation
                        && !self.list_needed
                        && self
                            .requests
                            .get(self.selected)
                            .is_some_and(|request| request.number == number) =>
                {
                    self.detail_needed = false;
                    match result {
                        Ok((account, details)) => {
                            self.account = Some(account);
                            self.detail = Some(DetailView::new(details));
                        }
                        Err(error) => {
                            self.load_error = Some(format!("Could not load request: {error}"))
                        }
                    }
                }
                Ok(JobResult::Apply { completed, result }) => {
                    self.applying = false;
                    self.drafts.retain(|draft| !completed.contains(&draft.id));
                    if let Some(detail) = &mut self.detail {
                        detail.invalidate();
                    }
                    match result {
                        Ok(message) => {
                            self.remove_pending();
                            self.modal = (!self.queue.is_empty()).then_some(Modal::Queue);
                            self.reload();
                            self.status = message;
                        }
                        Err(error) => {
                            self.status = error.to_string();
                            self.modal = Some(Modal::Confirm {
                                scroll: 0,
                                shown: false,
                            });
                        }
                    }
                }
                Ok(_) => (),
                Err(_) => {
                    self.applying = false;
                    self.status = "Review task stopped unexpectedly.".into();
                }
            }
        }
        if !active || self.job.is_some() {
            return changed;
        }
        let generation = self.generation;
        if self.list_needed {
            self.list_needed = false;
            let filter = self.filter;
            if let Some(project) = self.project.clone() {
                self.job = Some(thread::spawn(move || {
                    JobResult::List(
                        generation,
                        project.pinned().and_then(|project| project.list(filter)),
                    )
                }));
                changed = true;
            } else if let Some(catalog) = &self.catalog {
                let server = catalog.server.clone();
                self.job = Some(thread::spawn(move || {
                    JobResult::Catalog(generation, server.catalog(filter))
                }));
                changed = true;
            }
        } else if let Some(project) = &self.project
            && self.detail_needed
        {
            self.detail_needed = false;
            if let Some(number) = self
                .requests
                .get(self.selected)
                .map(|request| request.number)
            {
                let project = project.clone();
                self.job = Some(thread::spawn(move || {
                    let result = project.pinned().and_then(|project| {
                        let account = project.account()?;
                        project.details(number).map(|details| (account, details))
                    });
                    JobResult::Detail(generation, number, result)
                }));
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn paste(&mut self, paste: &str) {
        if let Some(Modal::Input { kind, text, .. }) = &mut self.modal {
            let multiline = !matches!(kind, InputKind::Assign);
            text.extend(
                paste
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .chars()
                    .filter(|&c| !c.is_control() || (multiline && matches!(c, '\n' | '\t'))),
            );
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent, workspace_sync: bool) {
        if self.applying {
            return;
        }
        if let Some(modal) = self.modal.take() {
            self.modal_key(modal, key, workspace_sync);
            return;
        }
        if key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('d' | 'u')) {
            self.navigate(key.code == KeyCode::Char('d'), true);
            return;
        }
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return;
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.navigate(true, false),
            KeyCode::Char('k') | KeyCode::Up => self.navigate(false, false),
            KeyCode::PageDown => self.navigate(true, true),
            KeyCode::PageUp => self.navigate(false, true),
            _ if key.kind != KeyEventKind::Press => (),
            KeyCode::Tab | KeyCode::BackTab => self.cycle_focus(key.code == KeyCode::BackTab),
            KeyCode::Enter if self.focus == Focus::Servers => self.select_server(),
            KeyCode::Enter if self.project.is_none() => self.enter_catalog_repository(),
            KeyCode::Enter if self.focus == Focus::List && self.detail.is_some() => {
                self.focus = Focus::Preview
            }
            KeyCode::Esc if self.focus != Focus::List => self.focus = Focus::List,
            KeyCode::Esc if self.project.is_some() && self.catalog.is_some() => {
                self.set_project(None)
            }
            KeyCode::Esc if self.catalog.is_some() => self.current_scope(),
            KeyCode::Left if self.focus == Focus::Preview => self.side = Side::Old,
            KeyCode::Right if self.focus == Focus::Preview => self.side = Side::New,
            KeyCode::Char('o') => self.switch_filter(Filter::Open),
            KeyCode::Char('x') => self.switch_filter(Filter::Closed),
            KeyCode::Char('g') => self.switch_filter(Filter::Merged),
            KeyCode::Char('R') => self.refresh(),
            KeyCode::Char('s') => self.focus = Focus::Servers,
            KeyCode::Char('p') => self.modal = Some(Modal::Queue),
            KeyCode::Delete if self.focus == Focus::Preview => self.action('\x7f'),
            KeyCode::Char('f') => {
                let key = self
                    .thread()
                    .map(|thread| FoldKey::Thread(thread.id.clone()))
                    .or_else(|| {
                        self.detail
                            .as_ref()
                            .filter(|_| self.focus == Focus::Preview)?
                            .draft()
                            .map(FoldKey::Draft)
                    });
                if let Some(key) = key {
                    if !self.fold_exceptions.remove(&key) {
                        self.fold_exceptions.insert(key);
                    }
                    if let Some(detail) = &mut self.detail {
                        detail.invalidate();
                    }
                } else {
                    self.status = "Select a comment in the preview first.".into();
                }
            }
            KeyCode::Char('F') => {
                self.fold_all = !self.fold_all || !self.fold_exceptions.is_empty();
                self.fold_exceptions.clear();
                if let Some(detail) = &mut self.detail {
                    detail.invalidate();
                }
            }
            KeyCode::Char(ch) if self.focus != Focus::Servers => self.action(ch),
            _ => (),
        }
    }

    fn switch_filter(&mut self, filter: Filter) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        if let Some(catalog) = &mut self.catalog {
            catalog.repositories.clear();
            catalog.cursor = 0;
            catalog.top = 0;
        }
        self.requests.clear();
        self.selected = 0;
        self.list_top = 0;
        if self.focus == Focus::Preview {
            self.focus = Focus::List;
        }
        self.fold_exceptions.clear();
        self.reload();
    }

    fn navigate(&mut self, down: bool, page: bool) {
        if self.focus == Focus::Servers {
            if let Some(list) = &mut self.servers {
                list.cursor = step(
                    list.cursor,
                    down,
                    if page { 8 } else { 1 },
                    list.entries.len() + 1,
                );
            }
        } else if self.project.is_none()
            && let Some(catalog) = &mut self.catalog
        {
            catalog.cursor = step(
                catalog.cursor,
                down,
                if page { 8 } else { 1 },
                catalog.repositories.len(),
            );
        } else if self.focus == Focus::Preview {
            if let Some(detail) = &mut self.detail {
                detail.navigate(down, page);
            }
        } else {
            let next = step(
                self.selected,
                down,
                if page { 8 } else { 1 },
                self.requests.len(),
            );
            if next != self.selected {
                self.selected = next;
                self.detail = None;
                self.account = None;
                self.detail_needed = true;
                self.load_error = None;
                self.status.clear();
                self.fold_exceptions.clear();
            }
        }
    }

    fn thread(&self) -> Option<&provider::Thread> {
        self.detail
            .as_ref()
            .filter(|_| self.focus == Focus::Preview)?
            .thread()
    }

    fn action(&mut self, ch: char) {
        let (Some(detail), Some(project), Some(account)) =
            (&self.detail, &self.project, self.account.as_ref())
        else {
            return;
        };
        let request = &detail.data.request;
        let target = ReviewTarget {
            project: project.clone(),
            account: account.clone(),
            request: request.clone(),
        };
        let input = |kind, text| {
            Some(Modal::Input {
                target: target.clone(),
                kind,
                text,
            })
        };
        let remote = |action| Some(PendingKind::Remote(action));
        let kind = match ch {
            'a' if self.filter == Filter::Open => remote(Mutation::Approve),
            'm' if self.filter == Filter::Open => remote(Mutation::Merge),
            'd' if self.filter == Filter::Open => remote(Mutation::Draft(!request.draft)),
            'X' if self.filter == Filter::Open => remote(Mutation::Close),
            'A' if self.filter == Filter::Open => remote(Mutation::AutoMerge),
            'w' => match project.worktree_path(request) {
                Some(path) => Some(PendingKind::Worktree(path)),
                None => {
                    self.status =
                        "Open a local checkout of this repository to create a worktree.".into();
                    None
                }
            },
            '@' => {
                self.modal = input(InputKind::Assign, String::new());
                None
            }
            'e' => {
                self.modal = input(InputKind::Description, request.description.clone());
                None
            }
            'c' => {
                self.modal = input(InputKind::Comment(None), String::new());
                None
            }
            'i' => {
                if let Some(anchor) = (self.focus == Focus::Preview)
                    .then(|| detail.anchor(self.side))
                    .flatten()
                {
                    self.modal = input(InputKind::Comment(Some(anchor)), String::new());
                } else {
                    self.status = "Select a diff line in the preview first.".into();
                }
                None
            }
            'r' => match self.thread() {
                Some(thread) if thread.resolvable && !thread.resolved => {
                    thread.notes.first().map(|note| PendingKind::Resolve {
                        id: thread.id.clone(),
                        author: note.author.clone(),
                        body: note.body.clone(),
                    })
                }
                _ => {
                    self.status = "Select an unresolved, resolvable thread first.".into();
                    None
                }
            },
            'P' | 'C' | '\x7f' => {
                // Don't let two pending operations act on the same snapshot of drafts.
                if self.queue.iter().any(|entry| {
                    entry.target.matches(project, account, request)
                        && matches!(entry.kind, PendingKind::Publish(_) | PendingKind::Cancel(_))
                }) {
                    self.status = "Review or remove the existing draft action first (p).".into();
                    return;
                }
                let ids: Vec<_> = if ch == '\x7f' {
                    detail.draft().into_iter().collect()
                } else {
                    self.drafts
                        .iter()
                        .filter(|draft| draft.target.matches(project, account, request))
                        .map(|draft| draft.id)
                        .collect()
                };
                if ids.is_empty() {
                    self.status = "No comment drafts for this request.".into();
                    None
                } else if ch == 'P' {
                    Some(PendingKind::Publish(ids))
                } else {
                    Some(PendingKind::Cancel(ids))
                }
            }
            'a' | 'm' | 'd' | 'X' | 'A' => {
                self.status = "This action requires an open request.".into();
                None
            }
            _ => None,
        };
        if let Some(kind) = kind {
            self.enqueue(target, kind);
        }
    }

    fn enqueue(&mut self, target: ReviewTarget, kind: PendingKind) {
        self.status = format!("{} queued · p Pending", kind.label());
        self.queue.push(Pending { target, kind });
    }

    fn remove_pending(&mut self) {
        self.queue.remove(self.queue_cursor);
        self.queue_cursor = self.queue_cursor.min(self.queue.len().saturating_sub(1));
    }

    fn modal_key(&mut self, mut modal: Modal, key: KeyEvent, workspace_sync: bool) {
        if key.code == KeyCode::Esc {
            if matches!(modal, Modal::Confirm { .. }) {
                self.modal = Some(Modal::Queue);
            }
            return;
        }
        match &mut modal {
            Modal::Input { target, kind, text } => match key.code {
                KeyCode::Enter if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                    if !matches!(kind, InputKind::Assign)
                        && let Err(error) = target.project.validate_text(text)
                    {
                        self.status = error.to_string();
                        self.modal = Some(modal);
                        return;
                    }
                    match kind {
                        InputKind::Assign if !text.trim().trim_start_matches('@').is_empty() => {
                            self.enqueue(
                                target.clone(),
                                PendingKind::Remote(Mutation::Assign(
                                    text.trim().trim_start_matches('@').into(),
                                )),
                            )
                        }
                        InputKind::Description => self.enqueue(
                            target.clone(),
                            PendingKind::Remote(Mutation::Description(std::mem::take(text))),
                        ),
                        InputKind::Comment(anchor) if !text.trim().is_empty() => {
                            self.drafts.push(LocalDraft {
                                id: self.next_draft,
                                target: target.clone(),
                                comment: DraftComment {
                                    anchor: anchor.take(),
                                    body: std::mem::take(text),
                                },
                            });
                            self.next_draft += 1;
                            if let Some(detail) = &mut self.detail {
                                detail.invalidate();
                            }
                            self.status =
                                "Comment drafted locally · P Queue publication · C Queue discard"
                                    .into();
                        }
                        _ => {
                            self.modal = Some(modal);
                            self.status = "Enter a value first.".into();
                        }
                    }
                    return;
                }
                KeyCode::Enter
                    if key.modifiers == KeyModifiers::ALT && !matches!(kind, InputKind::Assign) =>
                {
                    text.push('\n')
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => text.clear(),
                KeyCode::Char(ch)
                    if key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                        && !ch.is_control() =>
                {
                    text.push(ch)
                }
                _ => (),
            },
            Modal::Queue => match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    self.queue_cursor = step(self.queue_cursor, true, 1, self.queue.len())
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.queue_cursor = self.queue_cursor.saturating_sub(1)
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press && !self.queue.is_empty() => {
                    modal = Modal::Confirm {
                        scroll: 0,
                        shown: false,
                    }
                }
                KeyCode::Delete if key.kind == KeyEventKind::Press && !self.queue.is_empty() => {
                    self.remove_pending();
                    self.status = "Removed pending action.".into();
                }
                _ => (),
            },
            Modal::Confirm { scroll, shown } => match key.code {
                KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Enter
                    if *shown && key.kind == KeyEventKind::Press && key.modifiers.is_empty() =>
                {
                    self.apply_selected(workspace_sync)
                }
                _ => (),
            },
        }
        self.modal = Some(modal);
    }

    fn apply_selected(&mut self, workspace_sync: bool) {
        if self.busy() {
            self.status = "Wait for the current review load to finish, then confirm again.".into();
            return;
        }
        let Some(entry) = self.queue.get(self.queue_cursor) else {
            return;
        };
        if workspace_sync && matches!(entry.kind, PendingKind::Worktree(_)) {
            self.status = "Wait for Git synchronization to finish, then confirm again.".into();
            return;
        }
        let target = entry.target.clone();
        let kind = entry.kind.clone();
        let drafts = if let PendingKind::Publish(ids) = &kind {
            self.drafts
                .iter()
                .filter(|draft| ids.contains(&draft.id))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        self.applying = true;
        self.status = format!("{} in progress…", kind.label());
        self.job = Some(thread::spawn(move || apply(target, kind, drafts)));
    }
}

fn apply(target: ReviewTarget, kind: PendingKind, drafts: Vec<LocalDraft>) -> JobResult {
    let label = kind.label();
    let mut completed = Vec::new();
    let ReviewTarget {
        project,
        request,
        account,
    } = target;
    let result = (|| {
        let pinned;
        let project = if matches!(
            kind,
            PendingKind::Remote(_) | PendingKind::Resolve { .. } | PendingKind::Publish(_)
        ) {
            pinned = project.pinned()?;
            if pinned.account()?.id != account.id {
                return Err(io::Error::other(
                    "The server account changed. Return to the original account before confirming this action.",
                ));
            }
            pinned.validate_request(&request)?;
            &pinned
        } else {
            &project
        };
        match kind {
            PendingKind::Remote(action) => {
                project.apply(&request, &action).map(|()| match action {
                    Mutation::Merge => "Merge request accepted.".into(),
                    Mutation::AutoMerge => "Auto-merge request accepted.".into(),
                    _ => format!("{label} complete"),
                })
            }
            PendingKind::Resolve { id, .. } => project
                .apply(&request, &Mutation::Resolve(id))
                .map(|()| "Resolved thread.".into()),
            PendingKind::Worktree(path) => project.worktree(&request).map(|()| {
                format!(
                    "Created worktree at {}",
                    crate::workspace::path_label(&path)
                )
            }),
            PendingKind::Cancel(ids) => {
                completed = ids;
                Ok("Discarded comment drafts.".into())
            }
            PendingKind::Publish(_) => (|| {
                for draft in &drafts {
                    project.validate_text(&draft.comment.body)?;
                }
                let mut inline = drafts.iter().filter(|draft| draft.comment.anchor.is_some());
                if let Some(first) = inline.next() {
                    if inline.any(|draft| {
                        draft.target.request.head != first.target.request.head
                            || draft.target.request.diff_version
                                != first.target.request.diff_version
                    }) {
                        return Err(io::Error::other(
                            "The drafts span different diff revisions. Remove the publication action and discard outdated drafts before publishing.",
                        ));
                    }
                    project.check_inline_revision(&first.target.request)?;
                }
                for draft in drafts {
                    match project.apply(&draft.target.request, &Mutation::Comment(draft.comment)) {
                        Ok(()) => completed.push(draft.id),
                        Err(error) => {
                            return Err(io::Error::other(format!(
                                "Published {} draft(s) before an error; remaining drafts kept: {error}",
                                completed.len()
                            )));
                        }
                    }
                }
                Ok(format!("Published {} comment draft(s).", completed.len()))
            })(),
        }
    })();
    JobResult::Apply { completed, result }
}

fn step(index: usize, down: bool, amount: usize, len: usize) -> usize {
    if down {
        index.saturating_add(amount).min(len.saturating_sub(1))
    } else {
        index.saturating_sub(amount)
    }
}
