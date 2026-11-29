use std::{
    io,
    ops::Range,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{List, ListState, Paragraph, Wrap},
};

use crate::{
    config::DiffLayout,
    diff,
    history::{self, Branch, ChangedFile, Commit, HistorySource, Stash, Tag},
    status,
};

const HISTORY_PAGE: usize = 300;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Tab {
    #[default]
    Status,
    Commits,
    Branches,
    Reviews,
    Stash,
}

impl Tab {
    pub(super) const ALL: [Self; 5] = [
        Self::Status,
        Self::Commits,
        Self::Branches,
        Self::Reviews,
        Self::Stash,
    ];
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Commits => "Commits",
            Self::Branches => "Branches",
            Self::Reviews => "MR/PR",
            Self::Stash => "Stash",
        }
    }
    pub(super) fn next(self, forward: bool) -> Self {
        let position = Self::ALL.iter().position(|&tab| tab == self).unwrap();
        Self::ALL[(position + if forward { 1 } else { Self::ALL.len() - 1 }) % Self::ALL.len()]
    }
}

enum Items {
    Commits(Vec<Commit>, Option<String>),
    Branches(Vec<Branch>),
    Tags(Vec<Tag>),
    Stashes(Vec<Stash>, Option<Vec<u8>>),
}

enum Detail {
    Files {
        files: Vec<ChangedFile>,
        patch: Option<diff::Patch>,
    },
    Graph {
        commits: Vec<Commit>,
        rows: Vec<String>,
    },
}

pub(super) type Run = Box<dyn FnOnce(&Path, String) -> io::Result<()> + Send>;
pub(super) struct Action {
    pub(super) title: String,
    pub(super) input: bool,
    pub(super) run: Run,
}

#[derive(Default)]
pub(super) struct Browse {
    items: Option<Items>,
    load: Option<Receiver<io::Result<Items>>>,
    history: HistorySource,
    paging: bool,
    last_page: bool,
    page_problem: String,
    tags: bool,
    detail: Option<Detail>,
    preview: Option<(usize, usize, usize, Receiver<io::Result<Detail>>)>,
    request: Option<(usize, usize, usize)>,
    pub(super) focus: bool,
    pub(super) filter: String,
    list: ListState,
    file: usize,
    graph_node: usize,
    parent: usize,
    scroll: (u16, u16),
    selected: Vec<String>,
    problem: String,
}

impl Browse {
    pub(super) fn reset(&mut self, root: &Path, tab: Tab, filter: String) {
        if tab == Tab::Commits {
            self.start_history(root, HistorySource::Head, filter);
            return;
        }
        *self = Self {
            filter,
            ..Self::default()
        };
        let (send, receive) = mpsc::channel();
        let root = root.to_owned();
        thread::spawn(move || {
            let result = match tab {
                Tab::Commits | Tab::Status | Tab::Reviews => return,
                Tab::Branches => history::branches(&root).map(Items::Branches),
                Tab::Stash => crate::stash::list(&root)
                    .map(|(items, snapshot)| Items::Stashes(items, snapshot)),
            };
            let _ = send.send(result);
        });
        self.load = Some(receive);
    }

    pub(super) fn reload(&mut self, root: &Path, tab: Tab) {
        if self.tags {
            self.tags = false;
            self.show_tags(root);
        } else if tab == Tab::Commits {
            self.start_history(root, self.history.clone(), self.filter.clone());
        } else {
            self.reset(root, tab, self.filter.clone());
        }
    }

    pub(super) fn showing_tags(&self) -> bool {
        self.tags
    }

    pub(super) fn show_tags(&mut self, root: &Path) {
        let filter = std::mem::take(&mut self.filter);
        if self.tags {
            self.reset(root, Tab::Branches, filter);
            return;
        }
        *self = Self {
            filter,
            tags: true,
            ..Self::default()
        };
        let (send, receive) = mpsc::channel();
        let root = root.to_owned();
        thread::spawn(move || {
            let _ = send.send(history::tags(&root).map(Items::Tags));
        });
        self.load = Some(receive);
    }

    pub(super) fn open_history(&mut self, root: &Path, source: HistorySource) {
        self.start_history(root, source, String::new());
    }

    fn start_history(&mut self, root: &Path, source: HistorySource, filter: String) {
        *self = Self {
            filter,
            history: source,
            ..Self::default()
        };
        let (send, receive) = mpsc::channel();
        let root = root.to_owned();
        let source = self.history.clone();
        thread::spawn(move || {
            let result = history::head_oid(&root).and_then(|head| {
                history::history_page(&root, &source, head.as_deref(), 0, HISTORY_PAGE + 1)
                    .map(|items| Items::Commits(items, head))
            });
            let _ = send.send(result);
        });
        self.load = Some(receive);
    }

