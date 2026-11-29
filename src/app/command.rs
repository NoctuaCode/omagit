use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

use ratatui::{
    crossterm::event::KeyCode,
    style::{Modifier, Style},
    text::Line,
    widgets::{List, ListState, Paragraph},
    Frame,
};

use super::{fuzzy_match, hosted, picker_popup, popup, App, Editor, Mode};
use crate::{
    history::{self, Branch},
    status,
    worktree::{self, PushTarget},
};

pub(super) struct CommandPopup {
    step: Step,
    input: String,
    problem: String,
    confirmation: super::Confirmation,
}

type AppAction = Box<dyn FnOnce(&mut App) + Send>;
type InputAction = Box<dyn FnOnce(&mut App, String) + Send>;
type ChoiceAction = Box<dyn FnOnce(&mut App, usize) + Send>;

const COMMANDS: [(&str, &str); 9] = [
    ("host", "Choose a host, then a project"),
    ("project", "Choose a project on the current host"),
    ("clone", "Clone to a chosen directory"),
    ("init", "Initialize a chosen directory"),
    ("fetch", "Refresh from the default Git remote"),
    ("pull", "Pull with optional flags"),
    ("push", "Push with optional flags"),
    ("worktree", "Choose a branch and destination"),
    ("settings", "Edit Sindri configuration"),
];

fn command_parts(input: &str) -> (&str, &str) {
    let input = input.trim();
    let (query, flags) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    (query, flags.trim())
}

fn matching_commands(query: &str) -> impl Iterator<Item = (&'static str, &'static str)> + Clone {
    let query = query.to_ascii_lowercase();
    COMMANDS
        .iter()
        .copied()
        .filter(move |(name, _)| fuzzy_match(name, &query))
}

