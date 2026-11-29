use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::Path,
    process::{Command, Stdio},
};

use crate::{index::checked, status};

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