    pub(super) fn load_older(&mut self, root: &Path) -> Result<(), &'static str> {
        if self.load.is_some() {
            return Err("History is still loading");
        }
        let Some(Items::Commits(items, head)) = &self.items else {
            return Err("No loaded history; open HEAD history or search again");
        };
        if self.last_page || items.is_empty() {
            return Err("No older entries in this history");
        }
        let skip = items.len() - 1;
        let (send, receive) = mpsc::channel();
        let root = root.to_owned();
        let source = self.history.clone();
        let head = head.clone();
        thread::spawn(move || {
            let result =
                history::history_page(&root, &source, head.as_deref(), skip, HISTORY_PAGE + 2)
                    .map(|items| Items::Commits(items, head));
            let _ = send.send(result);
        });
        self.paging = true;
        self.page_problem.clear();
        self.load = Some(receive);
        Ok(())
    }

    fn labels(&self) -> Vec<String> {
        match &self.items {
            Some(Items::Commits(items, _)) => items
                .iter()
                .map(|item| {
                    format!(
                        "{} {} {}",
                        if self.selected.contains(&item.oid) {
                            "*"
                        } else {
                            " "
                        },
                        short(&item.oid),
                        item.subject
                    )
                })
                .collect(),
            Some(Items::Branches(items)) => items
                .iter()
                .map(|item| {
                    format!(
                        "{} {}",
                        if item.current { "*" } else { " " },
                        status::display(item.name.as_bytes())
                    )
                })
                .collect(),
            Some(Items::Tags(items)) => items
                .iter()
                .map(|item| {
                    format!(
                        "{} {}",
                        short(&item.oid),
                        status::display(item.name.as_bytes())
                    )
                })
                .collect(),
            Some(Items::Stashes(items, _)) => items
                .iter()
                .map(|item| format!("{} {}", item.selector, item.subject))
                .collect(),
            None => Vec::new(),
        }
    }

    fn matches(&self) -> Vec<(usize, String)> {
        let query = self.filter.to_lowercase();
        self.labels()
            .into_iter()
            .enumerate()
            .filter(|(_, label)| query.is_empty() || label.to_lowercase().contains(&query))
            .collect()
    }

    fn selection(&self) -> Option<usize> {
        if self.filter.is_empty() {
            return self.list.selected();
        }
        self.matches()
            .get(self.list.selected()?)
            .map(|(index, _)| *index)
    }

    pub(super) fn refilter(&mut self) {
        self.list = ListState::default().with_selected((!self.matches().is_empty()).then_some(0));
        self.reset_preview_selection();
    }

    fn reset_preview_selection(&mut self) {
        self.file = 0;
        self.graph_node = 0;
        self.parent = 0;
        self.scroll = (0, 0);
    }

    pub(super) fn update(&mut self, root: &Path) -> bool {
        let mut changed = false;
        if let Some(load) = &self.load
            && let Some(result) = receive(load)
        {
            self.load = None;
            match result {
                Ok(Items::Commits(incoming, head)) => {
                    if self.paging {
                        if let Some(Items::Commits(existing, _)) = &mut self.items
                            && let Some((anchor, older)) = incoming.split_first()
                            && existing.last() == Some(anchor)
                        {
                            self.last_page = older.len() <= HISTORY_PAGE;
                            existing.extend(incoming.into_iter().skip(1).take(HISTORY_PAGE));
                            if self.list.selected().is_none() && !self.matches().is_empty() {
                                self.list.select(Some(0));
                            }
                        } else {
                            self.page_problem =
                                "History changed; reopen it before loading older entries".into();
                        }
                    } else {
                        self.last_page = incoming.len() <= HISTORY_PAGE;
                        let mut incoming = incoming;
                        incoming.truncate(HISTORY_PAGE);
                        self.items = Some(Items::Commits(incoming, head));
                        self.refilter();
                    }
                }
                Ok(items) => {
                    self.items = Some(items);
                    self.refilter();
                }
                Err(error) if self.paging => self.page_problem = clean(&error.to_string()),
                Err(error) => self.problem = clean(&error.to_string()),
            }
            self.paging = false;
            changed = true;
        }
        let wanted = if self.tags {
            None
        } else {
            self.selection()
                .map(|index| (index, self.file, self.parent))
        };
        if self.request != wanted {
            self.request = wanted;
            self.detail = None;
            self.problem.clear();
            changed = true;
        }
        if let Some((index, file, parent, job)) = &self.preview
            && let Some(result) = receive(job)
        {
            if self.request == Some((*index, *file, *parent)) {
                match result {
                    Ok(detail) => self.detail = Some(detail),
                    Err(error) => self.problem = clean(&error.to_string()),
                }
                changed = true;
            }
            self.preview = None;
        }
        if self.preview.is_none()
            && self.detail.is_none()
            && self.problem.is_empty()
            && let Some((index, file, parent)) = self.request
        {
            let (send, job) = mpsc::channel();
            let root = root.to_owned();
            match &self.items {
                Some(Items::Commits(items, _)) => {
                    let oid = items[index].oid.clone();
                    let parent = (parent != 0).then_some(parent);
                    thread::spawn(move || {
                        let result = history::commit_files(&root, &oid, parent).and_then(|files| {
                            let patch = files
                                .get(file)
                                .map(|file| history::commit_diff(&root, &oid, parent, file))
                                .transpose()?;
                            Ok(Detail::Files {
                                files,
                                patch: patch.as_deref().map(diff::parse),
                            })
                        });
                        let _ = send.send(result);
                    });
                }
                Some(Items::Branches(items)) => {
                    let tip = items[index].oid.clone();
                    thread::spawn(move || {
                        let result = history::commits(&root, Some(&tip), 300).map(|commits| {
                            let rows = graph_rows(&commits);
                            Detail::Graph { commits, rows }
                        });
                        let _ = send.send(result);
                    });
                }
                Some(Items::Stashes(items, _)) => {
                    let stash = items[index].clone();
                    thread::spawn(move || {
                        let result = history::stash_files(&root, &stash).and_then(|files| {
                            let patch = files
                                .get(file)
                                .map(|file| history::stash_diff(&root, &stash, file))
                                .transpose()?;
                            Ok(Detail::Files {
                                files,
                                patch: patch.as_deref().map(diff::parse),
                            })
                        });
                        let _ = send.send(result);
                    });
                }
                Some(Items::Tags(_)) | None => return changed,
            }
            self.preview = Some((index, file, parent, job));
        }
        changed
    }

    pub(super) fn move_selection(&mut self, forward: bool) {
        if self.focus {
            match &self.detail {
                Some(Detail::Graph { rows, .. }) => {
                    self.graph_node = step(self.graph_node, rows.len(), forward)
                }
                Some(Detail::Files {
                    patch: Some(patch), ..
                }) => {
                    self.scroll.0 = step(
                        usize::from(self.scroll.0),
                        patch.unified.len().max(patch.split.len()),
                        forward,
                    )
                    .min(u16::MAX as usize) as u16;
                }
                _ => {}
            }
        } else {
            let count = self.matches().len();
            if count != 0 {
                self.list.select(Some(step(
                    self.list.selected().unwrap_or(0),
                    count,
                    forward,
                )));
            }
            self.reset_preview_selection();
        }
    }

    pub(super) fn move_horizontal(&mut self, forward: bool) {
        if self.focus {
            self.scroll.1 = if forward {
                self.scroll.1.saturating_add(1)
            } else {
                self.scroll.1.saturating_sub(1)
            };
        }
    }

    pub(super) fn file(&mut self, forward: bool) {
        if let Some(Detail::Files { files, .. }) = &self.detail {
            self.file = step(self.file, files.len(), forward);
            self.scroll = (0, 0);
        }
    }

    pub(super) fn jump_hunk(&mut self, layout: DiffLayout, forward: bool) {
        if let Some(Detail::Files {
            patch: Some(patch), ..
        }) = &self.detail
        {
            jump_hunk(patch, layout, &mut self.scroll.0, forward);
        }
    }

    pub(super) fn cycle_parent(&mut self) {
        if let Some(index) = self.selection()
            && let Some(Items::Commits(items, _)) = &self.items
        {
            let count = items[index].parents.len();
            if count > 1 {
                self.parent = self.parent % count + 1;
                self.file = 0;
                self.scroll = (0, 0);
            }
        }
    }
    pub(super) fn toggle_mark(&mut self) {
        if let Some(index) = self.selection()
            && let Some(Items::Commits(items, _)) = &self.items
        {
            let oid = &items[index].oid;
            if let Some(position) = self.selected.iter().position(|item| item == oid) {
                self.selected.remove(position);
            } else {
                self.selected.push(oid.clone());
            }
        }
    }

    pub(super) fn branch_target(&self) -> Option<Branch> {
        let Some(Items::Branches(branches)) = &self.items else {
            return None;
        };
        if self.focus {
            return None;
        }
        branches.get(self.selection()?).cloned()
    }

    pub(super) fn revision_target(&self) -> Option<String> {
        let index = self.selection()?;
        let id = match self.items.as_ref()? {
            Items::Commits(commits, _) => &commits.get(index)?.oid,
            Items::Branches(_) if self.focus => {
                if self.request != Some((index, self.file, self.parent)) {
                    return None;
                }
                let Some(Detail::Graph { commits, .. }) = &self.detail else {
                    return None;
                };
                &commits.get(self.graph_node)?.oid
            }
            Items::Branches(branches) => &branches.get(index)?.oid,
            Items::Tags(tags) => &tags.get(index)?.oid,
            Items::Stashes(..) => return None,
        };
        Some(id.clone())
    }

    pub(super) fn selected_tag(&self) -> Option<Tag> {
        let Some(Items::Tags(tags)) = &self.items else {
            return None;
        };
        tags.get(self.selection()?).cloned()
    }

    pub(super) fn selected_stash(&self) -> Option<Stash> {
        let Some(Items::Stashes(stashes, _)) = &self.items else {
            return None;
        };
        stashes.get(self.selection()?).cloned()
    }

    pub(super) fn revert_action(&self, branch: &str) -> Result<Action, &'static str> {
        let Some(Items::Commits(commits, Some(head))) = &self.items else {
            return Err("A checked-out branch and selected commit are required");
        };
        if branch == "(detached)" {
            return Err("Check out a local branch before reverting");
        }
        let item = self
            .selection()
            .and_then(|index| commits.get(index))
            .ok_or("Select a commit to revert")?;
        let oid = item.oid.clone();
        let mainline = if item.parents.len() > 1 {
            let parent = self
                .parent
                .checked_sub(1)
                .and_then(|index| item.parents.get(index))
                .ok_or("Press m to choose a mainline parent before reverting a merge")?;
            Some((self.parent, parent.clone()))
        } else {
            None
        };
        let mut title = format!("Revert commit {oid}\nOn branch {branch} at {head}");
        if let Some((number, parent)) = &mainline {
            title.push_str(&format!("\nMainline parent {number}: {parent}"));
        }
        let branch = branch.to_owned();
        let head = head.clone();
        Ok(Action {
            title,
            input: false,
            run: Box::new(move |root, _| {
                history::revert(
                    root,
                    &branch,
                    &head,
                    &oid,
                    mainline
                        .as_ref()
                        .map(|(number, parent)| (*number, parent.as_str())),
                )
            }),
        })
    }

    pub(super) fn local_branch(&self) -> Option<(String, String)> {
        let Some(Items::Branches(branches)) = &self.items else {
            return None;
        };
        let branch = branches.get(self.selection()?)?;
        (!branch.remote).then(|| Some((branch.name.to_str()?.to_owned(), branch.oid.clone())))?
    }

    pub(super) fn edit_target(&self) -> Option<(String, String)> {
        if !matches!(self.history, HistorySource::Head) {
            return None;
        }
        let Some(Items::Commits(commits, _)) = &self.items else {
            return None;
        };
        Some((
            commits.get(self.selection()?)?.oid.clone(),
            commits.first()?.oid.clone(),
        ))
    }

    pub(super) fn action(&self, key: char, layout: DiffLayout, branch: &str) -> Option<Action> {
        let index = self.selection()?;
        match self.items.as_ref()? {
            Items::Commits(commits, _) => {
                let item = &commits[index];
                if matches!(key, 'R' | 'S') {
                    if !matches!(self.history, HistorySource::Head) {
                        return None;
                    }
                    let branch = branch.to_owned();
                    let tip = commits.first()?.oid.clone();
                    let selected = self.selected.clone();
                    if key == 'S' && selected.len() < 2 {
                        return None;
                    }
                    let id = item.oid.clone();
                    let targets = if key != 'S' {
                        short(&id).to_owned()
                    } else {
                        selected
                            .iter()
                            .map(|id| short(id))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    return Some(Action {
                        title: format!(
                            "{} on {}\nCommits: {targets}\nRecovery: refs/sindri/recovery/{tip}{}",
                            if key == 'R' {
                                "Reword commit"
                            } else {
                                "Squash marked commits"
                            },
                            clean(&branch),
                            if key == 'R' {
                                "\nEnter the new message"
                            } else {
                                ""
                            }
                        ),
                        input: key == 'R',
                        run: Box::new(move |root, message| {
                            let action = if key == 'R' {
                                crate::rewrite::Operation::Reword {
                                    commit: id,
                                    message,
                                }
                            } else {
                                crate::rewrite::Operation::Squash { commits: selected }
                            };
                            action.run(root, &branch, &tip)
                        }),
                    });
                }
                if key == 'p' {
                    let ids = if self.selected.is_empty() {
                        vec![item.oid.clone()]
                    } else {
                        self.selected.clone()
                    };
                    let mainline = (ids.len() == 1
                        && item.parents.len() > 1
                        && self.parent != 0
                        && ids[0] == item.oid)
                        .then_some(self.parent);
                    let title = format!(
                        "Cherry-pick in this order:\n{}",
                        ids.iter()
                            .map(|oid| short(oid))
                            .collect::<Vec<_>>()
                            .join(" → ")
                    );
                    return Some(Action {
                        title,
                        input: false,
                        run: Box::new(move |root, _| {
                            history::cherry_pick(
                                root,
                                &ids.iter().map(String::as_str).collect::<Vec<_>>(),
                                mainline,
                            )
                        }),
                    });
                }
                if matches!(key, 'a' | 'A')
                    && let Some(Detail::Files {
                        files,
                        patch: Some(patch),
                    }) = &self.detail
                {
                    let file = files.get(self.file)?.clone();
                    let oid = item.oid.clone();
                    let parent = (self.parent != 0).then_some(self.parent);
                    let hunk = if key == 'A' {
                        Some(selected_hunk(patch, layout, self.scroll.0)?.0)
                    } else {
                        None
                    };
                    let shown = patch.raw.clone();
                    let part = hunk.map_or_else(
                        || "file".to_owned(),
                        |number| format!("hunk {}", number + 1),
                    );
                    return Some(Action {
                        title: format!(
                            "Apply {part} as unstaged changes:\n{}",
                            status::display(file.path.as_os_str().as_bytes())
                        ),
                        input: false,
                        run: Box::new(move |root, _| {
                            history::apply_commit_file(root, &oid, parent, &file, &shown, hunk)
                        }),
                    });
                }
                commit_action(&item.oid, key)
            }
            Items::Branches(branches) => {
                let branch = branches[index].clone();
                if self.focus {
                    return commit_action(&self.revision_target()?, key);
                }
                let label = status::display(branch.name.as_bytes());
                match key {
                    'o' if branch.remote => Some(Action {
                        title: format!("Create local tracking branch for {label}"),
                        input: true,
                        run: Box::new(move |root, name| {
                            history::create_tracking_branch(root, &name, &branch)
                        }),
                    }),
                    'o' => Some(Action {
                        title: format!("Switch to branch {label}"),
                        input: false,
                        run: Box::new(move |root, _| history::checkout_branch(root, &branch)),
                    }),
                    'd' if !branch.remote && !branch.current && !branch.checked_out => {
                        Some(Action {
                            title: format!("Delete local branch {label} if merged"),
                            input: false,
                            run: Box::new(move |root, _| history::delete_branch(root, &branch)),
                        })
                    }
                    _ => commit_action(&branch.oid, key),
                }
            }
            Items::Stashes(stashes, snapshot) if matches!(key, 'a' | 'p' | 'd') => {
                let stash = stashes[index].clone();
                let snapshot = snapshot.clone();
                let operation = match key {
                    'p' => "Pop",
                    'd' => "Drop",
                    _ => "Apply (keep entry)",
                };
                Some(Action {
                    title: format!(
                        "{operation} stash {} ({})\n{}",
                        stash.selector,
                        short(&stash.oid),
                        clean(&stash.subject)
                    ),
                    input: false,
                    run: Box::new(move |root, _| {
                        if key == 'a' {
                            return history::apply_stash(root, &stash);
                        }
                        let snapshot = snapshot.ok_or_else(|| {
                            io::Error::other("Exact removal unavailable for this stash backend")
                        })?;
                        crate::stash::remove(root, &stash, &snapshot, key == 'p')
                    }),
                })
            }
            _ => None,
        }
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame,
        left: Rect,
        right: Rect,
        layout: DiffLayout,
        tab: Tab,
    ) {
        let title = if self.tags {
            "Branches · Tags".to_owned()
        } else if tab == Tab::Commits {
            match &self.history {
                HistorySource::Head => tab.label().to_owned(),
                HistorySource::Reflog => "Commits · HEAD reflog".into(),
                HistorySource::Ref(value) => format!("Commits · ref: {}", clean(value)),
                HistorySource::Path(value) => format!("Commits · path: {}", clean(value)),
                HistorySource::Author(value) => format!("Commits · author: {}", clean(value)),
                HistorySource::Message(value) => format!("Commits · message: {}", clean(value)),
                HistorySource::Oid(value) => format!("Commits · object ID: {}", clean(value)),
            }
        } else {
            tab.label().to_owned()
        };
        let mut list = super::theme::bordered().title(title);
        if self.paging {
            list = list.title_bottom("Loading older entries…");
        } else if !self.page_problem.is_empty() {
            list = list.title_bottom(self.page_problem.as_str());
        }
        let rows: Vec<_> = self
            .matches()
            .into_iter()
            .map(|(_, label)| clean(&label))
            .collect();
        if rows.is_empty() {
            let text = if self.load.is_some() {
                "Loading…"
            } else if self.filter.is_empty() {
                "No entries"
            } else {
                "No matches in loaded entries"
            };
            frame.render_widget(Paragraph::new(text).block(list), left);
        } else {
            frame.render_stateful_widget(
                List::new(rows)
                    .block(list)
                    .highlight_symbol("› ")
                    .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                left,
                &mut self.list,
            );
        }
        let selected = self.selection();
        let title = match (&self.items, selected) {
            (Some(Items::Commits(items, _)), Some(index)) => format!(
                " {} · {} · {} · parent {}{} ",
                short(&items[index].oid),
                clean(&items[index].author),
                clean(&items[index].date),
                self.parent.max(1),
                if self.parent == 0 { "" } else { " (mainline)" },
            ),
            (Some(Items::Stashes(items, _)), Some(index)) => format!(
                " {} · {} ",
                clean(&items[index].selector),
                clean(&items[index].date)
            ),
            (Some(Items::Tags(_)), _) => " Tag reference ".into(),
            _ => " Commit graph ".into(),
        };
        let block = super::theme::bordered().title(title);
        let body = block.inner(right);
        frame.render_widget(block, right);
        match &self.detail {
            Some(Detail::Files { files, patch }) => {
                let [file_line, body] =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(body);
                let heading = files.get(self.file).map_or_else(
                    || "No changed files".into(),
                    |file| {
                        let path = status::display(file.path.as_os_str().as_bytes());
                        let old = file
                            .original
                            .as_ref()
                            .map(|path| {
                                format!(" ← {}", status::display(path.as_os_str().as_bytes()))
                            })
                            .unwrap_or_default();
                        format!(
                            "File {}/{} · {} {path}{old}",
                            self.file + 1,
                            files.len(),
                            file.status
                        )
                    },
                );
                frame.render_widget(Paragraph::new(heading), file_line);
                if let Some(patch) = patch {
                    draw_patch(frame, body, patch, layout, self.scroll);
                    if tab == Tab::Commits && self.focus {
                        highlight_hunk(frame, body, patch, layout, self.scroll.0);
                    }
                }
            }
            Some(Detail::Graph { rows, .. }) => draw_graph(
                frame,
                body,
                rows,
                self.graph_node,
                self.focus,
                self.scroll.1,
            ),
            None => {
                if let (Some(Items::Tags(tags)), Some(index)) = (&self.items, selected) {
                    let tag = &tags[index];
                    let reference = status::display(tag.reference.as_bytes());
                    frame.render_widget(
                        Paragraph::new(format!("{reference}\n{}", tag.oid))
                            .wrap(Wrap { trim: false }),
                        body,
                    );
                    return;
                }
                let text = if !self.problem.is_empty() {
                    &self.problem
                } else if self.preview.is_some() || self.load.is_some() {
                    "Loading…"
                } else {
                    "No preview"
                };
                frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), body);
            }
        }
    }
}

