use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::{MetadataExt, OpenOptionsExt}},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{history, index::checked, operation::Operation, status};

pub(crate) enum Change {
    Commit(String),
    NewBranch(String),
    SwitchBranch(String),
    Stash(String),
    Fetch(String),
}

impl Change {
    pub(crate) fn run(self, root: &Path) -> io::Result<()> {
        let mut command = status::git(root);
        match self {
            Self::Commit(message) => {
                command.args(["commit", "-m", &message]);
            }
            Self::NewBranch(name) => {
                valid_branch(root, &name)?;
                command.args(["switch", "-c", &name]);
            }
            Self::SwitchBranch(name) => {
                valid_branch(root, &name)?;
                command.args(["switch", "--no-guess", "--", &name]);
            }
            Self::Stash(message) => return crate::history::create_stash(root, &message),
            Self::Fetch(remote) => {
                let remotes = checked(status::git(root).arg("remote"))?;
                if !remotes
                    .split(|&byte| byte == b'\n')
                    .any(|name| name == remote.as_bytes())
                {
                    return Err(io::Error::other("Choose a configured remote name"));
                }
                command.args(["fetch", "--", &remote]);
            }
        }
        checked(command.env("GIT_TERMINAL_PROMPT", "0"))?;
        Ok(())
    }
}

pub(crate) fn fetch(root: &Path) -> io::Result<()> {
    checked(
        status::git(root)
            .arg("fetch")
            .env("GIT_TERMINAL_PROMPT", "0"),
    )?;
    Ok(())
}

pub(crate) fn fetch_options(root: &Path, all: bool, prune: bool) -> io::Result<()> {
    let mut command = status::git(root);
    command.arg("fetch").env("GIT_TERMINAL_PROMPT", "0");
    if all {
        command.arg("--all");
    }
    command.args([if prune { "--prune" } else { "--no-prune" }, "--no-prune-tags"]);
    checked(&mut command)?;
    Ok(())
}

pub(crate) const PULL_FLAGS: &[&str] = &[
    "--ff-only",
    "--rebase",
    "--no-rebase",
    "--autostash",
    "--no-autostash",
    "--prune",
];
pub(crate) const PUSH_FLAGS: &[&str] = &[
    "--dry-run",
    "--atomic",
    "--set-upstream",
    "--signed",
    "--signed=if-asked",
    "--no-signed",
];

