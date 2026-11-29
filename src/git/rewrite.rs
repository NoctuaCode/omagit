use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Seek, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::Path,
    process::Stdio,
};

use crate::{index::checked, status::git};

pub(crate) enum Operation { Reword { commit: String, message: String }, Squash { commits: Vec<String> }, Edit { commit: String } }

struct Commit {
    oid: String,
    tree: String,
    parents: Vec<String>,
    name: String,
    email: String,
    date: String,
    message: Vec<u8>,
}

impl Operation {
    pub(crate) fn run(self, root: &Path, branch: &str, tip: &str) -> io::Result<()> {
        if !oid(tip) { return Err(error("Invalid original tip")); }
        let reference = format!("refs/heads/{branch}");
        let actual = checked(git(root).args(["symbolic-ref", "-q", "HEAD"]))?;
        if actual.strip_suffix(b"\n") != Some(reference.as_bytes()) {
            return Err(error("Current branch changed; refresh and confirm again"));
        }
        let actual = checked(git(root).args(["rev-parse", "--verify", &reference]))?;
        if actual.strip_suffix(b"\n") != Some(tip.as_bytes()) {
            return Err(error("Branch tip changed; refresh and confirm again"));
        }
        guard_rewrite(root)?;
        let staged = if matches!(&self, Self::Edit { .. }) { Some(crate::index::staged_tree(root)?) } else { None };
        let status = crate::status::read(root)?.ok_or_else(|| error("Not a Git worktree"))?;
        if staged.is_some() {
            if status.entries.is_empty() || status.entries.iter().any(|entry| entry.worktree != '.' || entry.index == 'U') {
                return Err(error("Stage the intended amendment; resolve unstaged and untracked changes first"));
            }
        } else if !status.entries.is_empty() {
            return Err(error("Rewrite requires a clean worktree and index"));
        }
        guard_operation(root)?;
        let selected = match &self {
            Self::Reword { commit, .. } | Self::Edit { commit } => std::slice::from_ref(commit),
            Self::Squash { commits } if commits.len() >= 2 => commits.as_slice(),
            Self::Squash { .. } => return Err(error("Mark at least two contiguous commits to squash")),
        };
        let mut affected = Vec::new();
        let mut next = Some(tip.to_owned());
        let mut seen = 0;
        while let Some(id) = next {
            if affected.len() == 300 { return Err(error("Rewrite range exceeds the loaded 300 commits")); }
            let commit = Commit::load(root, id)?;
            if commit.parents.len() > 1 { return Err(error("Rewriting merges is not supported")); }
            if selected.contains(&commit.oid) { seen += 1; }
            next = commit.parents.first().cloned();
            affected.push(commit);
            if seen == selected.len() { break; }
        }
        if seen != selected.len() { return Err(error("Selection is not on the current branch")); }
        affected.reverse();
        if affected.iter().take(selected.len()).any(|commit| !selected.contains(&commit.oid)) {
            return Err(error("Select a contiguous range to squash"));
        }
        let original_tip = affected.last().unwrap();
        let edit = staged.as_ref().map(|(_, tree)| {
            if original_tip.tree == *tree { return Err(error("Staged tree has no changes")); }
            original_tip.write_tree(root, Some(tip), tree)
        }).transpose()?;
        let mut parent = affected[0].parents.first().cloned();
        let mut remaining = affected.into_iter();
        match self {
            Self::Reword { message, .. } => {
                let mut commit = remaining.next().unwrap();
                commit.message = format!("{message}\n").into_bytes();
                parent = Some(commit.write(root, parent.as_deref())?);
            }
            Self::Squash { commits } => {
                let mut first = remaining.next().unwrap();
                for commit in remaining.by_ref().take(commits.len() - 1) {
                    first.tree = commit.tree;
                    first.message.extend_from_slice(b"\n");
                    first.message.extend_from_slice(&commit.message);
                }
                parent = Some(first.write(root, parent.as_deref())?);
            }
            Self::Edit { .. } => {
                let mut first = remaining.next().unwrap();
                first.tree = merge_tree(root, tip, &first.oid, edit.as_ref().unwrap())?;
                parent = Some(first.write(root, parent.as_deref())?);
            }
        }
        for mut commit in remaining {
            if edit.is_some() {
                commit.tree = merge_tree(root, commit.parents.first().unwrap(), parent.as_ref().unwrap(), &commit.oid)?;
            }
            parent = Some(commit.write(root, parent.as_deref())?);
        }
        let new_tip = parent.unwrap();
        if let Some((_, expected)) = &staged {
            let result = checked(git(root).args(["rev-parse", "--verify", &format!("{new_tip}^{{tree}}")]))?;
            if result.strip_suffix(b"\n") != Some(expected.as_bytes()) {
                return Err(error("Replaying this edit would change the final staged tree; no branch was changed"));
            }
        }
        publish(root, reference.as_ref(), tip, &new_tip)
    }
}