pub(super) fn graph_rows(commits: &[Commit]) -> Vec<String> {
    history::graph(commits)
        .into_iter()
        .zip(commits)
        .map(|(row, commit)| {
            let mut text = String::new();
            for lane in 0..row.before.len().max(row.after.len()).max(row.lane + 1) {
                text.push_str(if lane == row.lane {
                    "● "
                } else if lane < row.before.len().min(row.after.len()) {
                    "│ "
                } else {
                    "╲ "
                });
            }
            text.push_str(short(&commit.oid));
            text.push(' ');
            text.push_str(&commit.subject);
            for (i, parent) in commit.parents.iter().enumerate() {
                text.push_str(if i == 0 { "  ← " } else { ", " });
                text.push_str(short(parent));
            }
            clean(&text)
        })
        .collect()
}

pub(super) fn draw_graph(
    frame: &mut Frame,
    body: Rect,
    rows: &[String],
    node: usize,
    focused: bool,
    horizontal: u16,
) {
    if rows.is_empty() {
        frame.render_widget(Paragraph::new("No commits"), body);
        return;
    }
    let offset = node.saturating_sub(usize::from(body.height.saturating_sub(1)));
    let visible: Vec<_> = rows
        .iter()
        .enumerate()
        .skip(offset)
        .take(usize::from(body.height))
        .map(|(i, row)| {
            let line = Line::from(row.as_str());
            if focused && i == node {
                line.style(Style::new().add_modifier(Modifier::REVERSED))
            } else {
                line
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(visible).scroll((0, horizontal)), body);
}

fn commit_action(oid: &str, key: char) -> Option<Action> {
    let target = oid.to_owned();
    let label = short(oid);
    match key {
        'o' => Some(Action {
            title: format!("Checkout {label} as detached HEAD"),
            input: false,
            run: Box::new(move |root, _| history::checkout_commit(root, &target)),
        }),
        'b' => Some(Action {
            title: format!("Create branch at {label}"),
            input: true,
            run: Box::new(move |root, name| history::create_branch(root, &name, &target)),
        }),
        't' => Some(Action {
            title: format!("Create tag at {label}"),
            input: true,
            run: Box::new(move |root, name| history::create_tag(root, &name, &target)),
        }),
        _ => None,
    }
}

fn receive<T>(job: &Receiver<io::Result<T>>) -> Option<io::Result<T>> {
    match job.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(io::Error::other("Git worker stopped"))),
    }
}