enum Step {
    Command(ListState),
    Waiting(&'static str, Receiver<io::Result<Step>>),
    Pull,
    Push(PushTarget),
    ConfirmPush(PushTarget, Vec<&'static str>),
    Branches(Vec<Branch>, ListState),
    Worktree(Branch, PathBuf),
    Notice(String),
    Input(&'static str, bool, InputAction),
    Choices(&'static str, Vec<String>, ListState, ChoiceAction),
    ConfirmProject(String, PathBuf, super::browse::Run),
    Read(&'static str, Vec<String>, (u16, u16)),
    Ready(AppAction),
}

impl CommandPopup {
    fn new(step: Step) -> Self {
        Self {
            step,
            input: String::new(),
            problem: String::new(),
            confirmation: super::Confirmation::default(),
        }
    }

    pub(super) fn notice(message: String) -> Self {
        Self::new(Step::Notice(message))
    }

    fn wait(
        &mut self,
        label: &'static str,
        run: impl FnOnce() -> io::Result<Step> + Send + 'static,
    ) {
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(run());
        });
        self.step = Step::Waiting(label, receive);
    }

    pub(super) fn update(&mut self) -> bool {
        let Step::Waiting(_, receive) = &self.step else {
            return false;
        };
        self.step = match receive.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Step::Notice("Git worker stopped".into()),
            Ok(Err(error)) => Step::Notice(status::display(error.to_string().as_bytes())),
            Ok(Ok(step)) => step,
        };
        true
    }

    fn flags(&self, allowed: &[&'static str]) -> Result<Vec<&'static str>, String> {
        self.input
            .split_whitespace()
            .map(|flag| {
                allowed
                    .iter()
                    .copied()
                    .find(|option| *option == flag)
                    .ok_or_else(|| format!("Unsupported flag: {flag}"))
            })
            .collect()
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame,
        launch: &Path,
        root: Option<&Path>,
        sync: &str,
    ) {
        let hint = "Enter Continue · Esc Cancel";
        let text = match &mut self.step {
            Step::Command(list) => {
                let [input, results, footer] = picker_popup(frame, " Commands ");
                frame.render_widget(Paragraph::new(format!(":{}", self.input)), input);
                let rows = matching_commands(command_parts(&self.input).0);
                if rows.clone().next().is_none() {
                    frame.render_widget(Paragraph::new("No matching commands"), results);
                } else {
                    frame.render_stateful_widget(
                        List::new(
                            rows.map(|(name, description)| format!("{name:9} {description}")),
                        )
                        .highlight_symbol("› ")
                        .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                        results,
                        list,
                    );
                }
                frame.render_widget(
                    Paragraph::new(self.footer("↑/↓ or Ctrl-P/N · Enter Run · Esc Cancel")),
                    footer,
                );
                return;
            }
            Step::Waiting(label, _) => (" Git command ", format!("{label}\n\nEsc Cancel")),
            Step::Pull => (
                " Git pull ",
                format!(
                    "{}\n{sync}\nDefaults: fast-forward only; do not stash automatically.\nSupported flags: {}\n\n> {}\n\n{}",
                    path_label(root.unwrap()),
                    worktree::PULL_FLAGS.join(" "),
                    self.input,
                    self.footer("Enter Pull · Esc Cancel")
                ),
            ),
            Step::Push(target) => (
                " Git push ",
                format!(
                    "{}\n{sync}\n{}\nSupported flags: {}\n\n> {}\n\n{}",
                    path_label(root.unwrap()),
                    target.label(),
                    worktree::PUSH_FLAGS.join(" "),
                    self.input,
                    self.footer(hint)
                ),
            ),
            Step::ConfirmPush(target, flags) => {
                self.confirmation.draw(
                    frame,
                    " Confirm Git push ",
                    format!(
                        "{}\n{sync}\n{}\nFlags: {}",
                        path_label(root.unwrap()),
                        target.label(),
                        if flags.is_empty() {
                            "(none)".into()
                        } else {
                            flags.join(" ")
                        },
                    ),
                    if flags.contains(&"--dry-run") {
                        "Enter Dry run"
                    } else {
                        "Enter Push"
                    },
                );
                return;
            }
            Step::Branches(branches, list) => {
                let [input, results, footer] = picker_popup(frame, " Start worktree from branch ");
                frame.render_widget(
                    Paragraph::new(format!("Fuzzy find > {}", self.input)),
                    input,
                );
                let rows: Vec<_> = matching_branches(branches, &self.input)
                    .map(|(_, branch)| branch_label(branch))
                    .collect();
                if rows.is_empty() {
                    frame.render_widget(
                        Paragraph::new(if branches.is_empty() {
                            "No branches with commits"
                        } else {
                            "No matching branches"
                        }),
                        results,
                    );
                } else {
                    frame.render_stateful_widget(
                        List::new(rows)
                            .highlight_symbol("› ")
                            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                        results,
                        list,
                    );
                }
                frame.render_widget(
                    Paragraph::new("↑/↓ or Ctrl-P/N · Enter Select · Esc Cancel"),
                    footer,
                );
                return;
            }
            Step::Worktree(branch, default) => {
                let entered;
                let path = if self.input.is_empty() {
                    default.as_path()
                } else {
                    entered = launch.join(&self.input);
                    entered.as_path()
                };
                (
                    " Create detached worktree ",
                    format!(
                        "Start: {} · {}\nDestination: {}\n\nPath (absolute or relative to launch directory):\n> {}\n\nEnter Create · Esc Cancel",
                        branch_label(branch),
                        &branch.oid[..12],
                        path_label(path),
                        self.input
                    ),
                )
            }
            Step::Notice(message) => (
                " Command result ",
                format!("{message}\n\nEnter or Esc Close"),
            ),
            Step::Input(title, hidden, _) => (
                *title,
                if *hidden {
                    format!(
                        "> {}\n\nEnter Continue · Esc Cancel",
                        "•".repeat(self.input.chars().count().min(48))
                    )
                } else {
                    format!("> {}\n\nEnter Continue · Esc Cancel", self.input)
                },
            ),
            Step::ConfirmProject(text, _, _) => {
                self.confirmation.draw(
                    frame,
                    " Confirm project destination ",
                    text.clone(),
                    "Enter Apply",
                );
                return;
            }
            Step::Choices(title, items, list, _) => {
                let [input, results, footer] = picker_popup(frame, *title);
                frame.render_widget(
                    Paragraph::new(format!("Fuzzy find > {}", self.input)),
                    input,
                );
                let query = self.input.to_lowercase();
                let rows = items
                    .iter()
                    .filter(|label| fuzzy_match(label, &query))
                    .map(String::as_str);
                if rows.clone().next().is_none() {
                    frame.render_widget(Paragraph::new("No matching entries"), results);
                } else {
                    frame.render_stateful_widget(
                        List::new(rows)
                            .highlight_symbol("› ")
                            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                        results,
                        list,
                    );
                }
                frame.render_widget(
                    Paragraph::new("↑/↓ or Ctrl-P/N · Enter Select · Esc Cancel"),
                    footer,
                );
                return;
            }
            Step::Read(title, lines, scroll) => {
                let screen = frame.area();
                let area = super::centered(
                    screen,
                    screen.width.saturating_sub(6),
                    screen.height.saturating_sub(4),
                );
                let block = super::theme::bordered()
                    .title(*title)
                    .title_bottom(" j/k or ↑/↓ Scroll · h/l Pan · Esc Close ");
                let height = usize::from(block.inner(area).height);
                let text: Vec<Line<'_>> = lines
                    .iter()
                    .skip(usize::from(scroll.0))
                    .take(height)
                    .map(|line| Line::from(line.as_str()))
                    .collect();
                frame.render_widget(ratatui::widgets::Clear, area);
                frame.render_widget(
                    Paragraph::new(text).scroll((0, scroll.1)).block(block),
                    area,
                );
                return;
            }
            Step::Ready(_) => return,
        };
        popup(frame, text.0, text.1);
    }

    fn footer(&self, hint: &str) -> String {
        if self.problem.is_empty() {
            hint.into()
        } else {
            format!("{}\n{hint}", self.problem)
        }
    }
}

fn matching_branches<'a>(
    branches: &'a [Branch],
    input: &str,
) -> impl Iterator<Item = (usize, &'a Branch)> {
    let query = input.to_lowercase();
    branches
        .iter()
        .enumerate()
        .filter(move |(_, branch)| fuzzy_match(&branch.name.to_string_lossy(), &query))
}

fn default_worktree_path(launch: &Path, root: &Path, branch: &Branch) -> PathBuf {
    let parent = if launch.starts_with(root) {
        root.parent().unwrap_or(launch)
    } else {
        launch
    };
    let mut name = root
        .file_name()
        .unwrap_or(OsStr::new("worktree"))
        .to_os_string();
    for part in branch.name.as_bytes().split(|&byte| byte == b'/') {
        name.push("-");
        name.push(OsStr::from_bytes(part));
    }
    parent.join(name)
}

fn branch_label(branch: &Branch) -> String {
    let name = status::display(branch.name.as_bytes());
    if branch.remote {
        format!("{name} · remote")
    } else {
        name
    }
}

fn path_label(path: &Path) -> String {
    status::display(path.as_os_str().as_bytes())
}

impl App {
    pub(super) fn open_command(&mut self) {
        self.command = Some(CommandPopup::new(Step::Command(ListState::default())));
    }

    pub(super) fn start_binding_command(&mut self, name: &str) {
        let mut command =
            CommandPopup::new(Step::Command(ListState::default().with_selected(Some(0))));
        command.input.push_str(name);
        self.command = Some(command);
        self.command_key(KeyCode::Enter);
    }

    pub(super) fn input_binding(
        &mut self,
        title: &'static str,
        run: impl FnOnce(&mut App, String) + Send + 'static,
    ) {
        self.command = Some(CommandPopup::new(Step::Input(title, false, Box::new(run))));
    }

    pub(super) fn secret_binding(
        &mut self,
        title: &'static str,
        run: impl FnOnce(&mut App, String) + Send + 'static,
    ) {
        self.command = Some(CommandPopup::new(Step::Input(title, true, Box::new(run))));
    }

    pub(super) fn choose_binding<T: Send + 'static>(
        &mut self,
        title: &'static str,
        items: Vec<(String, T)>,
        run: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        let (labels, mut values): (Vec<_>, Vec<_>) = items.into_iter().unzip();
        let list = ListState::default().with_selected((!labels.is_empty()).then_some(0));
        self.command = Some(CommandPopup::new(Step::Choices(
            title,
            labels,
            list,
            Box::new(move |app, index| run(app, values.swap_remove(index))),
        )));
    }

    pub(super) fn load_binding<T: Send + 'static>(
        &mut self,
        title: &'static str,
        load: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
        done: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        let Some(root) = self.status.as_ref().map(|status| status.root.clone()) else {
            return;
        };
        let mut command = CommandPopup::new(Step::Command(ListState::default()));
        command.wait(title, move || {
            let data = load(&root)?;
            Ok(Step::Ready(Box::new(move |app| done(app, data))))
        });
        self.command = Some(command);
    }

    pub(super) fn read_binding_choices<T: Send + 'static>(
        &mut self,
        title: &'static str,
        load: impl FnOnce(&Path) -> io::Result<Vec<(String, T)>> + Send + 'static,
        run: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        self.load_binding(title, load, move |app, values| {
            app.choose_binding(title, values, run)
        });
    }

