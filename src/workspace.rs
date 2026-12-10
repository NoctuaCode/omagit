use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    Staged,
    Unstaged,
    Untracked,
}

impl Layer {
    pub fn title(self) -> &'static str {
        match self {
            Self::Staged => "Staged · HEAD → index",
            Self::Unstaged => "Unstaged · index → working tree",
            Self::Untracked => "Untracked · new file",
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

pub(crate) struct Workspace {
    pub root: PathBuf,
    pub host: Option<String>,
}

impl Workspace {
    pub fn discover(directory: &Path) -> Option<Self> {
        let output = checked(git(directory).args(["rev-parse", "--show-toplevel"])).ok()?;
        let root = PathBuf::from(OsStr::from_bytes(output.strip_suffix(b"\n")?));
        let host = remote_host(&root);
        Some(Self { root, host })
    }

    fn git(&self) -> Command {
        git(&self.root)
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
        if change.untracked {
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
            "index on Sindri stash",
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
                "untracked files on Sindri stash",
            ]))?;
            commit.args(["-p", &untracked]);
        }
        let stash = self.oid(commit.args(["--no-gpg-sign", "-m", "Sindri: selected changes"]))?;
        checked(
            self.git()
                .args(["stash", "store", "-m", "Sindri: selected changes", &stash]),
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
        if name.starts_with('-') || name.starts_with("@{") {
            return Err(io::Error::other("Invalid branch name."));
        }
        checked(self.git().args(["check-ref-format", "--branch", name]))?;
        checked(self.git().args(["switch", "--no-track", "-c", name])).map(drop)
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

struct ScratchIndex {
    directory: PathBuf,
    index: PathBuf,
}

impl ScratchIndex {
    fn new(parent: &Path) -> io::Result<Self> {
        for attempt in 0..100 {
            let directory = parent.join(format!("sindri-stash-{}-{attempt}", std::process::id()));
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

fn remote_host(root: &Path) -> Option<String> {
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