fn patch_rows(patch: &diff::Patch, layout: DiffLayout) -> impl Iterator<Item = &str> {
    let (unified, split) = if layout == DiffLayout::Unified {
        (patch.unified.as_slice(), &[][..])
    } else {
        (&[][..], patch.split.as_slice())
    };
    unified
        .iter()
        .map(String::as_str)
        .chain(split.iter().map(|row| row.0.as_str()))
}

fn hunk_rows(patch: &diff::Patch, layout: DiffLayout) -> impl Iterator<Item = usize> {
    patch_rows(patch, layout)
        .enumerate()
        .filter_map(|(row, line)| (hunk_boundary(line) == Some(true)).then_some(row))
}

pub(super) fn selected_hunk(
    patch: &diff::Patch,
    layout: DiffLayout,
    top: u16,
) -> Option<(usize, Range<usize>)> {
    let mut hunks = hunk_rows(patch, layout).enumerate().peekable();
    let (mut index, mut start) = hunks.next()?;
    while hunks
        .peek()
        .is_some_and(|&(_, row)| row <= usize::from(top))
    {
        (index, start) = hunks.next()?;
    }
    let end = start
        + 1
        + patch_rows(patch, layout)
            .skip(start + 1)
            .take_while(|line| hunk_boundary(line).is_none())
            .count();
    Some((index, start..end))
}