    pub(super) fn read_binding_result(
        &mut self,
        title: &'static str,
        read: impl FnOnce(&Path) -> io::Result<String> + Send + 'static,
    ) {
        self.load_binding(title, read, move |app, text| {
            app.show_binding_result(title, text)
        });
    }

    pub(super) fn show_binding_result(&mut self, title: &'static str, text: String) {
        let lines = text
            .lines()
            .map(|line| status::display(line.as_bytes()))
            .collect();
        self.command = Some(CommandPopup::new(Step::Read(title, lines, (0, 0))));
    }

    pub(super) fn confirm_project(
        &mut self,
        title: String,
        destination: PathBuf,
        run: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
    ) {
        self.command = Some(CommandPopup::new(Step::ConfirmProject(
            title,
            destination,
            Box::new(move |path, _| run(path)),
        )));
    }

    pub(super) fn update_command(&mut self) -> bool {
        if !self.command.as_mut().is_some_and(CommandPopup::update) {
            return false;
        }
        if matches!(
            self.command.as_ref().map(|command| &command.step),
            Some(Step::Ready(_))
        ) {
            let Some(CommandPopup {
                step: Step::Ready(run),
                ..
            }) = self.command.take()
            else {
                unreachable!()
            };
            run(self);
        }
        true
    }