pub(crate) fn pull(root: &Path, flags: &[&str]) -> io::Result<()> {
    if (flags.contains(&"--ff-only")
        && (flags.contains(&"--rebase") || flags.contains(&"--no-rebase")))
        || (flags.contains(&"--rebase") && flags.contains(&"--no-rebase"))
        || (flags.contains(&"--autostash") && flags.contains(&"--no-autostash"))
    {
        return Err(io::Error::other(
            "Choose one pull strategy and one autostash setting",
        ));
    }
    if let Some(operation) = crate::operation::Operation::read(root)? {
        return Err(io::Error::other(format!(
            "{} in progress; finish it from Status before pulling",
            operation.label()
        )));
    }
    let mut command = status::git(root);
    command
        .args(["-c", "rebase.updateRefs=false", "pull"])
        .env("GIT_EDITOR", "true")
        .env("GIT_MERGE_AUTOEDIT", "no")
        .env("GIT_TERMINAL_PROMPT", "0");
    if !flags.contains(&"--rebase") && !flags.contains(&"--no-rebase") {
        command.arg("--no-rebase");
        if !flags.contains(&"--ff-only") {
            command.arg("--ff-only");
        }
    } else {
        command.arg("--ff");
    }
    if !flags.contains(&"--autostash") && !flags.contains(&"--no-autostash") {
        command.arg("--no-autostash");
    }
    if let Err(error) = checked(command.args(flags)) {
        if let Ok(Some(operation)) = crate::operation::Operation::read(root) {
            return Err(io::Error::other(format!(
                "{} paused. Resolve the conflicts and finish the operation from Status. {error}",
                operation.label()
            )));
        }
        return Err(error);
    }
    if status::read(root)?
        .is_some_and(|status| status.entries.iter().any(status::Entry::conflicted))
    {
        return Err(io::Error::other(
            "Pull integrated upstream, but restoring the stashed changes left conflicts. Resolve them in Status.",
        ));
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
pub(crate) struct PushTarget {
    branch: OsString,
    remote: OsString,
    destination: OsString,
    url: Vec<u8>,
    pub has_upstream: bool,
}

impl PushTarget {
    pub(crate) fn discover(root: &Path) -> io::Result<Self> {
        let branch = checked(status::git(root).args(["symbolic-ref", "--quiet", "HEAD"]))
            .map_err(|_| io::Error::other("Switch to a local branch before pushing"))?;
        let branch = OsStr::from_bytes(branch.strip_suffix(b"\n").unwrap_or(&branch));
        if !branch.as_bytes().starts_with(b"refs/heads/") {
            return Err(io::Error::other("Switch to a local branch before pushing"));
        }
        let upstream = checked(
            status::git(root)
                .args([
                    "for-each-ref",
                    "--format=%(upstream:remotename)%00%(upstream:remoteref)",
                    "--",
                ])
                .arg(branch),
        )?;
        if upstream.is_empty() {
            return Err(io::Error::other("Commit on this branch before pushing"));
        }
        let mut upstream = upstream
            .strip_suffix(b"\n")
            .unwrap_or(&upstream)
            .splitn(2, |&byte| byte == 0);
        let remote = upstream.next().unwrap();
        let destination = upstream
            .next()
            .ok_or_else(|| io::Error::other("Could not read branch upstream"))?;
        let has_upstream = !remote.is_empty() && !destination.is_empty();
        let remotes = checked(status::git(root).arg("remote"))?;
        let mut names = remotes
            .split(|&byte| byte == b'\n')
            .filter(|name| !name.is_empty());
        let (remote, destination) = if has_upstream {
            if !destination.starts_with(b"refs/heads/") || !names.any(|name| name == remote) {
                return Err(io::Error::other(
                    "The upstream must be a branch on a configured remote",
                ));
            }
            (remote, destination)
        } else {
            let first = names.next();
            let single = first.filter(|_| names.next().is_none());
            let remote = single
                .or_else(|| {
                    remotes
                        .split(|&byte| byte == b'\n')
                        .find(|&name| name == b"origin")
                })
                .ok_or_else(|| {
                    io::Error::other(
                        "Configure an upstream, an origin, or a single remote before pushing",
                    )
                })?;
            (remote, branch.as_bytes())
        };
        let remote = OsStr::from_bytes(remote);
        let url = checked(
            status::git(root)
                .args(["remote", "get-url", "--push", "--all", "--"])
                .arg(remote),
        )?;
        if url
            .strip_suffix(b"\n")
            .is_none_or(|url| url.is_empty() || url.contains(&b'\n'))
        {
            return Err(io::Error::other(
                "Push requires exactly one URL for the selected remote",
            ));
        }
        Ok(Self {
            branch: branch.to_owned(),
            remote: remote.to_owned(),
            destination: OsStr::from_bytes(destination).to_owned(),
            url,
            has_upstream,
        })
    }

    pub(crate) fn label(&self) -> String {
        let branch = self
            .branch
            .as_bytes()
            .strip_prefix(b"refs/heads/")
            .unwrap_or(self.branch.as_bytes());
        let destination = self
            .destination
            .as_bytes()
            .strip_prefix(b"refs/heads/")
            .unwrap_or(self.destination.as_bytes());
        format!(
            "{} → {}:{}",
            status::display(branch),
            status::display(self.remote.as_bytes()),
            status::display(destination)
        )
    }

    pub(crate) fn run(self, root: &Path, flags: &[&str]) -> io::Result<()> {
        if self != Self::discover(root)? {
            return Err(io::Error::other(
                "Push target changed; reopen the push command",
            ));
        }
        let mut refspec = self.branch;
        refspec.push(":");
        refspec.push(self.destination);
        checked(
            status::git(root)
                .args([
                    "push",
                    "--no-force",
                    "--no-mirror",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                ])
                .args(flags)
                .arg("--")
                .arg(self.remote)
                .arg(refspec)
                .env("GIT_TERMINAL_PROMPT", "0"),
        )?;
        Ok(())
    }
}

pub(crate) fn add(root: &Path, path: &Path, commit: &str) -> io::Result<()> {
    checked(
        status::git(root)
            .args(["worktree", "add", "--detach", "--"])
            .arg(path)
            .arg(commit),
    )?;
    Ok(())
}

fn valid_branch(root: &Path, name: &str) -> io::Result<()> {
    let output = checked(status::git(root).args(["check-ref-format", "--branch", name]))?;
    if output.strip_suffix(b"\n") == Some(name.as_bytes()) {
        Ok(())
    } else {
        Err(io::Error::other("Enter a literal branch name"))
    }
}

pub(crate) fn discard(root: &Path, path: &Path, untracked: bool) -> io::Result<()> {
    if untracked {
        let full = root.join(path);
        let parent = full
            .parent()
            .ok_or_else(|| io::Error::other("Missing file parent"))?;
        if parent.canonicalize()? != parent {
            return Err(io::Error::other("File parent changed; refresh Status"));
        }
        let status = status::read(root)?.ok_or_else(|| io::Error::other("Not a worktree"))?;
        if !status
            .entries
            .iter()
            .any(|entry| entry.path == path && entry.worktree == '?')
        {
            return Err(io::Error::other(
                "File is no longer untracked; refresh Status",
            ));
        }
        return fs::remove_file(full);
    }
    checked(
        status::git(root)
            .args(["--literal-pathspecs", "restore", "--worktree", "--"])
            .arg(path),
    )?;
    Ok(())
}

pub(crate) fn ignore(root: &Path, path: &Path) -> io::Result<()> {
    let raw = path.as_os_str().as_bytes();
    if raw.contains(&b'\n') || raw.contains(&b'\r') {
        return Err(io::Error::other(
            "Git ignore patterns cannot represent newline paths",
        ));
    }
    let mut pattern = Vec::with_capacity(raw.len() + 3);
    pattern.extend_from_slice(b"\n/");
    for &byte in raw {
        if matches!(byte, b'\\' | b'[' | b']' | b'*' | b'?' | b' ') {
            pattern.push(b'\\');
        }
        pattern.push(byte);
    }
    pattern.push(b'\n');
    OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".gitignore"))?
        .write_all(&pattern)
}