pub(super) fn jump_hunk(patch: &diff::Patch, layout: DiffLayout, top: &mut u16, forward: bool) {
    let mut hunks = hunk_rows(patch, layout);
    let Some(first) = hunks.next() else { return };
    let current = usize::from(*top).max(first);
    let target = if forward {
        hunks.find(|&row| row > current)
    } else {
        let mut previous = None;
        let mut selected = first;
        for row in hunks.take_while(|&row| row <= current) {
            previous = Some(selected);
            selected = row;
        }
        previous
    };
    if let Some(row) = target {
        *top = row.min(usize::from(u16::MAX)) as u16;
    }
}

pub(super) fn highlight_hunk(
    frame: &mut Frame,
    area: Rect,
    patch: &diff::Patch,
    layout: DiffLayout,
    top: u16,
) {
    let Some((_, selected)) = selected_hunk(patch, layout, top) else {
        return;
    };
    let start = selected.start.saturating_sub(usize::from(top));
    let end = selected.end.saturating_sub(usize::from(top));
    let mut highlight = |pane: Rect| {
        let end = end.min(usize::from(pane.height));
        if start < end {
            frame.buffer_mut().set_style(
                Rect::new(
                    pane.x,
                    pane.y + start as u16,
                    pane.width,
                    (end - start) as u16,
                ),
                Style::new().add_modifier(Modifier::REVERSED),
            );
        }
    };
    if layout == DiffLayout::Unified {
        highlight(area);
    } else {
        for pane in split_panes(area) {
            highlight(super::theme::bordered().inner(pane));
        }
    }
}