    pub(super) fn fetch_binding(&mut self, all: bool, prune: bool) {
        if prune {
            self.confirm_binding(
                format!(
                    "Fetch {} and prune stale refs in the configured fetch refspecs",
                    if all {
                        "all remotes"
                    } else {
                        "the default remote"
                    }
                ),
                false,
                Box::new(move |root, _| worktree::fetch_options(root, all, true)),
            );
        } else {
            self.git_command("Fetch complete", move |root| {
                worktree::fetch_options(root, all, false)
            });
        }
    }

    pub(super) fn fetch_remote_binding(&mut self) {
        self.read_binding_choices(
            " Fetch from remote ",
            |root| {
                let result = crate::index::checked(status::git(root).arg("remote"))?;
                let names = String::from_utf8(result).map_err(io::Error::other)?;
                Ok(names
                    .lines()
                    .map(|name| (status::display(name.as_bytes()), name.to_owned()))
                    .collect())
            },
            |app, name| {
                app.git_command("Fetch complete", move |root| {
                    worktree::Change::Fetch(name).run(root)
                });
            },
        );
    }

    fn git_command(
        &mut self,
        done: &'static str,
        action: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
    ) {
        let root = self.status.as_ref().unwrap().root.clone();
        self.mutate(root, action);
        self.command_completion = Some(done);
    }

    fn choose_hosted(&mut self, picker: hosted::Hosted) {
        if let Some(current) = self.hosted.replace(picker) {
            self.retained_hosted = Some(current);
        }
    }

