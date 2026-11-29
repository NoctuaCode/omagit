use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

use ratatui::{
    Frame,
    crossterm::event::KeyCode,
    style::{Modifier, Style},
    widgets::{List, ListState, Paragraph},
};

use super::{App, Editor, Mode, fuzzy_match, hosted, picker_popup, popup};
use crate::{
    history::{self, Branch},
    status,
    worktree::{self, PushTarget},
};

pub(super) struct CommandPopup {
    step: Step,
    input: String,
    problem: String,
}

enum Step {
    Command,
    Waiting(&'static str, Receiver<io::Result<Step>>),
    Pull,
    Push(PushTarget),
    ConfirmPush(PushTarget, Vec<&'static str>),
    Branches(Vec<Branch>, ListState),
    Worktree(Branch, PathBuf),
    Notice(String),
}

impl CommandPopup {
    fn new(step: Step) -> Self {
        Self {
            step,
            input: String::new(),
            problem: String::new(),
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

    pub(super) fn draw(&mut self, frame: &mut Frame, launch: &Path, root: Option<&Path>) {
        let hint = "Enter Continue · Esc Cancel";
        let text = match &mut self.step {
            Step::Command => (
                " Commands ",
                format!(
                    ":{}\n host      Choose a host, then a project\n project   Choose a project on the current host\n fetch     Refresh from the default Git remote\n pull      Pull with optional flags\n push      Push with optional flags\n worktree  Choose a branch and destination\n settings  Edit Sindri configuration\n{}",
                    self.input,
                    self.footer("Enter Run · Esc Cancel")
                ),
            ),
            Step::Waiting(label, _) => (" Git command ", format!("{label}\n\nEsc Cancel")),
            Step::Pull => (
                " Git pull ",
                format!(
                    "{}\nDefaults: fast-forward only; do not stash automatically.\nSupported flags: {}\n\n> {}\n\n{}",
                    path_label(root.unwrap()),
                    worktree::PULL_FLAGS.join(" "),
                    self.input,
                    self.footer("Enter Pull · Esc Cancel")
                ),
            ),
            Step::Push(target) => (
                " Git push ",
                format!(
                    "{}\n{}\nSupported flags: {}\n\n> {}\n\n{}",
                    path_label(root.unwrap()),
                    target.label(),
                    worktree::PUSH_FLAGS.join(" "),
                    self.input,
                    self.footer(hint)
                ),
            ),
            Step::ConfirmPush(target, flags) => (
                " Confirm Git push ",
                format!(
                    "{}\n{}\nFlags: {}\n\nEnter {} · Esc Cancel",
                    path_label(root.unwrap()),
                    target.label(),
                    if flags.is_empty() {
                        "(none)".into()
                    } else {
                        flags.join(" ")
                    },
                    if flags.contains(&"--dry-run") {
                        "Dry run"
                    } else {
                        "Push"
                    }
                ),
            ),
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
        self.command = Some(CommandPopup::new(Step::Command));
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
            return;
        }
        if key == KeyCode::Enter {
            let step = std::mem::replace(&mut command.step, Step::Command);
            match step {
                Step::Command => {
                    let input = std::mem::take(&mut command.input);
                    let (name, flags) = input
                        .trim()
                        .split_once(char::is_whitespace)
                        .unwrap_or((input.trim(), ""));
                    let flags = flags.trim();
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
                            _ => command.problem = "Choose one of the listed commands".into(),
                        }
                    }
                    command.input = input;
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
                }
                Step::ConfirmPush(target, flags) => {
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
                Step::Notice(_) => return,
                waiting @ Step::Waiting(..) => command.step = waiting,
            }
        } else if !matches!(
            command.step,
            Step::Waiting(..) | Step::ConfirmPush(..) | Step::Notice(_)
        ) {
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
        }
        self.command = Some(command);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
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
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(120)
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
}