fn split_panes(area: Rect) -> [Rect; 2] {
    Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area)
}

pub(super) fn draw_patch(
    frame: &mut Frame,
    area: Rect,
    patch: &diff::Patch,
    layout: DiffLayout,
    scroll: (u16, u16),
) {
    let start = usize::from(scroll.0);
    let visible = usize::from(area.height);
    if layout == DiffLayout::Unified {
        // File headers also start with +/-; only color markers inside a hunk.
        let mut in_hunk = patch.unified[..start.min(patch.unified.len())]
            .iter()
            .rev()
            .find_map(|line| hunk_boundary(line))
            .unwrap_or(false);
        let lines: Vec<_> = patch
            .unified
            .iter()
            .skip(start)
            .take(visible)
            .map(|line| {
                in_hunk = hunk_boundary(line).unwrap_or(in_hunk);
                diff_line(line, if in_hunk { line.bytes().next() } else { None })
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).scroll((0, scroll.1)), area);
    } else {
        let [left, right] = split_panes(area);
        for (column, bounds) in [(0, left), (1, right)] {
            let title = if column == 0 { " Before " } else { " After " };
            let lines: Vec<_> = patch
                .split
                .iter()
                .skip(start)
                .take(visible)
                .map(|(left, right)| {
                    let line = if column == 0 { left } else { right };
                    let marker = line
                        .trim_start_matches(' ')
                        .split_once(' ')
                        .filter(|(number, _)| number.bytes().all(|byte| byte.is_ascii_digit()))
                        .and_then(|(_, rest)| rest.bytes().next());
                    diff_line(line, marker)
                })
                .collect();
            frame.render_widget(
                Paragraph::new(lines)
                    .block(super::theme::bordered().title(title))
                    .scroll((0, scroll.1)),
                bounds,
            );
        }
    }
}