pub(crate) struct Amend {
    pub reference: OsString,
    pub tip: String,
    staged: Option<Vec<u8>>,
}

impl Amend {
    pub(crate) fn read(root: &Path, include_staged: bool) -> io::Result<Self> {
        guard_operation(root)?;
        guard_rewrite(root)?;
        let reference = head_ref(root)?;
        let tip = branch_tip(root, &reference)
            .map_err(|_| error("There is no HEAD commit to amend"))?;
        let staged = if include_staged {
            let snapshot = staged_changes(root, &tip)?;
            if snapshot.is_empty() { return Err(error("Stage the intended changes before amending")); }
            Some(snapshot)
        } else {
            None
        };
        Ok(Self { reference, tip, staged })
    }

    pub(crate) fn run(self, root: &Path, message: String) -> io::Result<()> {
        let staged = self.staged.as_ref().map(|_| crate::index::staged_tree(root)).transpose()?;
        // Holding the real index lock also blocks a concurrent checkout.
        let _guard = if staged.is_none() { Some(crate::index::guard_index(root)?) } else { None };
        guard_operation(root)?;
        guard_rewrite(root)?;
        if head_ref(root)? != self.reference {
            return Err(error("Current branch changed; refresh and confirm again"));
        }
        if branch_tip(root, &self.reference)? != self.tip {
            return Err(error("Branch tip changed; refresh and confirm again"));
        }
        if let Some(shown) = &self.staged
            && staged_changes(root, &self.tip)? != *shown
        {
            return Err(error("Staged changes changed; refresh and confirm again"));
        }
        let mut commit = Commit::load(root, self.tip)?;
        if staged.is_none() {
            if !checked(git(root).args(["ls-files", "--unmerged", "-z"]))?.is_empty() {
                return Err(error("Resolve unmerged paths before amending"));
            }
            if message.trim().is_empty() { return Err(error("Enter the replacement commit message")); }
            commit.message = message.into_bytes();
            if !commit.message.ends_with(b"\n") { commit.message.push(b'\n'); }
        }
        let tree = staged.as_ref().map_or(commit.tree.as_str(), |(_, tree)| tree.as_str());
        let new_tip = commit.write_parents(root, commit.parents.iter().map(String::as_str), tree)?;
        publish(root, &self.reference, &commit.oid, &new_tip)
    }
}

fn guard_rewrite(root: &Path) -> io::Result<()> {
    let remotes = checked(git(root).arg("remote"))?;
    let remote_refs = checked(git(root).args(["for-each-ref", "--count=1", "refs/remotes"]))?;
    if !remotes.is_empty() || !remote_refs.is_empty() {
        return Err(error("Cannot establish unpublished history for this repository; rewrite blocked"));
    }
    let shallow = checked(git(root).args(["rev-parse", "--is-shallow-repository"]))?;
    if shallow != b"false\n" { return Err(error("Cannot rewrite shallow history")); }
    Ok(())
}

fn guard_operation(root: &Path) -> io::Result<()> {
    let path = checked(git(root).args(["rev-parse", "--absolute-git-dir"]))?;
    let raw = path.strip_suffix(b"\n").ok_or_else(|| error("Git did not report its worktree directory"))?;
    let dir = Path::new(OsStr::from_bytes(raw));
    for marker in ["rebase-merge", "rebase-apply", "sequencer", "CHERRY_PICK_HEAD", "MERGE_HEAD", "REVERT_HEAD", "BISECT_LOG", "BISECT_START"] {
        if dir.join(marker).try_exists()? {
            return Err(error("Finish the active Git operation before rewriting"));
        }
    }
    Ok(())
}

fn head_ref(root: &Path) -> io::Result<OsString> {
    let name = checked(git(root).args(["symbolic-ref", "--quiet", "--no-recurse", "HEAD"]))
        .map_err(|_| error("Check out a local branch before amending"))?;
    if !name.starts_with(b"refs/heads/") || !name.ends_with(b"\n") {
        return Err(error("Check out a local branch before amending"));
    }
    let mut name = name;
    name.pop();
    Ok(OsString::from_vec(name))
}

fn branch_tip(root: &Path, reference: &OsStr) -> io::Result<String> {
    let actual = checked(git(root).args(["rev-parse", "--verify", "--end-of-options"]).arg(reference))?;
    Ok(output_oid(&actual)?.to_owned())
}

