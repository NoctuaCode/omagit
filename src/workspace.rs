use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Change {
    index: u8,
    worktree: u8,
    pub untracked: bool,
    conflict: bool,
    nested: bool,
}

impl Change {
    pub fn staged(&self) -> bool {
        self.index != 0 && !self.conflict
    }

    pub fn unstaged(&self) -> bool {
        self.worktree != 0 || self.untracked || self.conflict
    }

    pub fn is_nested_repository(&self) -> bool {
        self.nested
    }

    pub fn badge(&self) -> &'static str {
        match (
            self.conflict,
            self.untracked,
            self.staged(),
            self.unstaged(),
        ) {
            (true, _, _, _) => "!",
            (_, true, false, _) => "?",
            (_, _, true, true) => "~",
            (_, _, true, false) => "+",
            _ => "•",
        }
    }

    fn tracked(&self) -> bool {
        self.index != 0 || self.worktree != 0 || self.conflict
    }
}

#[derive(Default)]
pub(crate) struct Status {
    pub branch: String,
    pub has_upstream: bool,
    pub ahead_behind: Option<(usize, usize)>,
    head: String,
    pub paths: BTreeMap<PathBuf, Change>,
}

impl Status {
    pub fn detached_branch(&self) -> Option<Branch> {
        (self.branch == "(detached)" && !matches!(self.head.as_str(), "" | "(initial)")).then(
            || Branch {
                name: "Detached HEAD".into(),
                reference: self.head.clone(),
                upstream: String::new(),
            },
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    Staged,
    Unstaged,
    Untracked,
    Committed,
}

impl Layer {
    pub fn title(self) -> &'static str {
        match self {
            Self::Staged => "Staged · HEAD → index",
            Self::Unstaged => "Unstaged · index → working tree",
            Self::Untracked => "Untracked · new file",
            Self::Committed => "Committed",
        }
    }
}

pub(crate) struct Patch {
    pub path: PathBuf,
    pub layer: Layer,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Stage,
    Unstage,
    Discard,
    Stash,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stage => "Stage",
            Self::Unstage => "Unstage",
            Self::Discard => "Discard",
            Self::Stash => "Stash",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Branch {
    pub name: String,
    reference: String,
    upstream: String,
}

impl Branch {
    pub fn remote(&self) -> bool {
        self.reference.starts_with("refs/remotes/")
    }

    pub fn local(&self) -> bool {
        self.reference.starts_with("refs/heads/")
    }

    pub fn display_name(&self) -> String {
        label(self.name.as_bytes())
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }

    pub fn is_current(&self, status: &Status) -> bool {
        self.reference == status.head || (!self.remote() && self.name == status.branch)
    }
}

pub(crate) struct BranchSyncTarget {
    current: String,
    remote: String,
    remote_ref: String,
}

impl BranchSyncTarget {
    pub fn description(&self, action: SyncAction) -> String {
        let current = label(self.current.as_bytes());
        let remote = label(self.remote.as_bytes());
        let reference = label(self.remote_ref.as_bytes());
        if matches!(action, SyncAction::Push) {
            format!("Push {current} to {remote}:{reference}?")
        } else {
            format!("Pull {remote}:{reference} into {current}?")
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SyncAction {
    Fetch,
    Pull,
    Push,
}

impl SyncAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fetch => "Fetch",
            Self::Pull => "Pull",
            Self::Push => "Push",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Replay {
    CherryPick,
    Revert,
}

impl Replay {
    pub fn label(self) -> &'static str {
        match self {
            Self::CherryPick => "Cherry-pick",
            Self::Revert => "Revert",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CommitAction {
    Replay(Replay, Option<usize>),
    Checkout,
    Reset { mixed: bool },
}

impl CommitAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Replay(replay, _) => replay.label(),
            Self::Checkout => "Detached checkout",
            Self::Reset { mixed: false } => "Soft reset",
            Self::Reset { mixed: true } => "Mixed reset",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommitHead {
    pub reference: Option<String>,
    pub oid: String,
}

impl CommitHead {
    pub fn display(&self) -> String {
        self.reference.as_ref().map_or_else(
            || "Detached HEAD".into(),
            |reference| label(reference.as_bytes()),
        )
    }

    fn require_local_branch(&self) -> io::Result<()> {
        if self
            .reference
            .as_deref()
            .is_some_and(|reference| reference.starts_with("refs/heads/"))
        {
            Ok(())
        } else {
            Err(io::Error::other("Check out a local branch first."))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReplayState {
    pub kind: Replay,
    pub oid: String,
}

#[derive(Clone)]
pub(crate) struct CherryPick {
    pub oid: String,
    pub mainline: Option<usize>,
}

pub(crate) struct Workspace {
    pub root: PathBuf,
}

impl Workspace {
    pub fn discover(directory: &Path) -> Option<Self> {
        let output = checked(git(directory).args(["rev-parse", "--show-toplevel"])).ok()?;
        let root = PathBuf::from(OsStr::from_bytes(output.strip_suffix(b"\n")?));
        Some(Self { root })
    }

    fn git(&self) -> Command {
        git(&self.root)
    }

    pub fn submodules(&self) -> io::Result<BTreeSet<PathBuf>> {
        let index = checked(self.git().args(["ls-files", "--stage", "-z"]))?;
        Ok(index
            .split(|&byte| byte == 0)
            .filter_map(|entry| {
                let gitlink = entry.strip_prefix(b"160000 ")?;
                let path = gitlink.splitn(2, |&byte| byte == b'\t').nth(1)?;
                Some(PathBuf::from(OsStr::from_bytes(path)))
            })
            .collect())
    }

    pub fn status(&self) -> io::Result<Status> {
        let bytes = checked(self.git().args([
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--ahead-behind",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--no-renames",
        ]))?;
        let mut status = Status::default();
        for record in bytes.split(|&b| b == 0).filter(|record| !record.is_empty()) {
            if let Some(oid) = record.strip_prefix(b"# branch.oid ") {
                status.head = if oid == b"(initial)" {
                    "(initial)".into()
                } else {
                    parse_oid(oid)?
                };
                continue;
            }
            if let Some(branch) = record.strip_prefix(b"# branch.head ") {
                status.branch = label(branch);
                continue;
            }
            if record.starts_with(b"# branch.upstream ") {
                status.has_upstream = true;
                continue;
            }
            if let Some(counts) = record.strip_prefix(b"# branch.ab ") {
                status.ahead_behind = str::from_utf8(counts).ok().and_then(|counts| {
                    let (ahead, behind) = counts.strip_prefix('+')?.split_once(" -")?;
                    Some((ahead.parse().ok()?, behind.parse().ok()?))
                });
                continue;
            }
            if record.starts_with(b"# ") {
                continue;
            }
            let invalid = || io::Error::other("Unexpected Git status output");
            let (path, index, worktree, untracked, conflict, nested) = match record {
                [kind @ (b'1' | b'u'), b' ', index, worktree, b' ', sub, ..] => {
                    let fields = if *kind == b'1' { 8 } else { 10 };
                    let path = record
                        .splitn(fields + 1, |&b| b == b' ')
                        .nth(fields)
                        .ok_or_else(invalid)?;
                    (path, *index, *worktree, false, *kind == b'u', *sub == b'S')
                }
                [b'?', b' ', path @ ..] => (path, b'.', b'.', true, false, path.ends_with(b"/")),
                _ => return Err(invalid()),
            };
            let path = path.strip_suffix(b"/").unwrap_or(path);
            let path = Path::new(OsStr::from_bytes(path));
            if path.as_os_str().is_empty()
                || path
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)) || part.as_os_str() == ".git")
            {
                return Err(invalid());
            }
            let change = status.paths.entry(path.to_owned()).or_default();
            if !untracked {
                change.index = if index == b'.' { 0 } else { index };
                change.worktree = if worktree == b'.' { 0 } else { worktree };
            }
            change.untracked |= untracked;
            change.conflict |= conflict;
            change.nested |= nested;
        }
        Ok(status)
    }

    pub fn preview(
        &self,
        path: &Path,
        change: &Change,
        patches: &mut Vec<Patch>,
    ) -> io::Result<()> {
        let mut push = |layer, bytes| {
            patches.push(Patch {
                path: path.to_owned(),
                layer,
                bytes,
            })
        };
        if change.staged() {
            push(Layer::Staged, self.diff(path, &["--cached"], false)?);
        }
        if change.worktree != 0 || change.conflict {
            push(Layer::Unstaged, self.diff(path, &[], false)?);
        }
        if change.untracked && !change.nested {
            self.validate_leaf(path)?;
            push(Layer::Untracked, self.diff(path, &["--no-index"], true)?);
        }
        Ok(())
    }

    /// Applies one hunk of `patch` to the index: staged hunks are reversed out, others staged.
    pub fn apply_hunk(&self, patch: &Patch, hunk: &[u8]) -> io::Result<()> {
        match self.status()?.paths.get(&patch.path) {
            Some(change) if !change.nested && !change.conflict => (),
            _ => {
                return Err(io::Error::other(
                    "Resolve conflicts or handle nested repositories separately.",
                ));
            }
        }
        let mut command = self.git();
        command.args(["apply", "--cached", "--whitespace=nowarn"]);
        if patch.layer == Layer::Staged {
            command.arg("--reverse");
        }
        input(command.arg("-"), hunk).map(drop)
    }

    fn diff(&self, path: &Path, mode: &[&str], untracked: bool) -> io::Result<Vec<u8>> {
        let mut command = self.git();
        command
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-relative",
                "--no-renames",
                "--submodule=short",
                // Pin prefixes so `git apply` gets -p1 paths whatever diff.noprefix says.
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--output-indicator-new=+",
                "--output-indicator-old=-",
                "--output-indicator-context= ",
            ])
            .args(mode)
            .arg("--");
        if untracked {
            command.arg("/dev/null");
        }
        let mut child = command
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        const LIMIT: u64 = 512 * 1024;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .expect("piped stdout")
            .take(LIMIT + 1)
            .read_to_end(&mut bytes);
        if read.is_err() || bytes.len() as u64 > LIMIT {
            let _ = child.kill();
        }
        let exit = child.wait()?;
        read?;
        if bytes.len() as u64 > LIMIT {
            return Ok(b"Diff exceeds the 512 KiB preview limit".to_vec());
        }
        if exit.success() || untracked && exit.code() == Some(1) {
            Ok(bytes)
        } else {
            Err(io::Error::other(format!("Git diff failed ({exit})")))
        }
    }

    pub fn apply(&self, action: Action, targets: &BTreeMap<PathBuf, Change>) -> io::Result<()> {
        let current = self.status()?;
        if targets.is_empty()
            || targets
                .iter()
                .any(|(path, before)| current.paths.get(path) != Some(before))
        {
            return Err(io::Error::other(
                "Selection changed on disk. Review the refreshed tree and try again.",
            ));
        }
        for (path, change) in targets {
            if change.nested || (change.conflict && action != Action::Stage) {
                return Err(io::Error::other(
                    "Resolve conflicts or handle nested repositories separately.",
                ));
            }
            self.validate_leaf(path)?;
        }
        match action {
            Action::Stage => paths(
                self.git().args(["add", "--all"]),
                targets
                    .iter()
                    .filter(|(_, change)| change.unstaged())
                    .map(|(path, _)| path),
            ),
            Action::Unstage => {
                let source = self.head_or_empty_tree(&current.head)?;
                paths(
                    self.git()
                        .args(["restore", "--staged", "--source", &source]),
                    targets.keys(),
                )
            }
            Action::Discard => {
                let source = self.head_or_empty_tree(&current.head)?;
                self.discard(targets, &source)
            }
            Action::Stash => self.stash(targets, &current.head),
        }
    }

    fn validate_leaf(&self, path: &Path) -> io::Result<()> {
        let mut directory = self.root.clone();
        for part in path.parent().into_iter().flat_map(Path::components) {
            directory.push(part);
            match fs::symlink_metadata(&directory) {
                Ok(metadata) if metadata.is_dir() => (),
                Ok(_) => return Err(io::Error::other("A parent path is not a directory.")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            }
        }
        match fs::symlink_metadata(self.root.join(path)) {
            Ok(metadata) if metadata.is_file() || metadata.is_symlink() => Ok(()),
            Ok(_) => Err(io::Error::other(
                "A selected path is no longer a regular file or symlink.",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn head_or_empty_tree(&self, head: &str) -> io::Result<String> {
        if head == "(initial)" {
            parse_oid(&input(self.git().arg("mktree"), &[])?)
        } else {
            parse_oid(head.as_bytes())
        }
    }

    fn discard(&self, targets: &BTreeMap<PathBuf, Change>, source: &str) -> io::Result<()> {
        paths(
            self.git()
                .args(["restore", "--source", source, "--staged", "--worktree"]),
            targets
                .iter()
                .filter(|(_, change)| change.tracked())
                .map(|(path, _)| path),
        )?;
        for (path, change) in targets {
            if change.untracked && !change.tracked() {
                self.validate_leaf(path)?;
                fs::remove_file(self.root.join(path))?;
            }
        }
        Ok(())
    }

    fn oid(&self, command: &mut Command) -> io::Result<String> {
        parse_oid(&checked(command)?)
    }

    fn stash(&self, targets: &BTreeMap<PathBuf, Change>, head: &str) -> io::Result<()> {
        if head == "(initial)" {
            return Err(io::Error::other(
                "Git requires a first commit before stashing.",
            ));
        }
        let head = parse_oid(head.as_bytes())?;
        let fingerprint = |path: &Path| -> io::Result<_> {
            match fs::symlink_metadata(self.root.join(path)) {
                Ok(meta) => Ok(Some((
                    meta.dev(),
                    meta.ino(),
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                ))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        };
        let before = targets
            .keys()
            .map(|path| fingerprint(path))
            .collect::<io::Result<Vec<_>>>()?;
        let git_dir = checked(self.git().args(["rev-parse", "--absolute-git-dir"]))?;
        let git_dir = Path::new(OsStr::from_bytes(
            git_dir.strip_suffix(b"\n").unwrap_or(&git_dir),
        ));
        let temp = ScratchIndex::new(git_dir)?;
        let index = || {
            let mut command = self.git();
            command.env("GIT_INDEX_FILE", &temp.index);
            command
        };
        checked(index().args(["read-tree", &head]))?;
        let mut entries = Vec::new();
        let null = "0".repeat(head.len());
        for (path, change) in targets {
            if change.tracked() {
                write!(entries, "0 {null}\t")?;
                entries.extend_from_slice(path.as_os_str().as_bytes());
                entries.push(0);
            }
        }
        let real_index = checked(self.git().args(["ls-files", "--stage", "-z"]))?;
        for entry in real_index
            .split(|&b| b == 0)
            .filter(|entry| !entry.is_empty())
        {
            let (_, path) = entry.split_at(
                entry
                    .iter()
                    .position(|&b| b == b'\t')
                    .ok_or_else(|| io::Error::other("Unexpected Git index entry"))?
                    + 1,
            );
            if targets
                .get(Path::new(OsStr::from_bytes(path)))
                .is_some_and(Change::tracked)
            {
                entries.extend_from_slice(entry);
                entries.push(0);
            }
        }
        // A stash's index parent must contain only the selected staged changes.
        input(
            index().args(["update-index", "-z", "--index-info"]),
            &entries,
        )?;
        let index_tree = self.oid(index().arg("write-tree"))?;
        let index_commit = self.oid(self.git().args([
            "commit-tree",
            &index_tree,
            "-p",
            &head,
            "--no-gpg-sign",
            "-m",
            "index on Omagit stash",
        ]))?;
        paths(
            index().args(["add", "-u"]),
            targets
                .iter()
                .filter(|(_, change)| change.worktree != 0)
                .map(|(path, _)| path),
        )?;
        let worktree = self.oid(index().arg("write-tree"))?;
        let mut commit = self.git();
        commit.args(["commit-tree", &worktree, "-p", &head, "-p", &index_commit]);
        if targets.values().any(|change| change.untracked) {
            checked(index().args(["read-tree", "--empty"]))?;
            paths(
                index().arg("add"),
                targets
                    .iter()
                    .filter(|(_, change)| change.untracked)
                    .map(|(path, _)| path),
            )?;
            let tree = self.oid(index().arg("write-tree"))?;
            let untracked = self.oid(self.git().args([
                "commit-tree",
                &tree,
                "--no-gpg-sign",
                "-m",
                "untracked files on Omagit stash",
            ]))?;
            commit.args(["-p", &untracked]);
        }
        let stash = self.oid(commit.args(["--no-gpg-sign", "-m", "Omagit: selected changes"]))?;
        checked(
            self.git()
                .args(["stash", "store", "-m", "Omagit: selected changes", &stash]),
        )?;
        let cleanup = || {
            let now = targets
                .keys()
                .map(|path| fingerprint(path))
                .collect::<io::Result<Vec<_>>>()?;
            if now != before
                || checked(self.git().args(["ls-files", "--stage", "-z"]))? != real_index
                || self.oid(self.git().args(["rev-parse", "--verify", "HEAD"]))? != head
            {
                return Err(io::Error::other(
                    "The worktree, index, or HEAD changed while saving.",
                ));
            }
            self.discard(targets, &head)
        };
        cleanup().map_err(|error| {
            io::Error::other(format!(
                "Stash saved as {stash}, but cleanup failed: {error}"
            ))
        })
    }

    pub fn branches(&self) -> io::Result<Vec<Branch>> {
        let stdout = checked(self.git().args([
            "for-each-ref",
            "--format=%(refname)%00%(symref)%00%(upstream)",
            "refs/heads",
            "refs/remotes",
        ]))?;
        let mut branches = Vec::new();
        for line in stdout
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
        {
            let fields: Vec<_> = line.split(|&b| b == 0).collect();
            let [reference, symref, upstream] = fields.as_slice() else {
                continue;
            };
            if !symref.is_empty() {
                continue;
            }
            let Ok(reference) = str::from_utf8(reference) else {
                continue;
            };
            let Some(name) = reference
                .strip_prefix("refs/heads/")
                .or_else(|| reference.strip_prefix("refs/remotes/"))
            else {
                continue;
            };
            branches.push(Branch {
                name: name.into(),
                reference: reference.into(),
                upstream: label(upstream),
            });
        }
        Ok(branches)
    }

    pub fn commit_graph(&self, branch: &Branch) -> io::Result<Vec<u8>> {
        // shortcut: show the newest 200 commits to keep branch browsing fast; paginate for older history.
        checked(self.git().args([
            "-c",
            "log.graphColors=red,green,yellow,blue,magenta,cyan",
            "log",
            "--graph",
            "--max-count=200",
            "--color=always",
            "--no-show-signature",
            "--no-notes",
            "--no-patch",
            "--encoding=UTF-8",
            "--decorate=short",
            "--decorate-refs=HEAD",
            "--decorate-refs=refs/heads/*",
            "--decorate-refs=refs/remotes/*",
            "--decorate-refs=refs/stash",
            "--decorate-refs=refs/tags/*",
            "--format=%x00%H%x00%h%x00%d%x00%s%x00  ·  %as · %an",
            &branch.reference,
            "--",
        ]))
    }

    pub fn commit_details(&self, oid: &str) -> io::Result<(String, Vec<Patch>)> {
        let oid = parse_oid(oid.as_bytes())?;
        let stdout = checked(self.git().args([
            "show",
            "--format=fuller",
            "--encoding=UTF-8",
            "--date=iso-strict",
            "--no-color",
            "--no-notes",
            "--no-decorate",
            "--no-show-signature",
            "--no-patch",
            &oid,
            "--",
        ]))?;
        let mut text = String::new();
        let tags = self.commit_tags(&oid)?;
        let mut lines = stdout.split_inclusive(|&byte| byte == b'\n');
        for line in lines.by_ref().take_while(|&line| line != b"\n") {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            text.push_str(&label(line));
            text.push('\n');
        }
        if !tags.is_empty() {
            text.push_str("Tags: ");
            for (index, tag) in tags.iter().enumerate() {
                if index != 0 {
                    text.push_str(", ");
                }
                text.push_str(&label(tag.as_bytes()));
            }
            text.push('\n');
        }
        text.push('\n');
        for line in lines {
            if let Some(line) = line.strip_suffix(b"\n") {
                text.push_str(&label(line));
                text.push('\n');
            } else {
                text.push_str(&label(line));
            }
        }
        let diff = checked(self.git().args([
            "show",
            "--format=",
            "--raw",
            "-z",
            "--patch",
            "--no-color",
            "--no-notes",
            "--no-show-signature",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--no-relative",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--output-indicator-new=+",
            "--output-indicator-old=-",
            "--output-indicator-context= ",
            "--diff-merges=first-parent",
            &oid,
            "--",
        ]))?;
        if diff.is_empty() {
            return Ok((text, Vec::new()));
        }
        // Git emits NUL-delimited raw records, then a second NUL before the patch.
        let invalid = || io::Error::other("Unexpected Git commit diff output");
        let split = diff
            .windows(2)
            .position(|bytes| bytes == b"\0\0")
            .ok_or_else(invalid)?;
        let mut raw = diff[..split].split(|&byte| byte == 0);
        let patch = &diff[split + 2..];
        let mut offsets = patch
            .split_inclusive(|&byte| byte == b'\n')
            .scan(0, |offset, line| {
                let start = *offset;
                *offset += line.len();
                Some((start, line))
            })
            .filter_map(|(offset, line)| line.starts_with(b"diff --git ").then_some(offset))
            .chain(std::iter::once(patch.len()));
        let mut start = offsets.next().ok_or_else(invalid)?;
        let mut patches = Vec::new();
        for end in offsets {
            let header = raw.next().ok_or_else(invalid)?;
            let path = raw.next().ok_or_else(invalid)?;
            if !header.starts_with(b":") || path.is_empty() {
                return Err(invalid());
            }
            patches.push(Patch {
                path: PathBuf::from(OsStr::from_bytes(path)),
                layer: Layer::Committed,
                bytes: patch[start..end].to_vec(),
            });
            start = end;
        }
        if raw.next().is_some() {
            return Err(invalid());
        }
        Ok((text, patches))
    }

    pub fn commit_head(&self) -> io::Result<CommitHead> {
        let reference = self
            .git()
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .output()?;
        let reference = if reference.status.code() == Some(1) {
            None
        } else {
            Some(
                String::from_utf8(output(reference)?.trim_ascii_end().to_vec())
                    .map_err(|_| io::Error::other("Current branch name is not valid UTF-8."))?,
            )
        };
        let oid = self.resolve_oid(OsStr::new("HEAD"))?;
        Ok(CommitHead { reference, oid })
    }

    fn verify_commit_head(&self, head: &CommitHead) -> io::Result<()> {
        if self.commit_head()? == *head {
            Ok(())
        } else {
            Err(io::Error::other("HEAD changed; reopen the confirmation."))
        }
    }

    fn resolve_oid(&self, revision: &OsStr) -> io::Result<String> {
        parse_oid(&checked(
            self.git()
                .args(["rev-parse", "--verify", "--end-of-options"])
                .arg(revision),
        )?)
    }

    fn selected_commit(&self, oid: &str) -> io::Result<String> {
        let oid = parse_oid(oid.as_bytes())?;
        let resolved = self.resolve_oid(OsStr::new(&format!("{oid}^{{commit}}")))?;
        if !resolved.eq_ignore_ascii_case(&oid) {
            return Err(io::Error::other("The selected object is not a commit."));
        }
        Ok(resolved)
    }

    pub fn commit_parents(&self, oid: &str) -> io::Result<Vec<String>> {
        let oid = parse_oid(oid.as_bytes())?;
        parse_commit_parents(&self.commit_format(&oid, "--format=%P")?)
    }

    pub fn pick_info(&self, oid: &str) -> io::Result<(String, Vec<String>)> {
        let oid = self.selected_commit(oid)?;
        let metadata = self.commit_format(&oid, "--format=%P%x00%s")?;
        let mut fields = metadata.splitn(2, |&byte| byte == 0);
        let (Some(parents), Some(subject)) = (fields.next(), fields.next()) else {
            return Err(io::Error::other("Unexpected Git commit metadata"));
        };
        Ok((
            label(subject.strip_suffix(b"\n").unwrap_or(subject)),
            parse_commit_parents(parents)?,
        ))
    }

    fn commit_format(&self, oid: &str, format: &str) -> io::Result<Vec<u8>> {
        checked(self.git().args([
            "show",
            format,
            "--encoding=UTF-8",
            "--no-patch",
            "--no-notes",
            "--no-show-signature",
            "--no-decorate",
            "--no-color",
            oid,
            "--",
        ]))
    }

    fn worktree_git_dir(&self) -> io::Result<PathBuf> {
        let path = checked(self.git().args(["rev-parse", "--absolute-git-dir"]))?;
        Ok(PathBuf::from(OsStr::from_bytes(
            path.strip_suffix(b"\n")
                .ok_or_else(|| io::Error::other("Invalid Git directory output"))?,
        )))
    }

    fn replay_ref(&self, git_dir: &Path, reference: &str) -> io::Result<Option<String>> {
        // Older Git only accepts HEAD or refs/* in show-ref --verify.
        match fs::read(git_dir.join(reference)) {
            Ok(raw) => return parse_oid(&raw).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let result = self
            .git()
            .args(["show-ref", "--verify", "--quiet", "--", reference])
            .output()?;
        if result.status.code() == Some(1) {
            return Ok(None);
        }
        output(result)?;
        parse_oid(&checked(
            self.git()
                .args(["show-ref", "--verify", "--hash", "--", reference]),
        )?)
        .map(Some)
    }

    fn in_merge_or_rebase(&self, git_dir: &Path) -> io::Result<bool> {
        for name in ["MERGE_HEAD", "rebase-apply", "rebase-merge"] {
            if git_dir.join(name).try_exists()? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn pending_replay(&self) -> io::Result<Option<ReplayState>> {
        let git_dir = self.worktree_git_dir()?;
        if self.in_merge_or_rebase(&git_dir)? {
            return Ok(None);
        }
        match (
            self.replay_ref(&git_dir, "CHERRY_PICK_HEAD")?,
            self.replay_ref(&git_dir, "REVERT_HEAD")?,
        ) {
            (Some(oid), None) => Ok(Some(ReplayState {
                kind: Replay::CherryPick,
                oid,
            })),
            (None, Some(oid)) => Ok(Some(ReplayState {
                kind: Replay::Revert,
                oid,
            })),
            (None, None) => Ok(None),
            (Some(_), Some(_)) => Err(io::Error::other("Conflicting Git replay state.")),
        }
    }

    fn require_no_commit_operation(&self, git_dir: &Path) -> io::Result<()> {
        if self.in_merge_or_rebase(git_dir)?
            || git_dir.join("sequencer").try_exists()?
            || self.replay_ref(git_dir, "CHERRY_PICK_HEAD")?.is_some()
            || self.replay_ref(git_dir, "REVERT_HEAD")?.is_some()
        {
            return Err(io::Error::other(
                "Finish the Git operation already in progress first.",
            ));
        }
        Ok(())
    }

    fn require_replay_parent(&self, oid: &str, mainline: Option<usize>) -> io::Result<()> {
        let parents = self.commit_parents(oid)?.len();
        if match mainline {
            Some(parent) => parents > 1 && (1..=parents).contains(&parent),
            None => parents <= 1,
        } {
            Ok(())
        } else {
            Err(io::Error::other(
                "Select a valid mainline parent for a merge commit.",
            ))
        }
    }

    fn require_replay_clean(&self) -> io::Result<()> {
        if checked(self.git().args([
            "status",
            "--porcelain=v1",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ]))?
        .is_empty()
        {
            Ok(())
        } else {
            Err(io::Error::other(
                "Replay requires a clean worktree and index.",
            ))
        }
    }

    fn replay_command(&self, replay: Replay, oid: &str, mainline: Option<usize>) -> Command {
        let mut command = self.git();
        command.args(["-c", "rerere.enabled=false", replay.command(), "--no-edit"]);
        if let Some(parent) = mainline {
            command.arg("--mainline").arg(parent.to_string());
        }
        command.args(["--", oid]);
        command
    }

    pub fn start_commit_action(
        &self,
        action: CommitAction,
        oid: &str,
        head: &CommitHead,
    ) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
        let oid = self.selected_commit(oid)?;
        self.require_no_commit_operation(&self.worktree_git_dir()?)?;
        let mut command = match action {
            CommitAction::Replay(replay, parent) => {
                head.require_local_branch()?;
                self.require_replay_parent(&oid, parent)?;
                self.require_replay_clean()?;
                self.replay_command(replay, &oid, parent)
            }
            CommitAction::Checkout => {
                let mut command = self.git();
                command.args(["checkout", "--detach", "--no-overwrite-ignore", &oid, "--"]);
                command
            }
            CommitAction::Reset { mixed } => {
                head.require_local_branch()?;
                let mode = if mixed { "--mixed" } else { "--soft" };
                let mut command = self.git();
                command.args(["reset", mode, &oid, "--"]);
                command
            }
        };
        self.verify_commit_head(head)?;
        std::thread::Builder::new().spawn(move || checked(&mut command).map(drop))
    }

    pub fn pick_destination_tip(&self, destination: &Branch) -> io::Result<String> {
        if !destination.local() {
            return Err(io::Error::other(
                "Select a local branch to paste picks into.",
            ));
        }
        let raw = checked(self.git().args([
            "show-ref",
            "--verify",
            "--hash",
            "--",
            destination.reference(),
        ]))?;
        self.selected_commit(
            str::from_utf8(&raw).map_err(|_| io::Error::other("Unexpected Git object ID"))?,
        )
    }

    fn require_paste_ready(&self, git_dir: &Path) -> io::Result<()> {
        if git_dir.join("BISECT_START").try_exists()? {
            return Err(io::Error::other(
                "Finish the Git bisect already in progress first.",
            ));
        }
        self.require_no_commit_operation(git_dir)?;
        self.require_replay_clean()
    }

    pub fn start_paste_picks(
        &self,
        destination: &Branch,
        tip: &str,
        from: &CommitHead,
        mut picks: Vec<CherryPick>,
    ) -> io::Result<(std::thread::JoinHandle<io::Result<()>>, mpsc::Receiver<()>)> {
        if picks.is_empty() {
            return Err(io::Error::other("There are no picks to paste."));
        }
        for pick in &mut picks {
            pick.oid = self.selected_commit(&pick.oid)?;
            self.require_replay_parent(&pick.oid, pick.mainline)?;
        }
        let git_dir = self.worktree_git_dir()?;
        self.require_paste_ready(&git_dir)?;
        if self.pick_destination_tip(destination)? != tip {
            return Err(io::Error::other(
                "The destination branch changed; reopen the confirmation.",
            ));
        }
        self.verify_commit_head(from)?;

        let reference = destination.reference();
        let switch = if from.reference.as_deref() == Some(reference) {
            None
        } else {
            let name = &destination.name;
            if matches!(name.as_str(), "-" | "@") {
                return Err(io::Error::other(
                    "Git treats this branch name as a switch shortcut.",
                ));
            }
            let mut command = self.git();
            command.args(["switch", "--no-guess", "--no-overwrite-ignore", "--", name]);
            Some((from.clone(), command))
        };
        let reference = reference.to_owned();
        let tip = tip.to_owned();
        let workspace = Self {
            root: self.root.clone(),
        };
        let (applied, progress) = mpsc::channel();
        let worker = std::thread::Builder::new().spawn(move || {
            if let Some((from, mut command)) = switch {
                workspace.verify_commit_head(&from)?;
                checked(&mut command)?;
                // A post-checkout hook can change the index or worktree.
                workspace.require_paste_ready(&git_dir)?;
            }
            let head = workspace.commit_head()?;
            if head.reference.as_deref() != Some(reference.as_str()) || head.oid != tip {
                return Err(io::Error::other(
                    "The destination branch changed; reopen the confirmation.",
                ));
            }
            for (index, pick) in picks.into_iter().enumerate() {
                if index != 0 {
                    workspace.verify_current_branch(&reference)?;
                }
                checked(&mut workspace.replay_command(
                    Replay::CherryPick,
                    &pick.oid,
                    pick.mainline,
                ))?;
                let _ = applied.send(());
            }
            Ok(())
        })?;
        Ok((worker, progress))
    }

    pub fn start_replay_recovery(
        &self,
        replay: &ReplayState,
        head: &CommitHead,
        abort: bool,
    ) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
        if self.pending_replay()?.as_ref() != Some(replay) {
            return Err(io::Error::other(
                "The pending replay changed; reopen the confirmation.",
            ));
        }
        let mut command = self.git();
        command.env("GIT_EDITOR", "true").args([
            "-c",
            "rerere.enabled=false",
            replay.kind.command(),
            if abort { "--abort" } else { "--continue" },
        ]);
        self.verify_commit_head(head)?;
        std::thread::Builder::new().spawn(move || checked(&mut command).map(drop))
    }

    pub fn create_branch_at_commit(&self, oid: &str, name: &str) -> io::Result<()> {
        self.validate_branch_name(name)?;
        let oid = self.selected_commit(oid)?;
        checked(self.git().args(["branch", "--no-track", "--", name, &oid])).map(drop)
    }

    pub fn commit_tags(&self, oid: &str) -> io::Result<Vec<OsString>> {
        let oid = parse_oid(oid.as_bytes())?;
        let tags = checked(self.git().args([
            "for-each-ref",
            "--sort=refname",
            "--format=%(refname:strip=2)",
            "--points-at",
            &oid,
            "refs/tags/",
        ]))?;
        Ok(tags
            .split(|&byte| byte == b'\n')
            .filter(|name| !name.is_empty())
            .map(|name| OsStr::from_bytes(name).to_owned())
            .collect())
    }

    fn tag_ref(&self, name: &OsStr) -> io::Result<OsString> {
        let mut reference = OsString::from("refs/tags/");
        reference.push(name);
        checked(self.git().arg("check-ref-format").arg(&reference))?;
        Ok(reference)
    }

    pub fn create_commit_tag(
        &self,
        oid: &str,
        name: &str,
        message: Option<&str>,
    ) -> io::Result<()> {
        self.tag_ref(OsStr::new(name))?;
        let oid = self.selected_commit(oid)?;
        let mut command = self.git();
        command.args(["tag", "--no-sign"]);
        if let Some(message) = message {
            let terminated;
            let message = if message.ends_with('\n') {
                message
            } else {
                terminated = format!("{message}\n");
                &terminated
            };
            command.args(["--annotate", "--cleanup=verbatim", "--message", message]);
        }
        checked(command.args(["--", name, &oid])).map(drop)
    }

    pub fn delete_commit_tag(&self, oid: &str, name: &OsStr) -> io::Result<()> {
        let oid = parse_oid(oid.as_bytes())?;
        let reference = self.tag_ref(name)?;
        let raw = parse_oid(&checked(
            self.git()
                .args(["show-ref", "--verify", "--hash", "--"])
                .arg(&reference),
        )?)?;
        // Peel the captured object, not the ref, so the check and deletion use the same value.
        let target = self.resolve_oid(OsStr::new(&format!("{raw}^{{commit}}")))?;
        if !target.eq_ignore_ascii_case(&oid) {
            return Err(io::Error::other(
                "The tag no longer points to the selected commit.",
            ));
        }
        checked(
            self.git()
                .args(["update-ref", "--no-deref", "-d"])
                .arg(reference)
                .arg(raw),
        )
        .map(drop)
    }

    pub fn switch(&self, branch: &Branch) -> io::Result<()> {
        let mut command = self.git();
        command.args(["switch", "--no-guess"]);
        if branch.remote() {
            let locals = self.branches()?;
            if let Some(local) = locals
                .iter()
                .find(|local| !local.remote() && local.upstream == branch.reference)
            {
                command.args(["--", &local.name]);
            } else {
                let preferred = branch
                    .name
                    .split_once('/')
                    .map_or(branch.name.as_str(), |(_, name)| name);
                let name = if locals
                    .iter()
                    .any(|local| !local.remote() && local.name == preferred)
                {
                    &branch.name
                } else {
                    preferred
                };
                command.args(["--track", "-c", name, "--", &branch.reference]);
            }
        } else {
            command.args(["--", &branch.name]);
        }
        checked(&mut command).map(drop)
    }

    pub fn create_branch(&self, name: &str) -> io::Result<()> {
        self.validate_branch_name(name)?;
        checked(self.git().args(["switch", "--no-track", "-c", name])).map(drop)
    }

    fn validate_branch_name(&self, name: &str) -> io::Result<()> {
        if name.starts_with('-') || name.starts_with("@{") {
            return Err(io::Error::other("Invalid branch name."));
        }
        checked(self.git().args(["check-ref-format", "--branch", name])).map(drop)
    }

    pub fn create_branch_from(&self, source: &Branch, name: &str) -> io::Result<()> {
        self.validate_branch_name(name)?;
        checked(
            self.git()
                .args(["branch", "--no-track", "--", name, &source.reference]),
        )
        .map(drop)
    }

    pub fn rename_branch(&self, branch: &Branch, name: &str) -> io::Result<()> {
        self.validate_branch_name(name)?;
        checked(
            self.git()
                .args(["branch", "--move", "--", &branch.name, name]),
        )
        .map(drop)
    }

    pub fn delete_branch(&self, branch: &Branch) -> io::Result<()> {
        checked(self.git().args(["branch", "--delete", "--", &branch.name])).map(drop)
    }

    pub fn branch_upstream(&self, branch: &Branch, upstream: Option<&Branch>) -> io::Result<()> {
        let mut command = self.git();
        command.arg("branch");
        if let Some(upstream) = upstream {
            command.args(["--set-upstream-to", &upstream.reference]);
        } else {
            command.arg("--unset-upstream");
        }
        checked(command.args(["--", &branch.name])).map(drop)
    }

    pub fn current_branch_ref(&self) -> io::Result<String> {
        let reference = checked(self.git().args(["symbolic-ref", "--quiet", "HEAD"]))
            .map_err(|_| io::Error::other("Check out a local branch first."))?;
        String::from_utf8(reference.trim_ascii_end().to_vec())
            .map_err(|_| io::Error::other("Current branch name is not valid UTF-8."))
    }

    fn verify_current_branch(&self, expected: &str) -> io::Result<()> {
        if self.current_branch_ref()? != expected {
            return Err(io::Error::other(
                "The checked-out branch changed; reopen the command.",
            ));
        }
        Ok(())
    }

    pub fn integrate_branch(
        &self,
        selected: &Branch,
        current: &str,
        rebase: bool,
    ) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
        self.verify_current_branch(current)?;
        if !self.status()?.paths.is_empty() {
            return Err(io::Error::other(
                "Commit or stash changes before merging or rebasing.",
            ));
        }
        let mut command = self.git();
        command.env("GIT_EDITOR", "true");
        if rebase {
            command.args(["rebase", "--no-autostash", "--no-update-refs"]);
        } else {
            command.args([
                "merge",
                "--no-edit",
                "--no-autostash",
                "--no-squash",
                "--ff",
            ]);
        }
        command.args(["--", &selected.reference]);
        std::thread::Builder::new().spawn(move || checked(&mut command).map(drop))
    }

    fn config_value(&self, key: &str) -> io::Result<Option<String>> {
        let result = self
            .git()
            .args(["config", "--null", "--get", key])
            .output()?;
        if result.status.code() == Some(1) {
            return Ok(None);
        }
        let bytes = output(result)?;
        let value = bytes.strip_suffix(b"\0").unwrap_or(&bytes);
        str::from_utf8(value)
            .map(|value| Some(value.to_owned()))
            .map_err(|_| io::Error::other("Git tracking configuration is not valid UTF-8."))
    }

    pub fn branch_sync_target(&self, action: SyncAction) -> io::Result<BranchSyncTarget> {
        let current = self.current_branch_ref()?;
        let name = current
            .strip_prefix("refs/heads/")
            .ok_or_else(|| io::Error::other("Check out a local branch first."))?;
        let upstream_remote = self.config_value(&format!("branch.{name}.remote"))?;
        let upstream_ref = self.config_value(&format!("branch.{name}.merge"))?;
        let (remote, remote_ref) = if matches!(action, SyncAction::Push) {
            let mut remote = None;
            for key in [
                format!("branch.{name}.pushRemote"),
                "remote.pushDefault".into(),
            ] {
                if let Some(value) = self.config_value(&key)? {
                    remote = Some(value);
                    break;
                }
            }
            let remote = match remote.or_else(|| upstream_remote.clone()) {
                Some(remote) if remote == "." => {
                    return Err(io::Error::other(
                        "Configure a non-local push remote for this branch.",
                    ));
                }
                Some(remote) => remote,
                None => {
                    let remotes = checked(self.git().arg("remote"))?;
                    let names = str::from_utf8(remotes.trim_ascii_end())
                        .map_err(|_| io::Error::other("Remote names are not valid UTF-8."))?;
                    let mut names = names.lines();
                    let first = names
                        .next()
                        .ok_or_else(|| io::Error::other("No Git remote configured."))?;
                    if names.clone().next().is_none() {
                        first.into()
                    } else if first == "origin" || names.any(|name| name == "origin") {
                        "origin".into()
                    } else {
                        return Err(io::Error::other(
                            "Configure a push remote for the checked-out branch.",
                        ));
                    }
                }
            };
            let destination = upstream_ref
                .filter(|reference| {
                    upstream_remote.as_deref() == Some(remote.as_str())
                        && reference.starts_with("refs/heads/")
                })
                .unwrap_or_else(|| current.clone());
            (remote, destination)
        } else {
            upstream_remote.zip(upstream_ref).ok_or_else(|| {
                io::Error::other("Set an upstream for the checked-out branch first.")
            })?
        };
        if !remote_ref.starts_with("refs/heads/") {
            return Err(io::Error::other("This command requires a branch upstream."));
        }
        if remote != "." {
            let mut command = self.git();
            command.args(["remote", "get-url"]);
            if matches!(action, SyncAction::Push) {
                command.arg("--push");
            }
            checked(command.args(["--", &remote]))?;
        }
        checked(self.git().args(["check-ref-format", &remote_ref]))?;
        Ok(BranchSyncTarget {
            current,
            remote,
            remote_ref,
        })
    }

    pub fn start_branch_sync(
        &self,
        action: SyncAction,
        target: &BranchSyncTarget,
        options: &[&str],
    ) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
        self.verify_current_branch(&target.current)?;
        let mut command = self.git();
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true");
        if matches!(action, SyncAction::Push) {
            command
                .args([
                    "push",
                    "--no-force",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                ])
                .args(options)
                .args([
                    "--",
                    &target.remote,
                    &format!("{}:{}", target.current, target.remote_ref),
                ]);
        } else {
            command
                .args([
                    "-c",
                    "rebase.updateRefs=false",
                    "pull",
                    "--no-squash",
                    "--no-autostash",
                    "--no-edit",
                    "--no-recurse-submodules",
                ])
                .args(options)
                .args(["--", &target.remote, &target.remote_ref]);
        }
        std::thread::Builder::new().spawn(move || checked(&mut command).map(drop))
    }

    pub fn commit(&self, message: &str, options: &[&str]) -> io::Result<()> {
        if !options.contains(&"--amend")
            && !options.contains(&"--allow-empty")
            && !self.status()?.paths.values().any(Change::staged)
        {
            return Err(io::Error::other("No staged changes to commit."));
        }
        checked(self.git().arg("commit").args(options).args(["-m", message])).map(drop)
    }

    pub fn last_commit_message(&self) -> io::Result<String> {
        let message = checked(self.git().args(["log", "-1", "--format=%B"]))?;
        Ok(String::from_utf8_lossy(message.trim_ascii_end())
            .chars()
            .filter(|ch| matches!(ch, '\t' | '\n') || !ch.is_control())
            .collect())
    }

    fn force_push_target(&self) -> io::Result<(std::ffi::OsString, std::ffi::OsString)> {
        let branch = checked(self.git().args(["symbolic-ref", "HEAD"]))?;
        let target = checked(self.git().args([
            OsStr::new("for-each-ref"),
            OsStr::new("--format=%(upstream:remotename)%00%(upstream:remoteref)"),
            OsStr::from_bytes(branch.trim_ascii_end()),
        ]))?;
        let mut fields = target.trim_ascii_end().splitn(2, |&byte| byte == 0);
        let remote = fields.next().unwrap_or_default();
        let reference = fields.next().unwrap_or_default();
        if remote.is_empty() || remote == b"." || !reference.starts_with(b"refs/heads/") {
            return Err(io::Error::other(
                "Force push requires a remote upstream branch.",
            ));
        }
        checked(self.git().args(["rev-parse", "--verify", "@{upstream}"]))?;
        let mut refspec = std::ffi::OsString::from("HEAD:");
        refspec.push(OsStr::from_bytes(reference));
        Ok((OsStr::from_bytes(remote).to_owned(), refspec))
    }

    pub fn start_sync(
        &self,
        action: SyncAction,
        options: &[&str],
    ) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
        let mut command = self.git();
        command.env("GIT_TERMINAL_PROMPT", "0");
        if matches!(action, SyncAction::Push) && options.contains(&"--set-upstream") {
            command.args(["-c", "push.autoSetupRemote=true"]);
        }
        command.args(match action {
            SyncAction::Fetch => &["fetch", "--no-recurse-submodules"][..],
            SyncAction::Pull => &[
                "pull",
                "--no-squash",
                "--no-autostash",
                "--no-edit",
                "--no-recurse-submodules",
            ],
            SyncAction::Push => &["push", "--recurse-submodules=no"],
        });
        command.args(options);
        if options.contains(&"--force-with-lease") {
            let (remote, refspec) = self.force_push_target()?;
            command
                .args(["--force-if-includes", "--no-follow-tags", "--"])
                .arg(remote)
                .arg(refspec);
        }
        std::thread::Builder::new().spawn(move || checked(&mut command).map(drop))
    }
}

fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os().filter(|(key, _)| key.as_bytes().starts_with(b"GIT_")) {
        command.env_remove(key);
    }
    command
        .current_dir(root)
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
        ])
        .stdin(Stdio::null());
    command
}

fn checked(command: &mut Command) -> io::Result<Vec<u8>> {
    output(command.output()?)
}

fn output(result: std::process::Output) -> io::Result<Vec<u8>> {
    if result.status.success() {
        Ok(result.stdout)
    } else if result.stderr.is_empty() {
        Err(io::Error::other(format!("Git failed ({})", result.status)))
    } else {
        Err(io::Error::other(label(result.stderr.trim_ascii())))
    }
}

fn input(command: &mut Command, bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    std::thread::scope(|scope| {
        let write = scope.spawn(move || stdin.write_all(bytes));
        let result = output(child.wait_with_output()?);
        let written = write.join().expect("Git input writer");
        result.and_then(|stdout| written.map(|()| stdout))
    })
}

fn paths<'a>(command: &mut Command, paths: impl Iterator<Item = &'a PathBuf>) -> io::Result<()> {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend_from_slice(path.as_os_str().as_bytes());
        bytes.push(0);
    }
    if !bytes.is_empty() {
        input(
            command.args(["--pathspec-from-file=-", "--pathspec-file-nul"]),
            &bytes,
        )?;
    }
    Ok(())
}

fn parse_oid(output: &[u8]) -> io::Result<String> {
    let oid = output.trim_ascii();
    if !matches!(oid.len(), 40 | 64) || !oid.iter().all(u8::is_ascii_hexdigit) {
        return Err(io::Error::other("Unexpected Git object ID"));
    }
    Ok(String::from_utf8_lossy(oid).into_owned())
}

fn parse_commit_parents(output: &[u8]) -> io::Result<Vec<String>> {
    output
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|parent| !parent.is_empty())
        .map(parse_oid)
        .collect()
}

struct ScratchIndex {
    directory: PathBuf,
    index: PathBuf,
}

impl ScratchIndex {
    fn new(parent: &Path) -> io::Result<Self> {
        for attempt in 0..100 {
            let directory = parent.join(format!("omagit-stash-{}-{attempt}", std::process::id()));
            match fs::create_dir(&directory) {
                Ok(()) => {
                    return Ok(Self {
                        index: directory.join("index"),
                        directory,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("Could not allocate temporary stash index"))
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.index);
        let _ = fs::remove_dir(&self.directory);
    }
}

#[expect(dead_code, reason = "retained for hosted project discovery")]
pub(crate) fn remote_host(root: &Path) -> Option<String> {
    let urls =
        checked(git(root).args(["config", "--null", "--get-regexp", r"^remote\..*\.url$"])).ok()?;
    urls.split(|&b| b == 0)
        .filter_map(|record| {
            let record = str::from_utf8(record).ok()?;
            let (key, url) = record.split_once('\n')?;
            let authority = if let Some((scheme, rest)) = url.split_once("://") {
                if scheme == "file" {
                    return None;
                }
                rest.split('/').next()?
            } else {
                let (host, _) = url.split_once(':')?;
                if host.contains('/') {
                    return None;
                }
                host
            };
            let host = authority.rsplit('@').next()?;
            let host = if host.starts_with('[') {
                &host[..=host.find(']')?]
            } else {
                host.split(':').next()?
            };
            let host = host.trim_end_matches('.');
            (!host.is_empty()).then_some((key != "remote.origin.url", host))
        })
        .min_by_key(|(not_origin, _)| *not_origin)
        .map(|(_, host)| host.to_ascii_lowercase())
}

pub(crate) fn label(bytes: &[u8]) -> String {
    let mut result = String::new();
    for c in String::from_utf8_lossy(bytes).chars() {
        if c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            result.extend(c.escape_default());
        } else {
            result.push(c);
        }
    }
    result
}

pub(crate) fn path_label(path: &Path) -> String {
    label(path.as_os_str().as_bytes())
}