fn hunk_boundary(line: &str) -> Option<bool> {
    if line.starts_with("@@ ") {
        Some(true)
    } else if line.starts_with("diff --git ") {
        Some(false)
    } else {
        None
    }
}

fn diff_line(line: &str, marker: Option<u8>) -> Line<'_> {
    match marker {
        Some(b'-') => Line::styled(line, Style::new().fg(Color::Red)),
        Some(b'+') => Line::styled(line, Style::new().fg(Color::Green)),
        _ => Line::from(line),
    }
}

fn clean(text: &str) -> String {
    status::display(text.as_bytes())
}
fn short(oid: &str) -> &str {
    oid.get(..12).unwrap_or(oid)
}
fn step(current: usize, count: usize, forward: bool) -> usize {
    if forward {
        current.saturating_add(1).min(count.saturating_sub(1))
    } else {
        current.saturating_sub(1)
    }
}

#[cfg(test)]
mod diff_preview_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn only_changed_lines_are_colored_in_both_layouts() {
        let patch = diff::parse(
            b"diff --git a/example b/example\n--- a/example\n+++ b/example\n@@ -1,2 +1,2 @@\n--- removed\n+++ added\n unchanged\n",
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        for layout in [DiffLayout::Unified, DiffLayout::SideBySide] {
            terminal
                .draw(|frame| draw_patch(frame, frame.area(), &patch, layout, (0, 0)))
                .unwrap();
            let buffer = terminal.backend().buffer();
            for (text, color) in [
                ("--- a/example", Color::Reset),
                ("+++ b/example", Color::Reset),
                ("-- removed", Color::Red),
                ("++ added", Color::Green),
                ("unchanged", Color::Reset),
            ] {
                let actual = buffer.content().chunks(100).find_map(|row| {
                    let line: String = row.iter().map(|cell| cell.symbol()).collect();
                    let at = line.find(text)?;
                    Some(row[line[..at].chars().count()].fg)
                });
                assert_eq!(actual, Some(color), "{text}");
            }
        }
    }