pub(crate) fn editor(root: &Path, path: &Path) -> io::Result<()> {
    let full = root.join(path);
    if !full.symlink_metadata()?.file_type().is_file() {
        return Err(io::Error::other("The selected path is not a regular file"));
    }
    open_editor(root, &full)
}

pub(crate) fn settings_editor(launch: &Path) -> io::Result<()> {
    let path =
        crate::config::path().ok_or_else(|| io::Error::other("No configuration directory"))?;
    fs::create_dir_all(path.parent().unwrap())?;
    open_editor(launch, &path)
}

fn open_editor(root: &Path, path: &Path) -> io::Result<()> {
    let bytes = checked(
        status::git(root)
            .arg("var")
            .arg("GIT_EDITOR")
            .envs(std::env::var_os("GIT_EDITOR").map(|editor| ("GIT_EDITOR", editor))),
    )?;
    let args = String::from_utf8_lossy(&bytes);
    let parts =
        shlex::split(args.trim()).ok_or_else(|| io::Error::other("Invalid editor command"))?;
    let (program, args) = parts
        .split_first()
        .ok_or_else(|| io::Error::other("No editor configured"))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .arg(path)
        .current_dir(root)
        .stdin(Stdio::inherit());
    status::strip_provider_env(&mut command);
    let result = command.status()?;
    if result.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("Editor exited with {result}")))
    }
}

#[derive(Clone)]
pub(crate) enum Revision {
    Head,
    Ref(OsString, String),
    Commit(String),
}

impl Revision {
    pub(crate) fn branch(branch: history::Branch) -> Self {
        Self::Ref(branch.reference, branch.oid)
    }

    fn commit(&self, root: &Path) -> io::Result<String> {
        let object = match self {
            Self::Head => "HEAD",
            Self::Commit(oid) => oid,
            Self::Ref(reference, expected) => {
                let oid = checked(local_git(root).args(["show-ref", "--hash", "--verify", "--"]).arg(reference))
                    .map_err(|_| io::Error::other("Selected reference disappeared; refresh and reselect it"))?;
                if oid.strip_suffix(b"\n") != Some(expected.as_bytes()) {
                    return Err(io::Error::other("Selected reference changed; refresh and reselect it"));
                }
                expected
            }
        };
        let result = if object == "HEAD" {
            checked(local_git(root).args(["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"]))
                .map_err(|_| io::Error::other("There is no commit at HEAD"))?
        } else {
            if !is_oid(object) {
                return Err(io::Error::other("Invalid selected object ID"));
            }
            checked(local_git(root).args(["rev-parse", "--verify", "--end-of-options"])
                .arg(format!("{object}^{{commit}}")))?
        };
        let commit = result.strip_suffix(b"\n")
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .filter(|oid| is_oid(oid))
            .ok_or_else(|| io::Error::other("Git did not return a commit ID"))?;
        Ok(commit.to_owned())
    }

    pub(crate) fn pin(self, root: &Path) -> io::Result<PinnedRevision> {
        let commit = self.commit(root)?;
        Ok(PinnedRevision { revision: self, commit })
    }
}

pub(crate) struct PinnedRevision {
    revision: Revision,
    commit: String,
}

impl PinnedRevision {
    pub(crate) fn label(&self) -> String {
        let name = match &self.revision {
            Revision::Head => "HEAD".to_owned(),
            Revision::Ref(reference, _) => status::display(reference.as_bytes()),
            Revision::Commit(_) => "commit".to_owned(),
        };
        format!("{name} · {}", self.commit)
    }

    fn check(&self, root: &Path) -> io::Result<()> {
        if self.revision.commit(root)? != self.commit {
            return Err(io::Error::other("Selected commit changed; refresh and confirm again"));
        }
        Ok(())
    }

    pub(crate) fn new_branch(self, root: &Path, name: &str, switch: bool) -> io::Result<()> {
        self.check(root)?;
        if switch {
            valid_branch(root, name)?;
            checked(local_git(root).args([
                "checkout", "--no-guess", "--no-overwrite-ignore", "--no-recurse-submodules",
                "--no-track", "-b", name, &self.commit, "--",
            ]))?;
            Ok(())
        } else {
            history::create_branch(root, name, &self.commit)
        }
    }

    pub(crate) fn lightweight_tag(self, root: &Path, name: &str) -> io::Result<()> {
        self.check(root)?;
        history::create_tag(root, name, &self.commit)
    }

    pub(crate) fn tag(self, root: &Path, name: &str, message: &str, signed: bool) -> io::Result<()> {
        self.check(root)?;
        let mut command = local_git(root);
        command.arg("tag");
        if signed {
            command.arg("--sign");
        } else {
            command.args(["--annotate", "--no-sign"]);
        }
        checked(command.args(["-m", message, "--", name, &self.commit]))?;
        Ok(())
    }
}

pub(crate) fn rename_branch(root: &Path, branch: &history::Branch, name: &str) -> io::Result<()> {
    check_local_branch(root, branch)?;
    if branch.checked_out && !branch.current {
        return Err(io::Error::other("Branch is in use by another worktree"));
    }
    valid_branch(root, name)?;
    checked(local_git(root).args(["branch", "--move", "--"]).arg(&branch.name).arg(name))?;
    Ok(())
}

