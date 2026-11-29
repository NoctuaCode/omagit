use std::{
    collections::BTreeSet,
    ffi::OsStr,
    io::{self, ErrorKind},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{LazyLock, RwLock},
};

pub(crate) struct Status {
    pub root: PathBuf,
    pub branch: String,
    pub entries: Vec<Entry>,
}

pub(crate) struct Upstream {
    pub name: String,
    pub counts: Option<(usize, usize)>,
}

pub(crate) struct Entry {
    pub index: char,
    pub worktree: char,
    pub label: String,
    pub path: PathBuf,
    pub original: Option<PathBuf>,
}

impl Entry {
    pub(crate) fn conflicted(&self) -> bool {
        matches!(
            (self.index, self.worktree),
            ('D', 'D')
                | ('A', 'U')
                | ('U', 'D')
                | ('U', 'A')
                | ('D', 'U')
                | ('A', 'A')
                | ('U', 'U')
        )
    }
}

pub(crate) fn display(text: &[u8]) -> String {
    let mut rendered = String::with_capacity(text.len());
    for c in String::from_utf8_lossy(text).chars() {
        if c.is_control() {
            rendered.extend(c.escape_default());
        } else {
            rendered.push(c);
        }
    }
    rendered
}

static PROVIDER_ENV: LazyLock<RwLock<BTreeSet<String>>> =
    LazyLock::new(|| RwLock::new(BTreeSet::new()));

pub(crate) fn register_provider_env(config: &crate::config::Config) {
    PROVIDER_ENV.write().unwrap().extend(
        config
            .providers
            .values()
            .map(|profile| profile.token_env.clone()),
    );
}

pub(crate) fn strip_provider_env(command: &mut Command) {
    for name in PROVIDER_ENV.read().unwrap().iter() {
        command.env_remove(name);
    }
}

pub(crate) fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.as_bytes().starts_with(b"GIT_")))
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(dir)
        .args(["-c", "core.fsmonitor=false"])
        .stdin(Stdio::null());
    strip_provider_env(&mut command);
    command
}

pub(crate) fn root(dir: &Path) -> io::Result<Option<PathBuf>> {
    let result = git(dir).args(["rev-parse", "--show-toplevel"]).output()?;
    if !result.status.success() {
        if result.stderr.starts_with(b"fatal: not a git repository")
            || result
                .stderr
                .starts_with(b"fatal: this operation must be run in a work tree")
        {
            return Ok(None);
        }
        return Err(io::Error::other(display(&result.stderr)));
    }
    Ok(Some(PathBuf::from(OsStr::from_bytes(
        result.stdout.strip_suffix(b"\n").ok_or_else(invalid)?,
    ))))
}

pub(crate) fn read(dir: &Path) -> io::Result<Option<Status>> {
    read_status(dir, false).map(|(status, _)| status)
}

pub(crate) fn read_with_upstream(dir: &Path) -> io::Result<(Option<Status>, Option<Upstream>)> {
    read_status(dir, true)
}

fn read_status(dir: &Path, count_upstream: bool) -> io::Result<(Option<Status>, Option<Upstream>)> {
    let Some(root) = root(dir)? else {
        return Ok((None, None));
    };
    let result = git(&root)
        .args([
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            if count_upstream { "--ahead-behind" } else { "--no-ahead-behind" },
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(display(&result.stderr)));
    }
    let mut branch = None;
    let mut unborn = false;
    let mut oid = None;
    let mut upstream = None;
    let mut counts = None;
    let mut entries = Vec::new();
    let stream = result.stdout.strip_suffix(b"\0").ok_or_else(invalid)?;
    let mut records = stream.split(|&byte| byte == 0);
    while let Some(record) = records.next() {
        match record {
            [b'#', b' ', header @ ..] => {
                if let Some(value) = header.strip_prefix(b"branch.head ") {
                    branch = Some(display(value));
                } else if let Some(value) = header.strip_prefix(b"branch.oid ") {
                    unborn = value == b"(initial)";
                    oid = Some(value);
                } else if let Some(value) = header.strip_prefix(b"branch.upstream ")
                    && count_upstream
                {
                    upstream = Some(display(value));
                } else if let Some(value) = header.strip_prefix(b"branch.ab ")
                    && count_upstream
                    && value != b"+? -?"
                {
                    let text = std::str::from_utf8(value).map_err(|_| invalid())?;
                    let (ahead, behind) = text
                        .strip_prefix('+')
                        .and_then(|rest| rest.split_once(" -"))
                        .ok_or_else(invalid)?;
                    counts = Some((
                        ahead.parse().map_err(|_| invalid())?,
                        behind.parse().map_err(|_| invalid())?,
                    ));
                }
            }
            [kind @ (b'1' | b'2' | b'u'), b' ', index, worktree, b' ', ..] => {
                let separators = match kind {
                    b'1' => 8,
                    b'2' => 9,
                    _ => 10,
                };
                let path = record
                    .splitn(separators + 1, |&byte| byte == b' ')
                    .nth(separators)
                    .ok_or_else(invalid)?;
                let original = if *kind == b'2' {
                    Some(records.next().ok_or_else(invalid)?)
                } else {
                    None
                };
                entries.push(entry(*index, *worktree, path, original)?);
            }
            [b'?', b' ', path @ ..] => entries.push(entry(b'.', b'?', path, None)?),
            _ => return Err(invalid()),
        }
    }
    let mut branch = branch.ok_or_else(invalid)?;
    if unborn {
        branch.push_str(" (no commits)");
    } else if branch == "(detached)" {
        let oid = oid.ok_or_else(invalid)?;
        branch = format!("Detached HEAD at {}", display(&oid[..oid.len().min(12)]));
    }
    Ok((
        Some(Status { root, branch, entries }),
        upstream.map(|name| Upstream { name, counts }),
    ))
}

fn entry(index: u8, worktree: u8, path: &[u8], original: Option<&[u8]>) -> io::Result<Entry> {
    if path.is_empty() || original == Some(b"") {
        return Err(invalid());
    }
    Ok(Entry {
        index: char::from(index),
        worktree: char::from(worktree),
        label: display(path),
        path: PathBuf::from(OsStr::from_bytes(path)),
        original: original.map(|bytes| PathBuf::from(OsStr::from_bytes(bytes))),
    })
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "Unexpected Git status output")
}
