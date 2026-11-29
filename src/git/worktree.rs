use std::{fs::{self, OpenOptions}, io::{self, Write}, os::unix::{ffi::OsStrExt, fs::OpenOptionsExt}, path::Path, process::{Command, Stdio}};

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
            Self::Commit(message) => { command.args(["commit", "-m", &message]); }
            Self::NewBranch(name) => { valid_branch(root, &name)?; command.args(["switch", "-c", &name]); }
            Self::SwitchBranch(name) => { valid_branch(root, &name)?; command.args(["switch", "--no-guess", "--", &name]); }
            Self::Stash(message) => return crate::history::create_stash(root, &message),
            Self::Fetch(remote) => {
                let remotes = checked(status::git(root).arg("remote"))?;
                if !remotes.split(|&byte| byte == b'\n').any(|name| name == remote.as_bytes()) {
                    return Err(io::Error::other("Choose a configured remote name"));
                }
                command.args(["fetch", "--", &remote]);
            }
        }
        checked(command.env("GIT_TERMINAL_PROMPT", "0"))?;
        Ok(())
    }
}

fn valid_branch(root: &Path, name: &str) -> io::Result<()> {
    let output = checked(status::git(root).args(["check-ref-format", "--branch", name]))?;
    if output.strip_suffix(b"\n") == Some(name.as_bytes()) { Ok(()) }
    else { Err(io::Error::other("Enter a literal branch name")) }
}

pub(crate) fn discard(root: &Path, path: &Path, untracked: bool) -> io::Result<()> {
    if untracked {
        let full = root.join(path);
        let parent = full.parent().ok_or_else(|| io::Error::other("Missing file parent"))?;
        if parent.canonicalize()? != parent {
            return Err(io::Error::other("File parent changed; refresh Status"));
        }
        let status = status::read(root)?.ok_or_else(|| io::Error::other("Not a worktree"))?;
        if !status.entries.iter().any(|entry| entry.path == path && entry.worktree == '?') {
            return Err(io::Error::other("File is no longer untracked; refresh Status"));
        }
        return fs::remove_file(full);
    }
    checked(status::git(root).args(["--literal-pathspecs", "restore", "--worktree", "--"]).arg(path))?;
    Ok(())
}

pub(crate) fn ignore(root: &Path, path: &Path) -> io::Result<()> {
    let raw = path.as_os_str().as_bytes();
    if raw.contains(&b'\n') || raw.contains(&b'\r') {
        return Err(io::Error::other("Git ignore patterns cannot represent newline paths"));
    }
    let mut pattern = Vec::with_capacity(raw.len() + 3);
    pattern.extend_from_slice(b"\n/");
    for &byte in raw {
        if matches!(byte, b'\\' | b'[' | b']' | b'*' | b'?' | b' ') { pattern.push(b'\\'); }
        pattern.push(byte);
    }
    pattern.push(b'\n');
    OpenOptions::new().append(true).create(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".gitignore"))?.write_all(&pattern)
}

pub(crate) fn editor(root: &Path, path: &Path) -> io::Result<()> {
    let full = root.join(path);
    if !full.symlink_metadata()?.file_type().is_file() {
        return Err(io::Error::other("The selected path is not a regular file"));
    }
    let bytes = checked(status::git(root).arg("var").arg("GIT_EDITOR").envs(std::env::var_os("GIT_EDITOR").map(|editor| ("GIT_EDITOR", editor))))?;
    let args = String::from_utf8_lossy(&bytes);
    let parts = shlex::split(args.trim()).ok_or_else(|| io::Error::other("Invalid editor command"))?;
    let (program, args) = parts.split_first().ok_or_else(|| io::Error::other("No editor configured"))?;
    let mut command = Command::new(program);
    command.args(args).arg(full).current_dir(root).stdin(Stdio::inherit());
    status::strip_provider_env(&mut command);
    let result = command.status()?;
    if result.success() { Ok(()) } else { Err(io::Error::other(format!("Editor exited with {result}"))) }
}