pub(crate) fn set_upstream(
    root: &Path,
    branch: &history::Branch,
    upstream: Option<&history::Branch>,
) -> io::Result<()> {
    check_local_branch(root, branch)?;
    let mut command = local_git(root);
    command.arg("branch");
    if let Some(target) = upstream {
        if target.reference == branch.reference {
            return Err(io::Error::other("A branch cannot track itself"));
        }
        Revision::Ref(target.reference.clone(), target.oid.clone()).commit(root)?;
        let mut option = OsString::from("--set-upstream-to=");
        option.push(&target.reference);
        command.arg(option);
    } else {
        command.arg("--unset-upstream");
    }
    checked(command.arg("--").arg(&branch.name))?;
    Ok(())
}

fn check_local_branch(root: &Path, expected: &history::Branch) -> io::Result<()> {
    if expected.remote || !history::branches(root)?.iter().any(|branch| branch == expected) {
        return Err(io::Error::other("Local branch or its upstream changed; refresh and reselect it"));
    }
    Ok(())
}

pub(crate) struct Integration {
    current_ref: OsString,
    current_commit: String,
    target: PinnedRevision,
    ahead: usize,
    behind: usize,
    rebase: bool,
}

impl Integration {
    pub(crate) fn read(root: &Path, revision: Revision, rebase: bool) -> io::Result<Self> {
        let current_ref = current_branch(root)?;
        let current_commit = Revision::Head.commit(root)?;
        let target = revision.pin(root)?;
        let range = format!("{current_commit}...{}", target.commit);
        let counts = checked(local_git(root).args(["rev-list", "--left-right", "--count", &range, "--"]))?;
        let mut fields = std::str::from_utf8(&counts)
            .map_err(|_| io::Error::other("Invalid Git divergence counts"))?
            .split_ascii_whitespace();
        let mut count = || fields.next().and_then(|field| field.parse().ok())
            .ok_or_else(|| io::Error::other("Invalid Git divergence counts"));
        let plan = Self {
            current_ref, current_commit, target, ahead: count()?, behind: count()?, rebase,
        };
        if plan.behind == 0 {
            return Err(io::Error::other(format!("{}: current branch already contains the target", plan.title())));
        }
        if rebase && plan.ahead > 0 {
            unpublished(root)?;
        }
        plan.check(root)?;
        Ok(plan)
    }

    pub(crate) fn title(&self) -> String {
        let current = status::display(self.current_ref.as_bytes());
        let target = self.target.label();
        let (ahead, behind) = (self.ahead, self.behind);
        let action = if self.rebase { "Rebase current onto selected" } else { "Merge selected into current" };
        let mut title = format!(
            "{action}\nCurrent: {current} · {}\nSelected: {target}\nDivergence: {ahead} current-only, {behind} selected-only",
            self.current_commit,
        );
        if self.rebase && ahead > 0 {
            title.push_str(&format!("\nRecovery: refs/sindri/recovery/{}", self.current_commit));
        }
        title
    }

    fn check(&self, root: &Path) -> io::Result<()> {
        self.target.check(root)?;
        if current_branch(root)? != self.current_ref || Revision::Head.commit(root)? != self.current_commit {
            return Err(io::Error::other("Current branch or tip changed; refresh and confirm again"));
        }
        if let Some(operation) = Operation::read(root)? {
            return Err(io::Error::other(format!("{} in progress; finish it from Status", operation.label())));
        }
        Ok(())
    }

    pub(crate) fn run(self, root: &Path) -> io::Result<()> {
        self.check(root)?;
        let rewrite = self.rebase && self.ahead > 0;
        let mut command = local_git(root);
        command.env("GIT_EDITOR", "true").env("GIT_TERMINAL_PROMPT", "0");
        if rewrite {
            unpublished(root)?;
            clean_checkout(root)?;
            let recovery = format!("refs/sindri/recovery/{}", self.current_commit);
            // Pin the old tip before Git starts rewriting it, without replacing an existing recovery ref.
            let exists = local_git(root).args(["show-ref", "--verify", "--quiet", "--", &recovery]).status()?;
            match exists.code() {
                Some(0) => {
                    checked(local_git(root).args(["update-ref", "--no-deref", &recovery,
                        &self.current_commit, &self.current_commit]))?;
                }
                Some(1) => {
                    checked(local_git(root).args(["update-ref", "--no-deref", &recovery,
                        &self.current_commit, ""]))?;
                }
                _ => return Err(io::Error::other("Could not verify the recovery reference")),
            }
            self.check(root)?;
            unpublished(root)?;
            command.args([
                "rebase", "--merge", "--rebase-merges", "--no-update-refs", "--no-autostash",
                "--no-autosquash", "--no-fork-point", "--reapply-cherry-picks", "--empty=keep",
                "--no-rerere-autoupdate", "--",
            ]);
        } else {
            command.args([
                "merge", if self.rebase { "--ff-only" } else { "--ff" }, "--no-edit",
                "--no-autostash", "--no-overwrite-ignore", "--no-rerere-autoupdate", "--",
            ]);
        }
        if let Err(error) = checked(command.arg(self.target.commit)) {
            if let Ok(Some(operation)) = Operation::read(root) {
                return Err(io::Error::other(format!(
                    "{} paused. Resolve conflicts and finish it from Status. {error}", operation.label()
                )));
            }
            return Err(error);
        }
        Ok(())
    }
}