fn staged_changes(root: &Path, tip: &str) -> io::Result<Vec<u8>> {
    checked(git(root).arg("--no-replace-objects").env("GIT_NO_LAZY_FETCH", "1").args([
        "diff", "--cached", "--raw", "-z", "--no-abbrev", "--no-renames", "--ignore-submodules=none",
        "--no-ext-diff", "--no-textconv", "--no-color", tip, "--",
    ]))
}

fn publish(root: &Path, reference: &OsStr, tip: &str, new_tip: &str) -> io::Result<()> {
    let mut input = tempfile::tempfile_in(root)?;
    write!(input, "start\ncreate refs/sindri/recovery/{tip} {tip}\noption no-deref\nupdate ")?;
    input.write_all(reference.as_bytes())?;
    write!(input, " {new_tip} {tip}\nprepare\ncommit\n")?;
    input.rewind()?;
    checked(git(root).args(["update-ref", "-m", "Sindri history rewrite", "--stdin"])
        .stdin(Stdio::from(input)))?;
    Ok(())
}

impl Commit {
    fn load(root: &Path, id: String) -> io::Result<Self> {
        let object = checked(git(root).args(["--no-replace-objects", "cat-file", "commit", &id]))?;
        let boundary = object.windows(2).position(|bytes| bytes == b"\n\n").ok_or_else(|| error("Invalid commit object"))?;
        let headers = std::str::from_utf8(&object[..boundary]).map_err(|_| error("Commit headers are not UTF-8"))?;
        let mut tree = None;
        let mut parents = Vec::new();
        let mut author = None;
        for line in headers.lines() {
            if let Some(value) = line.strip_prefix("tree ") { tree = Some(value.to_owned()); }
            else if let Some(value) = line.strip_prefix("parent ") {
                if !oid(value) { return Err(error("Invalid commit parent")); }
                parents.push(value.to_owned());
            }
            else if let Some(value) = line.strip_prefix("author ") { author = Some(value); }
            else if !line.starts_with("committer ") { return Err(error("Cannot rewrite signed commits or commits with extra headers")); }
        }
        let (identity, date) = author.and_then(|author| author.rsplit_once("> ")).ok_or_else(|| error("Invalid author header"))?;
        let (name, email) = identity.rsplit_once(" <").ok_or_else(|| error("Invalid author identity"))?;
        Ok(Self { oid: id, tree: tree.filter(|id| oid(id)).ok_or_else(|| error("Invalid tree"))?, parents,
            name: name.to_owned(), email: email.to_owned(), date: date.to_owned(), message: object[boundary + 2..].to_vec() })
    }

    fn write(&self, root: &Path, parent: Option<&str>) -> io::Result<String> {
        self.write_tree(root, parent, &self.tree)
    }

    fn write_tree(&self, root: &Path, parent: Option<&str>, tree: &str) -> io::Result<String> {
        self.write_parents(root, parent, tree)
    }

    fn write_parents<'a>(&self, root: &Path, parents: impl IntoIterator<Item = &'a str>, tree: &str) -> io::Result<String> {
        let mut command = git(root);
        command.args(["-c", "commit.gpgsign=false", "commit-tree", tree]);
        for parent in parents { command.args(["-p", parent]); }
        let mut message: File = tempfile::tempfile_in(root)?;
        message.write_all(&self.message)?;
        message.rewind()?;
        let result = checked(command.env("GIT_AUTHOR_NAME", &self.name).env("GIT_AUTHOR_EMAIL", &self.email)
            .env("GIT_AUTHOR_DATE", &self.date).stdin(Stdio::from(message)))?;
        Ok(output_oid(&result)?.to_owned())
    }
}

fn merge_tree(root: &Path, base: &str, left: &str, right: &str) -> io::Result<String> {
    let result = git(root).env("GIT_NO_REPLACE_OBJECTS", "1")
        .args(["merge-tree", "--write-tree", &format!("--merge-base={base}"), left, right]).output()?;
    if !result.status.success() {
        return Err(error("The staged edit conflicts when replayed at this commit; branch and index are unchanged"));
    }
    let tree = std::str::from_utf8(&result.stdout).map_err(|_| error("Invalid merge-tree output"))?.trim_end();
    if !oid(tree) { return Err(error("Invalid merged tree")); }
    Ok(tree.to_owned())
}

fn error(message: &'static str) -> io::Error { io::Error::other(message) }
fn output_oid(bytes: &[u8]) -> io::Result<&str> {
    let id = std::str::from_utf8(bytes.strip_suffix(b"\n").unwrap_or(bytes))
        .map_err(|_| error("Invalid commit identity"))?;
    if !oid(id) { return Err(error("Invalid commit identity")); }
    Ok(id)
}
fn oid(value: &str) -> bool { matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) }
