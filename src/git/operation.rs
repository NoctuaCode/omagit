use std::{ffi::OsStr, fs, io, os::unix::ffi::OsStrExt, path::Path};

use crate::{index::checked, status};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Continue,
    Abort,
    Skip,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Operation {
    kind: Kind,
    head: Vec<u8>,
    state: Vec<Option<Vec<u8>>>,
}

impl Operation {
    pub(crate) fn read(root: &Path) -> io::Result<Option<Self>> {
        let dir = checked(status::git(root).args(["rev-parse", "--absolute-git-dir"]))?;
        let dir = Path::new(OsStr::from_bytes(dir.strip_suffix(b"\n").ok_or_else(
            || io::Error::other("Could not read the worktree Git directory"),
        )?));
        let mut todo = None;
        // A rebase can itself stop at a merge or cherry-pick.
        let (kind, markers): (_, &[_]) = if dir.join("rebase-merge").try_exists()? {
            (
                Kind::Rebase,
                &[
                    "rebase-merge/head-name",
                    "rebase-merge/orig-head",
                    "rebase-merge/onto",
                    "rebase-merge/msgnum",
                    "REBASE_HEAD",
                ],
            )
        } else if dir.join("rebase-apply").try_exists()? {
            if !dir.join("rebase-apply/rebasing").try_exists()? {
                (Kind::Other, &[])
            } else {
                (
                    Kind::Rebase,
                    &[
                        "rebase-apply/head-name",
                        "rebase-apply/orig-head",
                        "rebase-apply/onto",
                        "rebase-apply/next",
                        "REBASE_HEAD",
                    ],
                )
            }
        } else {
            todo = read_optional(&dir.join("sequencer/todo"))?;
            let next = todo.as_deref().and_then(|bytes| {
                bytes
                    .split(|&byte| byte == b'\n')
                    .map(<[u8]>::trim_ascii)
                    .find(|line| !line.is_empty() && !line.starts_with(b"#"))
            });
            if next.is_some_and(|line| line.starts_with(b"pick "))
                || dir.join("CHERRY_PICK_HEAD").try_exists()?
            {
                (
                    Kind::CherryPick,
                    &["CHERRY_PICK_HEAD", "sequencer/head", "sequencer/todo"],
                )
            } else if next.is_some_and(|line| line.starts_with(b"revert "))
                || dir.join("REVERT_HEAD").try_exists()?
            {
                (
                    Kind::Revert,
                    &["REVERT_HEAD", "sequencer/head", "sequencer/todo"],
                )
            } else if dir.join("MERGE_HEAD").try_exists()? {
                (Kind::Merge, &["MERGE_HEAD", "ORIG_HEAD", "MERGE_AUTOSTASH"])
            } else if todo.is_some() {
                (Kind::Other, &[])
            } else {
                return Ok(None);
            }
        };
        let head = checked(status::git(root).args(["rev-parse", "--verify", "HEAD"]))?;
        let state = markers
            .iter()
            .map(|file| {
                if *file == "sequencer/todo" {
                    Ok(todo.take())
                } else {
                    read_optional(&dir.join(file))
                }
            })
            .collect::<io::Result<_>>()?;
        Ok(Some(Self { kind, head, state }))
    }

    pub(crate) fn label(&self) -> &'static str {
        match self.kind {
            Kind::Merge => "Merge",
            Kind::Rebase => "Rebase",
            Kind::CherryPick => "Cherry-pick",
            Kind::Revert => "Revert",
            Kind::Other => "Unsupported Git operation",
        }
    }

    pub(crate) fn at(&self) -> &str {
        // rev-parse returns an ASCII object ID, followed by a newline.
        std::str::from_utf8(self.head.get(..12).unwrap_or_default()).unwrap_or_default()
    }

    pub(crate) fn allows(&self, action: Action) -> bool {
        self.kind != Kind::Other && (action != Action::Skip || self.kind != Kind::Merge)
    }

    pub(crate) fn run(self, root: &Path, action: Action) -> io::Result<()> {
        let status = status::read(root)?.filter(|status| status.root == root);
        let Some(status) = status else {
            return Err(io::Error::other("Checkout changed; refresh Status"));
        };
        if action == Action::Continue && status.entries.iter().any(status::Entry::conflicted) {
            return Err(io::Error::other(
                "Mark all conflicted paths resolved before continuing",
            ));
        }
        if !self.allows(action) || Self::read(root)?.as_ref() != Some(&self) {
            return Err(io::Error::other(
                "Git operation changed; refresh Status and confirm again",
            ));
        }
        let command = match self.kind {
            Kind::Merge => "merge",
            Kind::Rebase => "rebase",
            Kind::CherryPick => "cherry-pick",
            Kind::Revert => "revert",
            Kind::Other => unreachable!(),
        };
        let flag = match action {
            Action::Continue => "--continue",
            Action::Abort => "--abort",
            Action::Skip => "--skip",
        };
        checked(
            status::git(root)
                .args([command, flag])
                .env("GIT_EDITOR", "true"),
        )?;
        Ok(())
    }
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