fn clean_checkout(root: &Path) -> io::Result<()> {
    let changes = checked(local_git(root).args([
        "status", "--porcelain=v2", "-z", "--untracked-files=normal", "--ignored=matching",
        "--ignore-submodules=none",
    ]))?;
    if !changes.is_empty() {
        return Err(io::Error::other("This action requires no changes, untracked files, or ignored files"));
    }
    // The index can deliberately hide changes from status.
    let tracked = checked(local_git(root).args(["ls-files", "-v", "-z"]))?;
    if tracked.split(|&byte| byte == 0).any(|row| {
        row.first().is_some_and(|&kind| kind == b'S' || kind.is_ascii_lowercase())
    }) {
        return Err(io::Error::other("Cannot verify cleanliness: index hides some paths"));
    }
    Ok(())
}

fn local_git(root: &Path) -> Command {
    let mut command = status::git(root);
    command.arg("--no-replace-objects").env("GIT_NO_LAZY_FETCH", "1");
    command
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn current_branch(root: &Path) -> io::Result<OsString> {
    let reference = checked(local_git(root).args(["symbolic-ref", "--quiet", "HEAD"]))
        .map_err(|_| io::Error::other("Switch to a local branch first"))?;
    let reference = reference.strip_suffix(b"\n").filter(|name| name.starts_with(b"refs/heads/"))
        .ok_or_else(|| io::Error::other("Switch to a local branch first"))?;
    Ok(OsStr::from_bytes(reference).to_owned())
}

fn unpublished(root: &Path) -> io::Result<()> {
    if !checked(local_git(root).arg("remote"))?.is_empty()
        || !checked(local_git(root).args(["for-each-ref", "--count=1", "refs/remotes/"]))?.is_empty()
    {
        return Err(io::Error::other("Cannot establish unpublished history for this repository; rewrite blocked"));
    }
    if checked(local_git(root).args(["rev-parse", "--is-shallow-repository"]))? != b"false\n" {
        return Err(io::Error::other("Cannot rewrite shallow history"));
    }
    Ok(())
}

pub(crate) fn delete_tag(root: &Path, tag: &history::Tag) -> io::Result<()> {
    check_tag(root, tag)?;
    // Compare against the tag object itself, not its peeled commit.
    checked(local_git(root).args(["update-ref", "--no-deref", "-d", "--"])
        .arg(&tag.reference).arg(&tag.oid))?;
    Ok(())
}

fn check_tag(root: &Path, tag: &history::Tag) -> io::Result<()> {
    let actual = checked(local_git(root).args(["show-ref", "--hash", "--verify", "--"]).arg(&tag.reference))
        .map_err(|_| io::Error::other("Selected tag disappeared; refresh and reselect it"))?;
    if actual.strip_suffix(b"\n") != Some(tag.oid.as_bytes()) {
        return Err(io::Error::other("Selected tag changed; refresh and reselect it"));
    }
    Ok(())
}

pub(crate) struct TagPublication {
    remote: Remote,
    url: Vec<u8>,
}

impl TagPublication {
    pub(crate) fn read(root: &Path, remote: Remote, tag: &history::Tag) -> io::Result<Self> {
        remote.check(root)?;
        check_tag(root, tag)?;
        let url = Self::push_url(root, &remote.name)?;
        Ok(Self { remote, url })
    }

    fn push_url(root: &Path, remote: &OsStr) -> io::Result<Vec<u8>> {
        // Git also accepts a remote-group name in this position. Such a group
        // can override a configured remote with the same name at push time.
        if config_matches(root, false, "^remotes[.]")?.split(|&byte| byte == 0).any(|row| {
            config_pair(row).0.strip_prefix(b"remotes.") == Some(remote.as_bytes())
        }) {
            return Err(io::Error::other("A remote group shares this name; choose an unambiguous push remote"));
        }
        let mut url = checked(local_git(root).args(["remote", "get-url", "--push", "--all", "--"]).arg(remote))
            .map_err(|_| io::Error::other("Could not read the remote's push URL"))?;
        if url.pop() != Some(b'\n') || url.is_empty() || url.contains(&b'\n') {
            return Err(io::Error::other("Tag publication requires exactly one push URL"));
        }
        if url_label(&url) == "URL hidden" {
            return Err(io::Error::other("Cannot display the push destination safely"));
        }
        Ok(url)
    }

    pub(crate) fn label(&self) -> String {
        format!("{} → {}", status::display(self.remote.name.as_bytes()), url_label(&self.url))
    }

    pub(crate) fn run(self, root: &Path, tag: &history::Tag) -> io::Result<()> {
        self.remote.check(root)?;
        if self.url != Self::push_url(root, &self.remote.name)? {
            return Err(io::Error::other("Push destination changed; choose the remote again"));
        }
        check_tag(root, tag)?;
        let mut refspec = OsString::from(&tag.oid);
        refspec.push(":");
        refspec.push(&tag.reference);
        network(
            local_git(root)
                .args([
                    "-c", "push.pushOption=", "-c", "http.followRedirects=false",
                    "push", "--no-force", "--no-force-with-lease",
                    "--no-mirror", "--no-follow-tags", "--recurse-submodules=no", "--",
                ])
                .arg(self.remote.name)
                .arg(refspec),
            "Git could not publish the selected tag; verify the remote before retrying",
        )
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct LinkedCheckout {
    path: PathBuf,
    head: Vec<u8>,
    branch: Vec<u8>,
    main: bool,
    bare: bool,
    locked: bool,
    prunable: bool,
    identity: Option<(u64, u64)>,
}

impl LinkedCheckout {
    pub(crate) fn list(root: &Path) -> io::Result<Vec<Self>> {
        // https://git-scm.com/docs/git-worktree#_porcelain_format
        let output = checked(local_git(root).args(["worktree", "list", "--porcelain", "-z"]))?;
        let mut rows = Vec::new();
        let mut fields = output.split(|&byte| byte == 0);
        while let Some(field) = fields.next().filter(|field| !field.is_empty()) {
            let path = field.strip_prefix(b"worktree ").filter(|path| !path.is_empty())
                .ok_or_else(|| io::Error::other("Git did not return a worktree path"))?;
            let path = PathBuf::from(OsStr::from_bytes(path));
            let mut item = Self {
                identity: dir_identity(&path).ok(),
                path,
                head: Vec::new(),
                branch: Vec::new(),
                main: rows.is_empty(),
                bare: false,
                locked: false,
                prunable: false,
            };
            for field in fields.by_ref().take_while(|field| !field.is_empty()) {
                let mut parts = field.splitn(2, |&byte| byte == b' ');
                match (parts.next(), parts.next()) {
                    (Some(b"HEAD"), Some(value)) => item.head.extend_from_slice(value),
                    (Some(b"branch"), Some(value)) => item.branch.extend_from_slice(value),
                    (Some(b"bare"), _) => item.bare = true,
                    (Some(b"locked"), _) => item.locked = true,
                    (Some(b"prunable"), _) => item.prunable = true,
                    _ => {}
                }
            }
            rows.push(item);
        }
        Ok(rows)
    }

    pub(crate) fn label(&self, root: &Path) -> String {
        let mut result = status::display(self.path.as_os_str().as_bytes());
        if self.bare {
            result.push_str(" · bare");
        } else {
            let branch = self.branch.strip_prefix(b"refs/heads/").unwrap_or(&self.branch);
            if branch.is_empty() {
                result.push_str(" · detached");
            } else {
                result.push_str(" · ");
                result.push_str(&status::display(branch));
            }
            if !self.head.is_empty() {
                result.push_str(" · ");
                result.push_str(&status::display(&self.head[..self.head.len().min(12)]));
            }
        }
        if self.main { result.push_str(" · primary"); }
        if self.path == root { result.push_str(" · current"); }
        if self.locked { result.push_str(" · locked"); }
        if !self.available() { result.push_str(" · unavailable"); }
        result
    }

    pub(crate) fn available(&self) -> bool {
        !self.bare && !self.prunable && self.identity.is_some()
    }

    pub(crate) fn removable(&self, root: &Path) -> bool {
        self.available() && !self.main && !self.locked && !root.starts_with(&self.path)
    }

    pub(crate) fn open(self, root: &Path) -> io::Result<PathBuf> {
        self.validate(root, &Self::list(root)?)?;
        Ok(self.path)
    }

    fn validate(&self, root: &Path, fresh: &[Self]) -> io::Result<()> {
        if !self.available() || !fresh.contains(self)
            || self.path.canonicalize()? != self.path
            || status::root(&self.path)?.as_ref() != Some(&self.path)
        {
            return Err(io::Error::other("Worktree path or checkout changed; select it again"));
        }
        let common = |path: &Path| checked(local_git(path).args([
            "rev-parse", "--path-format=absolute", "--git-common-dir",
        ]));
        if common(&self.path)? != common(root)? {
            return Err(io::Error::other("Worktree no longer belongs to this repository"));
        }
        Ok(())
    }

    pub(crate) fn remove(self, root: &Path) -> io::Result<()> {
        let rows = Self::list(root)?;
        self.validate(root, &rows)?;
        if !self.removable(root) || rows.iter().any(|other| other.path != self.path && other.path.starts_with(&self.path)) {
            return Err(io::Error::other("Cannot remove the current, primary, locked, or containing worktree"));
        }
        if Operation::read(&self.path)?.is_some() {
            return Err(io::Error::other("Finish the active operation in this worktree before removing it"));
        }
        clean_checkout(&self.path)?;
        if Some(dir_identity(&self.path)?) != self.identity {
            return Err(io::Error::other("Worktree path changed; select it again"));
        }
        checked(local_git(root).args(["worktree", "remove", "--"]).arg(self.path))?;
        Ok(())
    }
}

fn dir_identity(path: &Path) -> io::Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::other("Expected a directory, not a file or symbolic link"));
    }
    Ok((metadata.dev(), metadata.ino()))
}