    pub(super) fn command_key(&mut self, key: KeyCode) {
        let mut command = self.command.take().unwrap();
        if key == KeyCode::Esc {
            if matches!(command.step, Step::Input(_, true, _)) {
                zeroize::Zeroize::zeroize(&mut command.input);
            }
            return;
        }
        if key == KeyCode::Enter {
            let step = std::mem::replace(&mut command.step, Step::Command(ListState::default()));
            match step {
                Step::Command(list) => {
                    let (query, flags) = command_parts(&command.input);
                    let selected = list
                        .selected()
                        .and_then(|index| matching_commands(query).nth(index));
                    command.step = Step::Command(list);
                    let Some((name, _)) = selected else {
                        self.command = Some(command);
                        return;
                    };
                    if !flags.is_empty() && !matches!(name, "pull" | "push") {
                        command.problem = "Only pull and push take arguments".into();
                    } else {
                        match name {
                            "host" => {
                                let picker = hosted::Hosted::new(
                                    self.launch.clone(),
                                    self.status.as_ref().map(|status| status.root.clone()),
                                    self.layout,
                                );
                                self.choose_hosted(picker);
                                return;
                            }
                            "project" => {
                                if let Some(picker) =
                                    self.hosted.as_ref().and_then(hosted::Hosted::projects)
                                {
                                    self.choose_hosted(picker);
                                } else if self.mode != Mode::Picker {
                                    self.picker();
                                    if let Some(status) = &self.status {
                                        self.hosted = Some(hosted::Hosted::checkout_projects(
                                            self.launch.clone(),
                                            status.root.clone(),
                                            self.layout,
                                        ));
                                    }
                                }
                                return;
                            }
                            "clone" | "init" => {
                                self.repo_binding('o', if name == "clone" { 'c' } else { 'i' });
                                return;
                            }
                            "settings" => {
                                self.editor = Some(Editor::Settings);
                                return;
                            }
                            "fetch" | "pull" | "push" | "worktree" => {
                                if let Some(status) = self.status.as_ref().filter(|_| {
                                    self.hosted.is_none()
                                        && self.mode != Mode::Picker
                                        && self.pending.is_none()
                                }) {
                                    let root = status.root.clone();
                                    command.problem.clear();
                                    command.input = flags.to_owned();
                                    match name {
                                        "fetch" => {
                                            self.git_command("Fetch complete", worktree::fetch);
                                            return;
                                        }
                                        "pull" => command.step = Step::Pull,
                                        "push" => command
                                            .wait("Resolving push target…", move || {
                                                PushTarget::discover(&root).map(Step::Push)
                                            }),
                                        _ => command.wait("Loading branches…", move || {
                                            let mut branches = history::branches(&root)?;
                                            if let Some(i) =
                                                branches.iter().position(|branch| branch.current)
                                            {
                                                branches[..=i].rotate_right(1);
                                            }
                                            let selected = (!branches.is_empty()).then_some(0);
                                            Ok(Step::Branches(
                                                branches,
                                                ListState::default().with_selected(selected),
                                            ))
                                        }),
                                    }
                                    self.command = Some(command);
                                    return;
                                }
                                command.problem =
                                    "Open a local checkout to run this Git command".into();
                            }
                            _ => unreachable!("unhandled command: {name}"),
                        }
                    }
                }
                Step::Pull => match command.flags(worktree::PULL_FLAGS) {
                    Ok(flags) => {
                        self.git_command("Pull complete", move |root| worktree::pull(root, &flags));
                        return;
                    }
                    Err(error) => {
                        command.problem = error;
                        command.step = Step::Pull;
                    }
                },
                Step::Push(target) => {
                    command.step = match command.flags(worktree::PUSH_FLAGS) {
                        Ok(flags)
                            if target.has_upstream
                                || flags.contains(&"--set-upstream")
                                || flags.contains(&"--dry-run") =>
                        {
                            Step::ConfirmPush(target, flags)
                        }
                        Ok(_) => {
                            command.problem = "No upstream; add --set-upstream or --dry-run".into();
                            Step::Push(target)
                        }
                        Err(error) => {
                            command.problem = error;
                            Step::Push(target)
                        }
                    };
                    command.confirmation = super::Confirmation::default();
                }
                Step::ConfirmPush(target, flags) => {
                    if !command.confirmation.ready() {
                        command.step = Step::ConfirmPush(target, flags);
                        self.command = Some(command);
                        return;
                    }
                    let done = if flags.contains(&"--dry-run") {
                        "Push dry run complete"
                    } else {
                        "Push complete"
                    };
                    self.git_command(done, move |root| target.run(root, &flags));
                    return;
                }
                Step::Branches(mut branches, list) => {
                    let selection = list
                        .selected()
                        .and_then(|i| matching_branches(&branches, &command.input).nth(i));
                    command.step = if let Some((index, _)) = selection {
                        command.input.clear();
                        let branch = branches.swap_remove(index);
                        let root = &self.status.as_ref().unwrap().root;
                        let default = default_worktree_path(&self.launch, root, &branch);
                        Step::Worktree(branch, default)
                    } else {
                        Step::Branches(branches, list)
                    };
                }
                Step::Worktree(branch, default) => {
                    let path = if command.input.is_empty() {
                        default
                    } else {
                        self.launch.join(&command.input)
                    };
                    self.git_command("Worktree created", move |root| {
                        worktree::add(root, &path, &branch.oid)
                    });
                    return;
                }
                Step::Input(_, _, run) => {
                    run(self, command.input);
                    return;
                }
                Step::Choices(title, items, list, run) => {
                    let query = command.input.to_lowercase();
                    if let Some(index) = list.selected().and_then(|selected| {
                        items
                            .iter()
                            .enumerate()
                            .filter(|(_, label)| fuzzy_match(label, &query))
                            .nth(selected)
                            .map(|(index, _)| index)
                    }) {
                        run(self, index);
                        return;
                    }
                    command.step = Step::Choices(title, items, list, run);
                }
                Step::ConfirmProject(title, path, run) => {
                    if command.confirmation.ready()
                        && self.pending.is_none()
                        && self.mutation.is_none()
                    {
                        self.project_open = true;
                        self.mutate(path, move |destination| run(destination, String::new()));
                        return;
                    }
                    command.step = Step::ConfirmProject(title, path, run);
                }
                Step::Read(..) => return,
                ready @ Step::Ready(_) => command.step = ready,
                Step::Notice(_) => return,
                waiting @ Step::Waiting(..) => command.step = waiting,
            }
        } else if matches!(
            command.step,
            Step::ConfirmProject(..) | Step::ConfirmPush(..)
        ) {
            command.confirmation.scroll(key);
        } else if let Step::Read(_, lines, scroll) = &mut command.step {
            match key {
                KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown => {
                    let amount = if key == KeyCode::PageDown { 15 } else { 1 };
                    scroll.0 = scroll
                        .0
                        .saturating_add(amount)
                        .min(lines.len().saturating_sub(1).min(usize::from(u16::MAX)) as u16);
                }
                KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp => {
                    scroll.0 = scroll
                        .0
                        .saturating_sub(if key == KeyCode::PageUp { 15 } else { 1 });
                }
                KeyCode::Left | KeyCode::Char('h') => scroll.1 = scroll.1.saturating_sub(1),
                KeyCode::Right | KeyCode::Char('l') => scroll.1 = scroll.1.saturating_add(1),
                _ => {}
            }
        } else if !matches!(
            command.step,
            Step::Waiting(..)
                | Step::ConfirmPush(..)
                | Step::Notice(_)
                | Step::ConfirmProject(..)
                | Step::Ready(_)
        ) {
            let query_len = matches!(command.step, Step::Command(_))
                .then(|| command_parts(&command.input).0.len());
            let edited = match key {
                KeyCode::Backspace => command.input.pop().is_some(),
                KeyCode::Char(c) if !c.is_control() => {
                    command.input.push(c);
                    true
                }
                _ => false,
            };
            if edited {
                command.problem.clear();
            }
            if let Step::Command(list) = &mut command.step {
                let query = command_parts(&command.input).0;
                let count = matching_commands(query).count();
                if query_len != Some(query.len()) {
                    *list = ListState::default()
                        .with_selected((!query.is_empty() && count != 0).then_some(0));
                } else if count != 0 {
                    match key {
                        KeyCode::Up => {
                            command.problem.clear();
                            list.select(Some(list.selected().map_or(0, |i| i.saturating_sub(1))));
                        }
                        KeyCode::Down => {
                            command.problem.clear();
                            list.select(Some(
                                list.selected().map_or(0, |i| (i + 1).min(count - 1)),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            if let Step::Branches(branches, list) = &mut command.step {
                let count = matching_branches(branches, &command.input).count();
                if edited {
                    *list = ListState::default().with_selected((count != 0).then_some(0));
                } else if count != 0 {
                    match key {
                        KeyCode::Up => list.select_previous(),
                        KeyCode::Down => {
                            list.select(Some((list.selected().unwrap_or(0) + 1).min(count - 1)))
                        }
                        _ => {}
                    }
                }
            }
            if let Step::Choices(_, labels, list, _) = &mut command.step {
                let query = command.input.to_lowercase();
                let count = labels
                    .iter()
                    .filter(|label| fuzzy_match(label, &query))
                    .count();
                if edited {
                    *list = ListState::default().with_selected((count != 0).then_some(0));
                } else if count != 0 {
                    match key {
                        KeyCode::Up => list.select_previous(),
                        KeyCode::Down => {
                            list.select(Some((list.selected().unwrap_or(0) + 1).min(count - 1)))
                        }
                        _ => {}
                    }
                }
            }
        }
        self.command = Some(command);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::{Duration, Instant};

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        crate::index::checked(
            status::git(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args([
                    "-c",
                    "user.name=Sindri",
                    "-c",
                    "user.email=sindri@example.invalid",
                ])
                .args(args),
        )
        .unwrap()
    }

    fn checkout() -> (tempfile::TempDir, PathBuf) {
        let fixture =
            tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("target")).unwrap();
        let root = fixture.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "--template=", "-b", "main"]);
        git(&root, &["config", "core.hooksPath", ".git/no-hooks"]);
        git(
            &root,
            &["commit", "--no-gpg-sign", "--allow-empty", "-m", "Initial"],
        );
        (fixture, root)
    }

    fn app(root: PathBuf) -> App {
        let mut app = App::new(root.clone(), crate::config::DiffLayout::default());
        app.status = status::read(&root).unwrap();
        app
    }

    fn enter(app: &mut App, text: &str) {
        for c in text.chars() {
            app.key(KeyCode::Char(c));
        }
        app.key(KeyCode::Enter);
    }

    fn screen(app: &mut App) -> String {
        screen_at(app, 120, 26)
    }

    fn screen_at(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn wait_for(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "command worker did not finish");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn command_palette_filters_and_runs_the_highlighted_match() {
        let (_fixture, root) = checkout();
        let mut app = app(root);
        for c in ":pll".chars() {
            app.key(KeyCode::Char(c));
        }
        let filtered = screen(&mut app);
        assert!(filtered.contains("› pull"));
        assert!(!filtered.contains("Push with optional flags"));

        app.key(KeyCode::Char('z'));
        assert!(screen(&mut app).contains("No matching commands"));
        app.key(KeyCode::Enter);
        for _ in 0..3 {
            app.key(KeyCode::Backspace);
        }
        let broadened = screen(&mut app);
        assert!(broadened.contains("› project"));
        assert!(broadened.contains("Push with optional flags"));

        app.key(KeyCode::Down);
        enter(&mut app, " --rebase");
        let pull = screen(&mut app);
        assert!(pull.contains("Git pull"));
        assert!(pull.contains("> --rebase"));
    }

    #[test]
    fn unsupported_pull_option_stays_in_dialog_and_escape_returns_to_preview() {
        let (_fixture, root) = checkout();
        let mut app = app(root);
        app.mode = Mode::Preview;
        enter(&mut app, ":pull --upload-pack=other");
        app.key(KeyCode::Enter);
        assert!(screen(&mut app).contains("Unsupported flag: --upload-pack=other"));
        app.key(KeyCode::Esc);
        assert!(screen(&mut app).contains("Esc Files"));
    }

    #[test]
    fn push_dry_run_confirms_exact_target_and_does_not_publish() {
        let (fixture, root) = checkout();
        let remote = fixture.path().join("remote.git");
        std::fs::create_dir(&remote).unwrap();
        git(&remote, &["init", "--bare", "--template="]);
        git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&root, &["config", "push.gpgSign", "false"]);
        let mut app = app(root);
        enter(&mut app, ":push --dry-run");
        wait_for(|| app.command.as_mut().unwrap().update());
        app.key(KeyCode::Enter);
        let confirmation = screen(&mut app);
        assert!(confirmation.contains("Confirm Git push"));
        assert!(confirmation.contains("main → origin:main"));
        app.key(KeyCode::Enter);
        wait_for(|| app.receive_mutation());
        assert!(screen(&mut app).contains("Push dry run complete"));
        assert!(git(&remote, &["for-each-ref"]).is_empty());
    }

    #[test]
    fn worktree_defaults_to_sibling_and_uses_selected_branch_commit() {
        let (fixture, root) = checkout();
        git(&root, &["switch", "-c", "feature/topic"]);
        git(
            &root,
            &["commit", "--no-gpg-sign", "--allow-empty", "-m", "Topic"],
        );
        git(&root, &["switch", "main"]);
        let mut app = app(root.clone());
        enter(&mut app, ":worktree");
        wait_for(|| app.command.as_mut().unwrap().update());
        enter(&mut app, "ftop");
        app.key(KeyCode::Enter);
        wait_for(|| app.receive_mutation());
        assert!(screen(&mut app).contains("Worktree created"));
        let worktree = fixture.path().join("checkout-feature-topic");
        assert_eq!(
            git(&worktree, &["rev-parse", "HEAD"]),
            git(&root, &["rev-parse", "feature/topic"])
        );
        assert_eq!(
            git(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
            b"HEAD\n"
        );
        assert!(git(&root, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn tab_change_replaces_hints_and_escape_unwinds_prefixes() {
        let (_fixture, root) = checkout();
        let mut app = app(root);
        let view = screen(&mut app);
        assert!(view.lines().last().unwrap().contains("Stage/unstage"));

        app.key(KeyCode::Char(' '));
        assert!(screen(&mut app)
            .lines()
            .last()
            .unwrap()
            .contains("Esc Close"));
        app.key(KeyCode::Char('c'));
        let submenu = screen(&mut app);
        assert!(submenu.contains("Amend message only"));
        assert!(submenu.lines().last().unwrap().contains("Esc Back"));
        app.key(KeyCode::Esc);
        assert!(screen(&mut app)
            .lines()
            .last()
            .unwrap()
            .contains("Esc Close"));
        app.key(KeyCode::Esc);
        app.key(KeyCode::Char('l'));
        let view = screen(&mut app);
        let footer = view.lines().last().unwrap();
        assert!(footer.contains("Cherry-pick"));
        assert!(!footer.contains("Stage/unstage"));

        for key in [' ', 'l'] {
            app.key(KeyCode::Char(key));
        }
        assert!(screen(&mut app).contains("Load older"));
    }

    #[test]
    fn space_is_filter_input_and_canceling_a_discard_preserves_preview() {
        let (_fixture, root) = checkout();
        let file = root.join("untracked.txt");
        std::fs::write(&file, "keep this\n").unwrap();
        let mut app = app(root);
        app.refilter(None);

        for key in ['/', ' ', 'k', 'f'] {
            app.key(KeyCode::Char(key));
        }
        let filtered = screen(&mut app);
        assert!(filtered.contains("/ kf"));
        assert!(!filtered.contains("Confirm discard"));

        app.key(KeyCode::Esc);
        app.key(KeyCode::Enter);
        for key in [' ', 'k', 'f'] {
            app.key(KeyCode::Char(key));
        }
        let confirmation = screen(&mut app);
        assert!(confirmation.contains("Confirm discard"));
        assert!(confirmation.contains("untracked.txt"));
        app.key(KeyCode::Esc);
        assert!(screen(&mut app)
            .lines()
            .last()
            .unwrap()
            .contains("Esc Files"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), "keep this\n");
    }

    #[test]
    fn narrow_terminal_does_not_create_repository_until_destination_is_shown() {
        let (fixture, root) = checkout();
        let mut app = app(root);
        let name = "destination-".repeat(9);
        let destination = fixture.path().join(&name);
        for key in [' ', 'o', 'i'] {
            app.key(KeyCode::Char(key));
        }
        enter(&mut app, &format!("../{name}"));
        assert!(screen_at(&mut app, 38, 6).contains("Scroll to confirm"));
        app.key(KeyCode::Enter);
        assert!(app.mutation.is_none());
        assert!(!destination.exists());

        for _ in 0..32 {
            let view = screen_at(&mut app, 38, 6);
            if view.contains("Enter Apply") {
                break;
            }
            app.key(KeyCode::Down);
        }
        assert!(screen_at(&mut app, 38, 6).contains("Enter Apply"));
        app.key(KeyCode::Enter);
        wait_for(|| app.receive_mutation());
        wait_for(|| app.receive());
        assert!(destination.join(".git").is_dir());
        assert_eq!(
            app.status.unwrap().root,
            destination.canonicalize().unwrap()
        );
    }
}