    #[test]
    fn jumping_hunks_moves_the_visible_highlight_in_both_layouts() {
        let patch = diff::parse(
            b"diff --git a/example b/example\n--- a/example\n+++ b/example\n@@ -1,2 +1 @@\n-first-old\n-first-extra\n+first-new\n@@ -20 +19 @@\n-second-old\n+second-new\n",
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        for layout in [DiffLayout::Unified, DiffLayout::SideBySide] {
            let mut top = 0;
            let mut render = |top, active: [&str; 2], inactive: [&str; 2], visible: bool| {
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        draw_patch(frame, area, &patch, layout, (top, 0));
                        highlight_hunk(frame, area, &patch, layout, top);
                    })
                    .unwrap();
                let highlight = |text: &str| {
                    terminal
                        .backend()
                        .buffer()
                        .content()
                        .chunks(100)
                        .find_map(|row| {
                            let line: String = row.iter().map(|cell| cell.symbol()).collect();
                            let at = line.find(text)?;
                            let cell = line[..at].chars().count();
                            Some(row[cell].modifier.contains(Modifier::REVERSED))
                        })
                };
                for text in active {
                    assert_eq!(highlight(text), Some(true), "{text}");
                }
                for text in inactive {
                    assert_eq!(highlight(text), visible.then_some(false), "{text}");
                }
            };
            let first = ["first-old", "first-new"];
            let second = ["second-old", "second-new"];
            render(top, first, second, true);
            jump_hunk(&patch, layout, &mut top, true);
            render(top, second, first, false);
            jump_hunk(&patch, layout, &mut top, false);
            render(top, first, second, true);
        }
    }
}