pub(crate) struct ProjectDestination {
    pub path: PathBuf,
    parent: (u64, u64),
}

impl ProjectDestination {
    pub(crate) fn resolve(base: &Path, value: &str) -> io::Result<Self> {
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err(io::Error::other("Enter a new directory path"));
        }
        let path = base.join(value);
        let name = path.file_name().ok_or_else(|| io::Error::other("Enter a new directory name"))?;
        let parent_path = path.parent().ok_or_else(|| io::Error::other("Choose an existing parent directory"))?
            .canonicalize()?;
        let parent = dir_identity(&parent_path)?;
        let path = parent_path.join(name);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self { path, parent }),
            Err(error) => Err(error),
            Ok(_) => Err(io::Error::other("Destination already exists; choose a new directory")),
        }
    }

    pub(crate) fn run(self, destination: &Path, source: Option<&str>) -> io::Result<()> {
        let parent = self.path.parent().ok_or_else(|| io::Error::other("Missing destination directory"))?;
        if destination != self.path || parent.canonicalize()? != parent || dir_identity(parent)? != self.parent {
            return Err(io::Error::other("Destination changed; choose it again"));
        }
        if let Some(source) = source {
            let resolved = checked(status::git(parent).args(["ls-remote", "--get-url", "--", source]))
                .map_err(|_| io::Error::other("Could not check the clone URL"))?;
            if resolved.strip_suffix(b"\n") != Some(source.as_bytes()) {
                return Err(io::Error::other("Git rewrites this clone URL; enter its actual URL"));
            }
        }
        // Reserve the name so neither clone nor init accepts someone else's empty directory.
        fs::create_dir(destination)?;
        if let Some(source) = source {
            network(
                status::git(parent)
                    .args(["-c", "http.followRedirects=false", "clone", "--no-local", "--", source])
                    .arg(destination),
                "Git could not clone the specified URL; check the URL and credentials before retrying",
            )?;
        } else {
            checked(status::git(parent).arg("init").arg("--").arg(destination))?;
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Remote {
    pub name: OsString,
    settings: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Remote {
    pub(crate) fn list(root: &Path) -> io::Result<Vec<Self>> {
        let remotes = checked(local_git(root).arg("remote"))
            .map_err(|_| io::Error::other("Could not list configured remotes"))?;
        let config = config_matches(root, false, "^remote[.]")?;
        let mut groups = remote_settings(&config);
        Ok(remotes.split(|&byte| byte == b'\n').filter(|row| !row.is_empty()).map(|name| Self {
            name: OsStr::from_bytes(name).to_owned(),
            settings: groups.remove(name).unwrap_or_default(),
        }).collect())
    }

    pub(crate) fn label(&self) -> String {
        let name = status::display(self.name.as_bytes());
        format!("{name} · fetch: {} · push: {}", self.urls(false), self.urls(true))
    }

    pub(crate) fn urls(&self, push: bool) -> String {
        let field: &[u8] = if push { b"pushurl" } else { b"url" };
        let values: Vec<_> = self.settings.iter().filter(|(key, _)| key.as_slice() == field)
            .map(|(_, value)| url_label(value)).collect();
        if values.is_empty() {
            if push { "same as fetch (no explicit push URL)".into() } else { "no URL".into() }
        } else {
            values.join(", ")
        }
    }

    fn check(&self, root: &Path) -> io::Result<()> {
        if !Self::list(root)?.contains(self) {
            return Err(io::Error::other("Remote configuration changed; select it again"));
        }
        Ok(())
    }

    fn check_local(&self, root: &Path) -> io::Result<()> {
        self.check(root)?;
        let config = config_matches(root, true, "^remote[.]")?;
        if self.settings.is_empty()
            || remote_settings(&config).get(self.name.as_bytes()) != Some(&self.settings)
        {
            return Err(io::Error::other("Remote is defined outside this repository's own configuration"));
        }
        Ok(())
    }

    pub(crate) fn add(root: &Path, name: &str, url: &str) -> io::Result<()> {
        valid_remote_name(root, name)?;
        remote_write(local_git(root).args(["remote", "add", "--", name, url]))
    }

    pub(crate) fn rename(self, root: &Path, name: &str) -> io::Result<()> {
        self.check_local(root)?;
        valid_remote_name(root, name)?;
        remote_write(local_git(root).args(["remote", "rename", "--"]).arg(self.name).arg(name))
    }

    pub(crate) fn set_url(self, root: &Path, push: bool, url: &str) -> io::Result<()> {
        self.check_local(root)?;
        let field: &[u8] = if push { b"pushurl" } else { b"url" };
        if self.settings.iter().filter(|(key, _)| key.as_slice() == field).nth(1).is_some() {
            return Err(io::Error::other("Multiple URLs are configured for this direction; no URL was changed"));
        }
        let mut command = local_git(root);
        command.args(["remote", "set-url"]);
        if push { command.arg("--push"); }
        remote_write(command.arg("--").arg(self.name).arg(url))
    }

    pub(crate) fn remove(self, root: &Path) -> io::Result<()> {
        self.check_local(root)?;
        remote_write(local_git(root).args(["remote", "remove", "--"]).arg(self.name))
    }
}

fn config_matches(root: &Path, local: bool, pattern: &str) -> io::Result<Vec<u8>> {
    let mut command = local_git(root);
    command.arg("config");
    if local { command.args(["--local", "--no-includes"]); }
    let output = command.args(["--null", "--get-regexp", pattern]).output()?;
    if output.status.success() || (output.status.code() == Some(1) && output.stderr.is_empty()) {
        Ok(output.stdout)
    } else {
        Err(io::Error::other("Could not read remote configuration"))
    }
}

fn config_pair(line: &[u8]) -> (&[u8], &[u8]) {
    let mut parts = line.splitn(2, |&byte| byte == b'\n');
    (parts.next().unwrap_or_default(), parts.next().unwrap_or_default())
}

fn remote_settings(config: &[u8]) -> BTreeMap<&[u8], Vec<(Vec<u8>, Vec<u8>)>> {
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for line in config.split(|&byte| byte == 0) {
        let (key, value) = config_pair(line);
        let Some(key) = key.strip_prefix(b"remote.") else { continue };
        let Some(split) = key.iter().rposition(|&byte| byte == b'.') else { continue };
        groups.entry(&key[..split]).or_default().push((key[split + 1..].to_vec(), value.to_vec()));
    }
    groups
}

fn remote_write(command: &mut Command) -> io::Result<()> {
    checked(command).map(|_| ()).map_err(|_| io::Error::other("Git could not change the selected remote"))
}

fn valid_remote_name(root: &Path, name: &str) -> io::Result<()> {
    if name.is_empty() || name.starts_with('-') {
        return Err(io::Error::other("Enter a literal remote name"));
    }
    checked(local_git(root).args(["check-ref-format", &format!("refs/remotes/{name}/HEAD")]))?;
    Ok(())
}

pub(crate) fn validate_url(value: &str, allow_path: bool) -> io::Result<()> {
    let invalid = || io::Error::other("Enter a Git URL without embedded credentials or custom helpers");
    if value.is_empty() || value.starts_with('-') || value.chars().any(char::is_control) {
        return Err(invalid());
    }
    if value.contains("://") {
        if value.contains('\\') {
            return Err(invalid());
        }
        let url = reqwest::Url::parse(value).map_err(|_| invalid())?;
        let ssh = url.scheme() == "ssh" && (url.username().is_empty() || ssh_user(url.username()));
        if !matches!(url.scheme(), "file" | "git" | "http" | "https" | "ssh")
            || (url.host().is_none() && url.scheme() != "file")
            || (!ssh && !url.username().is_empty())
            || url.password().is_some() || url.query().is_some() || url.fragment().is_some()
            || value.chars().any(char::is_whitespace)
        {
            return Err(invalid());
        }
        return Ok(());
    }
    if let Some((authority, path)) = scp_address(value) {
        let (user, host) = authority.split_once('@').unwrap_or(("", authority));
        if path.is_empty() || host.starts_with('-')
            || !host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'[' | b']' | b':'))
            || !reqwest::Url::parse(&format!("ssh://{host}/")).is_ok_and(|url| url.host().is_some())
            || (authority.contains('@') && !ssh_user(user))
            || path.contains(['@', '?', '#'])
        {
            return Err(invalid());
        }
        return Ok(());
    }
    if allow_path && !value.contains("::") && !value.contains(['@', '?', '#']) { Ok(()) } else { Err(invalid()) }
}

fn ssh_user(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-')
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn scp_address(value: &str) -> Option<(&str, &str)> {
    let first = value.find(':')?;
    let delimiter = if value[..first].contains('[') && !value[..first].contains(']') {
        first + value[first..].find(']')? + 1
    } else {
        first
    };
    let (authority, path) = value.split_at(delimiter);
    let path = path.strip_prefix(':')?;
    (!authority.contains('/') && !path.starts_with(':')).then_some((authority, path))
}

fn url_label(raw: &[u8]) -> String {
    let Ok(value) = std::str::from_utf8(raw) else { return "URL hidden".into(); };
    if value.chars().any(char::is_control) {
        return "URL hidden".into();
    }
    if value.contains("://") {
        let Ok(mut url) = reqwest::Url::parse(value) else { return "URL hidden".into(); };
        if !matches!(url.scheme(), "file" | "git" | "http" | "https" | "ssh") {
            return "URL hidden".into();
        }
        if url.password().is_some() { let _ = url.set_password(None); }
        if !url.username().is_empty() { let _ = url.set_username(""); }
        url.set_query(None);
        url.set_fragment(None);
        return status::display(url.as_str().as_bytes());
    }
    if let Some((authority, path)) = scp_address(value) {
        if path.contains('@') {
            return "URL hidden".into();
        }
        let host = authority.rsplit('@').next().unwrap_or_default();
        let path = path.split(['?', '#']).next().unwrap_or_default();
        return format!("{host}:{path}");
    }
    if value.contains(['@', '?', '#', ':']) {
        return "URL hidden".into();
    }
    status::display(raw)
}

fn network(command: &mut Command, message: &'static str) -> io::Result<()> {
    checked(command
        .env("GIT_ALLOW_PROTOCOL", "file:git:http:https:ssh")
        .env("GIT_TERMINAL_PROMPT", "0"))
        .map(|_| ())
        .map_err(|_| io::Error::other(message))
}
