use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
};

use crate::{
    index::checked,
    status::{display, git},
};

const PATCH_LIMIT: usize = 512 * 1024;
const COMMIT_FORMAT: &str = "--pretty=tformat:%H%x00%P%x00%an%x00%aI%x00%s";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Commit {
    pub oid: String,
    pub parents: Vec<String>,
    pub author: String,
    pub date: String,
    pub subject: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Branch {
    pub name: OsString,
    pub oid: String,
    pub remote: bool,
    pub current: bool,
    pub checked_out: bool,
    pub(crate) reference: OsString,
    pub(crate) upstream: Option<OsString>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Tag {
    pub(crate) name: OsString,
    pub(crate) oid: String,
    pub(crate) reference: OsString,
}

#[derive(Clone, Default)]
pub(crate) enum HistorySource {
    #[default]
    Head,
    Ref(String),
    Path(String),
    Author(String),
    Message(String),
    Oid(String),
    Reflog,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Stash {
    pub oid: String,
    pub selector: String,
    pub subject: String,
    pub date: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ChangedFile {
    pub path: PathBuf,
    pub original: Option<PathBuf>,
    pub status: char,
    old_mode: Mode,
    new_mode: Mode,
    comparison: Arc<Comparison>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Absent,
    Regular,
    Executable,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DiffSide {
    Commit(Option<usize>),
    StashTracked,
    StashUntracked,
}

#[derive(Debug, Eq, PartialEq)]
struct Comparison {
    source: String,
    base: Option<String>,
    tip: Option<String>, // Otherwise the source object itself is the diff destination.
    side: DiffSide,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct GraphRow {
    pub lane: usize,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

pub(crate) fn commits(root: &Path, tip: Option<&str>, limit: usize) -> io::Result<Vec<Commit>> {
    let head = if tip.is_none() { head_oid(root)? } else { None };
    history_page(
        root,
        &HistorySource::Head,
        tip.or(head.as_deref()),
        0,
        limit,
    )
}

pub(crate) fn history_page(
    root: &Path,
    source: &HistorySource,
    head: Option<&str>,
    skip: usize,
    limit: usize,
) -> io::Result<Vec<Commit>> {
    let mut command = local_git(root);
    // https://git-scm.com/docs/git-log#_commit_limiting
    command.args([
        "--literal-pathspecs",
        "log",
        "--no-patch",
        "--no-show-signature",
        "--no-color",
        "--no-notes",
        "--no-decorate",
        "-z",
    ]);
    command
        .arg(format!("--skip={skip}"))
        .arg(format!("--max-count={limit}"));
    if matches!(source, HistorySource::Reflog) {
        if head.is_none() {
            return Ok(Vec::new());
        }
        command.args([
            "--walk-reflogs",
            "--pretty=tformat:%H%x00%P%x00%an%x00%aI%x00%gd %gs",
            "HEAD",
            "--",
        ]);
        return parse_commits(&checked(&mut command)?);
    }
    command.args(["--topo-order", COMMIT_FORMAT]);
    match source {
        HistorySource::Head => {
            let Some(tip) = head else {
                return Ok(Vec::new());
            };
            command.arg(oid(tip.as_bytes())?);
        }
        HistorySource::Ref(reference) => {
            command.arg(resolve_commit(root, reference)?);
        }
        HistorySource::Path(_) => {
            command.args(["--full-history", "--all"]);
        }
        HistorySource::Author(query) | HistorySource::Message(query) => {
            let option = if matches!(source, HistorySource::Author(_)) {
                "--author="
            } else {
                "--grep="
            };
            command
                .args(["--all", "--fixed-strings", "--regexp-ignore-case"])
                .arg(format!("{option}{query}"));
        }
        HistorySource::Oid(prefix) => {
            if skip != 0 {
                return Ok(Vec::new());
            }
            let id = resolve_oid_prefix(root, prefix)?;
            command.arg(exact_commit(root, &id)?).arg("--max-count=1");
        }
        HistorySource::Reflog => unreachable!(),
    }
    command.arg("--");
    if let HistorySource::Path(path) = source {
        command.arg(path);
    }
    parse_commits(&checked(&mut command)?)
}

fn resolve_oid_prefix(root: &Path, prefix: &str) -> io::Result<String> {
    if !(4..=64).contains(&prefix.len()) || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(rejected(
            "Enter at least four hexadecimal digits of a commit ID",
        ));
    }
    let argument = format!("--disambiguate={}", prefix.to_ascii_lowercase());
    let result = checked(local_git(root).args(["rev-parse", &argument]))?;
    let mut matches = result
        .split(|&b| b == b'\n')
        .filter(|part| !part.is_empty());
    let Some(first) = matches.next() else {
        return Err(rejected("No matching object ID"));
    };
    if matches.next().is_some() {
        return Err(rejected("Object ID prefix is ambiguous"));
    }
    Ok(oid(first)?.into())
}

fn resolve_commit(root: &Path, reference: &str) -> io::Result<String> {
    if reference.is_empty() || reference.bytes().any(|b| b.is_ascii_control()) {
        return Err(rejected("Enter a Git ref or commit ID"));
    }
    let output = checked(local_git(root).args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{reference}^{{commit}}"),
    ]))?;
    Ok(output_oid(&output)?.into())
}

pub(crate) fn compare(root: &Path, before: &str, after: &str) -> io::Result<String> {
    let before = resolve_commit(root, before)?;
    let after = resolve_commit(root, after)?;
    let mut command = local_git(root);
    command.args([
        "diff",
        "--patch",
        "--no-color",
        "--no-color-moved",
        "--no-ext-diff",
        "--no-textconv",
        "--no-relative",
        "--submodule=short",
        "--ignore-submodules=none",
        "--find-renames=50%",
        "-l1000",
    ]);
    command.args([before.as_str(), after.as_str(), "--"]);
    let patch = bounded_patch(command)?;
    let mut text = format!("From: {before}\nTo: {after}\n\n");
    if patch.is_empty() {
        text.push_str("No tree changes");
    } else {
        text.push_str(&String::from_utf8_lossy(&patch));
    }
    Ok(text)
}

pub(crate) fn compare_series(
    root: &Path,
    old: (&str, &str),
    new: (&str, &str),
) -> io::Result<String> {
    let range = |(base, tip)| -> io::Result<String> {
        Ok(format!(
            "{}..{}",
            resolve_commit(root, base)?,
            resolve_commit(root, tip)?
        ))
    };
    let old = range(old)?;
    let new = range(new)?;
    let mut command = local_git(root);
    command.args([
        "range-diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-notes",
        old.as_str(),
        new.as_str(),
        "--",
    ]);
    let patch = bounded_patch(command)?;
    let mut text = format!("Old: {old}\nNew: {new}\n\n");
    text.push_str(&String::from_utf8_lossy(&patch));
    Ok(text)
}

fn parse_commits(bytes: &[u8]) -> io::Result<Vec<Commit>> {
    parse_records(bytes, |[id, parents, author, date, subject]| {
        Ok(Commit {
            oid: oid(id)?.into(),
            parents: parents
                .split(|&b| b == b' ')
                .filter(|p| !p.is_empty())
                .map(|p| oid(p).map(str::to_owned))
                .collect::<io::Result<_>>()?,
            author: display(author),
            date: display(date),
            subject: display(subject),
        })
    })
}

pub(crate) fn branches(root: &Path) -> io::Result<Vec<Branch>> {
    // Git refnames cannot contain control bytes; use NUL for fields and LF for records.
    // Keep the full ref for operations rather than trusting Git's ambiguous short-name rules.
    let bytes = checked(local_git(root).args([
        "for-each-ref", "--sort=refname", "--no-color",
        "--format=%(refname)%00%(objectname)%00%(HEAD)%00%(symref)%00%(worktreepath)%00%(upstream)%00",
        "refs/heads/", "refs/remotes/",
    ]))?;
    let mut output = Vec::new();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let [reference, id, head, symbolic, worktree, upstream] = fields(&mut rest)?;
        rest = rest.strip_prefix(b"\n").ok_or_else(invalid)?;
        if !symbolic.is_empty() {
            continue;
        } // e.g. origin/HEAD is only an alias.
        let (short, remote) = if let Some(name) = reference.strip_prefix(b"refs/heads/") {
            (name, false)
        } else if let Some(name) = reference.strip_prefix(b"refs/remotes/") {
            (name, true)
        } else {
            return Err(invalid());
        };
        if short.is_empty() || !matches!(head, b"*" | b" ") {
            return Err(invalid());
        }
        let current = head == b"*";
        let upstream = (!upstream.is_empty()).then(|| OsStr::from_bytes(upstream).to_owned());
        output.push(Branch {
            name: OsStr::from_bytes(short).to_owned(),
            oid: oid(id)?.into(),
            remote,
            current,
            checked_out: current || !worktree.is_empty(),
            reference: OsStr::from_bytes(reference).to_owned(),
            upstream,
        });
    }
    Ok(output)
}

pub(crate) fn tags(root: &Path) -> io::Result<Vec<Tag>> {
    let bytes = checked(local_git(root).args([
        "for-each-ref",
        "--sort=refname",
        "--no-color",
        "--format=%(refname)%00%(objectname)%00%(symref)%00",
        "refs/tags/",
    ]))?;
    let mut output = Vec::new();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let [reference, id, symbolic] = fields(&mut rest)?;
        rest = rest.strip_prefix(b"\n").ok_or_else(invalid)?;
        if !symbolic.is_empty() {
            continue;
        }
        let name = reference.strip_prefix(b"refs/tags/").ok_or_else(invalid)?;
        if name.is_empty() {
            return Err(invalid());
        }
        output.push(Tag {
            name: OsStr::from_bytes(name).to_owned(),
            oid: oid(id)?.into(),
            reference: OsStr::from_bytes(reference).to_owned(),
        });
    }
    Ok(output)
}

/// Each row connects its commit lane to the lanes of its parents in `after`.
/// Other lanes continue by matching the same object ID before and after the row.
pub(crate) fn graph(commits: &[Commit]) -> Vec<GraphRow> {
    let mut lanes: Vec<&str> = Vec::new();
    commits
        .iter()
        .map(|commit| {
            let lane = lanes
                .iter()
                .position(|&pending| pending == commit.oid)
                .unwrap_or_else(|| {
                    lanes.push(&commit.oid);
                    lanes.len() - 1
                });
            let before = lanes.iter().map(|&id| id.to_owned()).collect();
            lanes.remove(lane);
            let mut next = lane;
            for parent in &commit.parents {
                if !lanes.contains(&parent.as_str()) {
                    lanes.insert(next, parent);
                    next += 1;
                }
            }
            let after = lanes.iter().map(|&id| id.to_owned()).collect();
            GraphRow {
                lane,
                before,
                after,
            }
        })
        .collect()
}

pub(crate) fn stashes(root: &Path) -> io::Result<Vec<Stash>> {
    let bytes = checked(local_git(root).args([
        "stash",
        "list",
        "--no-show-signature",
        "--no-color",
        "--no-notes",
        "--no-decorate",
        "-z",
        "--pretty=tformat:%H%x00%gd%x00%cI%x00%gs",
    ]))?;
    parse_records(&bytes, |[id, selector, date, subject]| {
        Ok(Stash {
            oid: oid(id)?.into(),
            selector: display(selector),
            subject: display(subject),
            date: display(date),
        })
    })
}

pub(crate) fn commit_files(
    root: &Path,
    id: &str,
    parent: Option<usize>,
) -> io::Result<Vec<ChangedFile>> {
    let parents = commit_parents(root, id)?;
    let base = if parents.is_empty() && parent.is_none() {
        None
    } else {
        let number = parent.unwrap_or(1);
        Some(
            number
                .checked_sub(1)
                .and_then(|i| parents.into_iter().nth(i))
                .ok_or_else(|| rejected("No such comparison parent"))?,
        )
    };
    changed_files(
        root,
        Comparison {
            source: id.into(),
            base,
            tip: None,
            side: DiffSide::Commit(parent),
        },
    )
}

pub(crate) fn commit_diff(
    root: &Path,
    id: &str,
    parent: Option<usize>,
    file: &ChangedFile,
) -> io::Result<Vec<u8>> {
    if file.comparison.source != id || file.comparison.side != DiffSide::Commit(parent) {
        return Err(rejected(
            "Selected file belongs to a different commit or comparison parent",
        ));
    }
    file_diff(root, file)
}

pub(crate) fn stash_files(root: &Path, stash: &Stash) -> io::Result<Vec<ChangedFile>> {
    let mut parents = commit_parents(root, &stash.oid)?;
    if !(2..=3).contains(&parents.len()) {
        return Err(rejected("Selected object is not a stash commit"));
    }
    let untracked = (parents.len() == 3).then(|| parents.pop().expect("third stash parent"));
    let base = parents.remove(0);
    // A stash records HEAD as parent 1 and, when requested, untracked files as parent 3.
    // https://git-scm.com/docs/git-stash#_discussion
    let mut files = changed_files(
        root,
        Comparison {
            source: stash.oid.clone(),
            base: Some(base),
            tip: None,
            side: DiffSide::StashTracked,
        },
    )?;
    if let Some(tip) = untracked {
        if !commit_parents(root, &tip)?.is_empty() {
            return Err(invalid());
        }
        files.extend(changed_files(
            root,
            Comparison {
                source: stash.oid.clone(),
                base: None,
                tip: Some(tip),
                side: DiffSide::StashUntracked,
            },
        )?);
    }
    Ok(files)
}

pub(crate) fn stash_diff(root: &Path, stash: &Stash, file: &ChangedFile) -> io::Result<Vec<u8>> {
    if file.comparison.source != stash.oid
        || !matches!(
            file.comparison.side,
            DiffSide::StashTracked | DiffSide::StashUntracked
        )
    {
        return Err(rejected("Selected file belongs to a different stash"));
    }
    file_diff(root, file)
}

pub(crate) fn checkout_commit(root: &Path, id: &str) -> io::Result<()> {
    let id = exact_commit(root, id)?;
    checked(checkout(root).args(["--detach", id, "--"]))?;
    Ok(())
}

pub(crate) fn checkout_branch(root: &Path, branch: &Branch) -> io::Result<()> {
    let fresh = current_branch_record(root, branch)?;
    if fresh.remote {
        return Err(rejected(
            "Create a local tracking branch to check out this ref",
        ));
    }
    if fresh.checked_out && !fresh.current {
        return Err(rejected("Branch is in use by another worktree"));
    }
    check_branch_name(root, &fresh.name)?;
    checked(checkout(root).arg(&fresh.name).arg("--"))?;
    Ok(())
}

pub(crate) fn create_branch(root: &Path, name: &str, id: &str) -> io::Result<()> {
    check_branch_name(root, OsStr::new(name))?;
    let id = exact_commit(root, id)?;
    checked(local_git(root).args(["branch", "--no-track", "--", name, id]))?;
    Ok(())
}

pub(crate) fn create_tracking_branch(root: &Path, name: &str, branch: &Branch) -> io::Result<()> {
    let fresh = current_branch_record(root, branch)?;
    if !fresh.remote {
        return Err(rejected("Select a remote-tracking ref"));
    }
    check_branch_name(root, OsStr::new(name))?;
    checked(
        local_git(root)
            .args(["branch", "--track", "--", name])
            .arg(&fresh.reference),
    )?;
    Ok(())
}

pub(crate) fn create_tag(root: &Path, name: &str, id: &str) -> io::Result<()> {
    let id = exact_commit(root, id)?;
    checked(local_git(root).args(["-c", "tag.gpgSign=false", "tag", "--", name, id]))?;
    Ok(())
}

pub(crate) fn delete_branch(root: &Path, branch: &Branch) -> io::Result<()> {
    let fresh = current_branch_record(root, branch)?;
    if fresh.remote {
        return Err(rejected("Remote-tracking refs cannot be deleted here"));
    }
    if fresh.checked_out {
        return Err(rejected("Branch is in use by a worktree"));
    }
    let witness = fresh.upstream.as_deref().unwrap_or(OsStr::new("HEAD"));
    if witness == fresh.reference.as_os_str() {
        return Err(rejected("Branch is configured as its own upstream"));
    }
    let base = output_oid(&checked(
        local_git(root)
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(witness),
    )?)?
    .to_owned();
    let mut ancestor = local_git(root);
    ancestor.args(["merge-base", "--is-ancestor", &fresh.oid, &base]);
    let outcome = ancestor.output()?;
    match outcome.status.code() {
        Some(0) => {}
        Some(1) => {
            return Err(rejected(
                "Branch is not fully merged into its upstream (or HEAD without an upstream)",
            ));
        }
        _ => return Err(git_failure(&outcome.stderr)),
    }
    guard_worktree_use(root, &fresh.reference)?;
    // Like branch -d, check merge and worktree state. Unlike branch -d, also
    // require that the exact confirmed target and the merge witness still match
    // when Git holds the ref locks. Do not dereference the branch being deleted.
    // https://git-scm.com/docs/git-update-ref#_description
    let mut input = Vec::new();
    input.extend_from_slice(b"verify ");
    input.extend_from_slice(witness.as_bytes());
    input.extend_from_slice(format!(" {base}\noption no-deref\ndelete ").as_bytes());
    input.extend_from_slice(fresh.reference.as_bytes());
    input.extend_from_slice(format!(" {}\n", fresh.oid).as_bytes());
    command_input(local_git(root).args(["update-ref", "--stdin"]), &input)?;
    Ok(())
}

fn guard_worktree_use(root: &Path, reference: &OsStr) -> io::Result<()> {
    // Porcelain paths are NUL terminated, so paths with line breaks are safe.
    // https://git-scm.com/docs/git-worktree#_list_output_format
    let bytes = checked(local_git(root).args(["worktree", "list", "--porcelain", "-z"]))?;
    let mut worktree = None;
    let mut bare = false;
    for field in bytes.split(|&b| b == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            worktree = Some(Path::new(OsStr::from_bytes(path)));
        } else if field == b"bare" {
            bare = true;
        } else if field.strip_prefix(b"branch ") == Some(reference.as_bytes()) {
            return Err(rejected("Branch is in use by a worktree"));
        } else if field.is_empty()
            && let Some(worktree) = worktree.take()
        {
            if !bare {
                // A rebase or bisect can hold a branch while HEAD is detached.
                // Conservatively don't delete anything until those operations finish.
                let dir = checked(local_git(worktree).args(["rev-parse", "--absolute-git-dir"]))?;
                let dir = Path::new(OsStr::from_bytes(
                    dir.strip_suffix(b"\n").ok_or_else(invalid)?,
                ));
                for state in ["rebase-merge", "rebase-apply", "BISECT_START"] {
                    match fs::symlink_metadata(dir.join(state)) {
                        Ok(_) => {
                            return Err(rejected("A worktree has a rebase or bisect in progress"));
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            bare = false;
        }
    }
    Ok(())
}

pub(crate) fn cherry_pick(root: &Path, ids: &[&str], mainline: Option<usize>) -> io::Result<()> {
    if ids.is_empty() || mainline.is_some() && ids.len() != 1 {
        return Err(rejected(
            "Mainline selection is supported for one merge commit at a time",
        ));
    }
    checked(local_git(root).args(["symbolic-ref", "--quiet", "HEAD"]))
        .map_err(|_| rejected("Check out a local branch before cherry-picking"))?;
    let mut seen = HashSet::with_capacity(ids.len());
    for &id in ids {
        if !seen.insert(id) {
            return Err(rejected("A commit was selected more than once"));
        }
        let parents = commit_parents(root, id)?;
        match (parents.len(), mainline) {
            (0..=1, None) => {}
            (2.., Some(n)) if n > 0 && n <= parents.len() => {}
            (2.., None) => return Err(rejected("Select a mainline parent for the merge commit")),
            _ => {
                return Err(rejected(
                    "No such mainline parent for the selected merge commit",
                ));
            }
        }
    }
    let mut command = local_git(root);
    // Git's cherry-pick sequencer walks the explicit IDs in input order.
    command.args(["-c", "rerere.enabled=false", "cherry-pick", "--no-edit"]);
    if let Some(n) = mainline {
        command.arg("--mainline").arg(n.to_string());
    }
    checked(command.args(ids).arg("--"))?;
    Ok(())
}

pub(crate) fn revert(
    root: &Path,
    branch: &str,
    head: &str,
    id: &str,
    mainline: Option<(usize, &str)>,
) -> io::Result<()> {
    let parents = commit_parents(root, id)?;
    match (parents.len(), mainline) {
        (0..=1, None) => {}
        (2.., Some((number, parent)))
            if number > 0 && parents.get(number - 1).is_some_and(|id| id == parent) => {}
        (2.., None) => return Err(rejected("Select a mainline parent for the merge commit")),
        _ => {
            return Err(rejected(
                "Selected mainline parent has changed; refresh and reselect it",
            ));
        }
    }
    if crate::operation::Operation::read(root)?.is_some() {
        return Err(rejected(
            "Finish or abort the active operation before reverting",
        ));
    }
    let reference = checked(local_git(root).args(["symbolic-ref", "--quiet", "HEAD"]))
        .map_err(|_| rejected("Check out a local branch before reverting"))?;
    if reference.strip_suffix(b"\n") != Some(format!("refs/heads/{branch}").as_bytes())
        || head_oid(root)?.as_deref() != Some(head)
    {
        return Err(rejected(
            "Checked-out branch or its tip changed; refresh before reverting",
        ));
    }
    let mut command = local_git(root);
    command.args(["-c", "rerere.enabled=false", "revert", "--no-edit"]);
    if let Some((number, _)) = mainline {
        command.arg("--mainline").arg(number.to_string());
    }
    checked(command.args([id, "--"]))?;
    Ok(())
}

pub(crate) fn apply_commit_file(
    root: &Path,
    id: &str,
    parent: Option<usize>,
    file: &ChangedFile,
    shown: &[u8],
    hunk: Option<usize>,
) -> io::Result<()> {
    if matches!(file.old_mode, Mode::Other) || matches!(file.new_mode, Mode::Other) {
        return Err(rejected(
            "Partial application does not support symlinks or submodules",
        ));
    }
    let fresh = commit_diff(root, id, parent, file)?;
    if fresh.is_empty() || fresh != shown {
        return Err(rejected(
            "Commit patch changed; refresh and reselect it before applying",
        ));
    }
    let selected;
    let patch = if let Some(hunk) = hunk {
        if file.status != 'M' || file.old_mode != file.new_mode {
            return Err(rejected(
                "Select a text hunk in a modified regular file with unchanged mode",
            ));
        }
        selected = single_hunk(&fresh, hunk)?;
        selected.as_slice()
    } else {
        if fresh
            .split(|&b| b == b'\n')
            .any(|line| line.starts_with(b"Binary files ") || line == b"GIT binary patch")
        {
            return Err(rejected("Binary patches cannot be applied partially"));
        }
        &fresh
    };
    // No --index, --3way, --reject or --unsafe-paths: this is worktree-only.
    // Git rejects the entire patch when its hunks do not apply.
    // https://git-scm.com/docs/git-apply#Documentation/git-apply.txt---reject
    command_input(
        local_git(root).args([
            "-c",
            "apply.ignoreWhitespace=no",
            "apply",
            "--whitespace=nowarn",
            "-",
        ]),
        patch,
    )?;
    Ok(())
}

pub(crate) fn create_stash(root: &Path, message: &str) -> io::Result<()> {
    let mut command = local_git(root);
    command.args(["stash", "push", "--include-untracked"]);
    if !message.is_empty() {
        command.args(["--message", message]);
    }
    let output = checked(command.arg("--"))?;
    if output.starts_with(b"No local changes to save") {
        return Err(rejected("No local changes to stash"));
    }
    Ok(())
}

/// Restores the immutable stash object without removing any reflog entry.
/// Git pop/drop accept a positional selector, not a compare-and-delete operation.
/// https://git-scm.com/docs/git-stash#_commands
pub(crate) fn apply_stash(root: &Path, stash: &Stash) -> io::Result<()> {
    let id = exact_commit(root, &stash.oid)?;
    checked(
        local_git(root)
            .args(["stash", "apply", "--index", "--"])
            .arg(format!("{id}^{{commit}}")),
    )?;
    Ok(())
}

fn local_git(root: &Path) -> Command {
    let mut command = git(root);
    command
        .arg("--no-replace-objects")
        .env("GIT_NO_LAZY_FETCH", "1");
    command
}

fn checkout(root: &Path) -> Command {
    let mut command = local_git(root);
    command.args([
        "checkout",
        "--no-guess",
        "--no-overwrite-ignore",
        "--no-recurse-submodules",
    ]);
    command
}

fn current_branch_record(root: &Path, branch: &Branch) -> io::Result<Branch> {
    branches(root)?
        .into_iter()
        .find(|fresh| fresh.reference == branch.reference && fresh.oid == branch.oid)
        .ok_or_else(|| rejected("Branch changed; refresh and reselect it"))
}

fn check_branch_name(root: &Path, name: &OsStr) -> io::Result<()> {
    if name.as_bytes().starts_with(b"-") || name.as_bytes().windows(2).any(|pair| pair == b"@{") {
        return Err(rejected("Enter a literal branch name"));
    }
    checked(
        local_git(root)
            .args(["check-ref-format", "--branch"])
            .arg(name),
    )?;
    Ok(())
}

pub(crate) fn head_oid(root: &Path) -> io::Result<Option<String>> {
    let output = local_git(root)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "HEAD",
        ])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(Some(output_oid(&output.stdout)?.into())),
        Some(1) if output.stderr.is_empty() => {
            // Missing HEAD is normal only when it still names an unborn branch.
            checked(local_git(root).args(["symbolic-ref", "--quiet", "HEAD"]))?;
            Ok(None)
        }
        _ => Err(git_failure(&output.stderr)),
    }
}

fn exact_commit<'a>(root: &Path, id: &'a str) -> io::Result<&'a str> {
    oid(id.as_bytes())?;
    let output = checked(
        local_git(root)
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(format!("{id}^{{commit}}")),
    )?;
    if output_oid(&output)? != id {
        return Err(rejected("Selected ID does not identify a commit object"));
    }
    Ok(id)
}

fn commit_parents(root: &Path, id: &str) -> io::Result<Vec<String>> {
    let id = exact_commit(root, id)?;
    // Read the real parent headers instead of walking history: shallow boundaries
    // and ancestry simplification must not turn a missing parent into an empty tree.
    let bytes = checked(local_git(root).args(["cat-file", "commit", id]))?;
    bytes
        .split(|&b| b == b'\n')
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix(b"parent "))
        .map(|value| oid(value).map(str::to_owned))
        .collect()
}

fn changed_files(root: &Path, comparison: Comparison) -> io::Result<Vec<ChangedFile>> {
    let bytes = checked(&mut tree_diff(root, &comparison, None))?;
    let comparison = Arc::new(comparison);
    let mut rest = bytes.as_slice();
    let mut output = Vec::new();
    while !rest.is_empty() {
        let raw = file_record(&mut rest)?;
        output.push(ChangedFile {
            path: raw.path.to_owned(),
            original: raw.original.map(Path::to_owned),
            status: raw.status,
            old_mode: raw.old_mode,
            new_mode: raw.new_mode,
            comparison: Arc::clone(&comparison),
        });
    }
    Ok(output)
}

fn tree_diff(root: &Path, comparison: &Comparison, file: Option<&ChangedFile>) -> Command {
    let mut command = local_git(root);
    command.args([
        "--literal-pathspecs",
        "-c",
        "diff.mnemonicPrefix=false",
        "diff-tree",
        "--raw",
        "-z",
        "-r",
        "--no-commit-id",
        "--no-abbrev",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-relative",
        "--submodule=short",
        "--ignore-submodules=none",
        "--find-renames=50%",
        "-l1000",
    ]);
    if file.is_some() {
        command.args([
            "--patch",
            "--full-index",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--diff-algorithm=myers",
            "--no-indent-heuristic",
            "--unified=3",
            "--inter-hunk-context=0",
            "--output-indicator-old=-",
            "--output-indicator-new=+",
            "--output-indicator-context= ",
        ]);
    }
    if let Some(base) = &comparison.base {
        command.arg(base);
    } else {
        command.arg("--root");
    }
    command
        .arg(comparison.tip.as_deref().unwrap_or(&comparison.source))
        .arg("--");
    if let Some(file) = file {
        command.arg(&file.path);
        if let Some(original) = &file.original {
            command.arg(original);
        }
    }
    command
}

fn file_diff(root: &Path, file: &ChangedFile) -> io::Result<Vec<u8>> {
    let mut bytes = bounded_patch(tree_diff(root, &file.comparison, Some(file)))?;
    let mut rest = bytes.as_slice();
    let mut count = 0;
    let mut selected = None;
    while rest.starts_with(b":") {
        let raw = file_record(&mut rest)?;
        // With no external diff driver, type changes emit a deletion and an addition.
        let sections = if raw.status == 'T' { 2 } else { 1 };
        if raw.path == file.path.as_path()
            && raw.original == file.original.as_deref()
            && raw.status == file.status
            && raw.old_mode == file.old_mode
            && raw.new_mode == file.new_mode
        {
            selected = Some(count..count + sections);
        }
        count += sections;
    }
    // A literal pathspec can also match descendants if a file became a directory.
    // Match the exact raw path, then take only its corresponding patch section.
    // Git flushes raw records and patches in the same diff queue order.
    // https://github.com/git/git/blob/v2.49.1/diff.c#L6755-L6816
    let patch = rest.trim_ascii_start();
    let patch = patch
        .strip_prefix(b"\0")
        .unwrap_or(patch)
        .trim_ascii_start();
    let selected =
        selected.ok_or_else(|| rejected("Git could not produce the selected file's patch"))?;
    if !patch.starts_with(b"diff --git ") {
        return Err(invalid());
    }
    let headers = patch
        .split_inclusive(|&b| b == b'\n')
        .scan(0, |offset, line| {
            let from = *offset;
            *offset += line.len();
            Some((from, line))
        })
        .filter_map(|(offset, line)| line.starts_with(b"diff --git ").then_some(offset));
    let mut start = None;
    let mut end = patch.len();
    let mut actual = 0;
    for (index, offset) in headers.enumerate() {
        if index == selected.start {
            start = Some(offset);
        }
        if index == selected.end {
            end = offset;
        }
        actual += 1;
    }
    if count != actual {
        return Err(invalid());
    }
    let start = start.ok_or_else(invalid)?;
    let prefix = bytes.len() - patch.len();
    bytes.copy_within((prefix + start)..(prefix + end), 0);
    bytes.truncate(end - start);
    Ok(bytes)
}

fn bounded_patch(mut command: Command) -> io::Result<Vec<u8>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped Git stdout")
        .take((PATCH_LIMIT + 1) as u64)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > PATCH_LIMIT {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if bytes.len() > PATCH_LIMIT {
        return Err(rejected(
            "Patch truncated: exceeds the 512 KiB preview limit",
        ));
    }
    if !status.success() {
        return Err(rejected(format!("Git patch unavailable ({status})")));
    }
    Ok(bytes)
}

struct FileRecord<'a> {
    path: &'a Path,
    original: Option<&'a Path>,
    status: char,
    old_mode: Mode,
    new_mode: Mode,
}

fn file_record<'a>(rest: &mut &'a [u8]) -> io::Result<FileRecord<'a>> {
    let [metadata, first] = fields(rest)?;
    let mut parts = metadata
        .strip_prefix(b":")
        .ok_or_else(invalid)?
        .split(|&b| b == b' ');
    let old_mode = mode(parts.next().ok_or_else(invalid)?)?;
    let new_mode = mode(parts.next().ok_or_else(invalid)?)?;
    oid(parts.next().ok_or_else(invalid)?)?;
    oid(parts.next().ok_or_else(invalid)?)?;
    let tag = *parts.next().and_then(|p| p.first()).ok_or_else(invalid)?;
    if parts.next().is_some() {
        return Err(invalid());
    }
    let (path, original) = match tag {
        b'R' | b'C' => {
            let [next] = fields(rest)?;
            (path(next)?, Some(path(first)?))
        }
        b'A' | b'D' | b'M' | b'T' => (path(first)?, None),
        _ => return Err(invalid()),
    };
    Ok(FileRecord {
        path,
        original,
        status: char::from(tag),
        old_mode,
        new_mode,
    })
}

fn mode(bytes: &[u8]) -> io::Result<Mode> {
    match bytes {
        b"000000" => Ok(Mode::Absent),
        b"100644" => Ok(Mode::Regular),
        b"100755" => Ok(Mode::Executable),
        b"120000" | b"160000" => Ok(Mode::Other),
        _ => Err(invalid()),
    }
}

fn path(bytes: &[u8]) -> io::Result<&Path> {
    if bytes.is_empty() {
        return Err(invalid());
    }
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

fn single_hunk(patch: &[u8], wanted: usize) -> io::Result<Vec<u8>> {
    let mut offset = 0;
    let mut header_end = None;
    let mut selected = None;
    let mut end = patch.len();
    let mut index = 0;
    for line in patch.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"@@ ") {
            header_end.get_or_insert(offset);
            if index == wanted {
                selected = Some(offset);
            }
            if selected.is_some() && index > wanted {
                end = offset;
                break;
            }
            index += 1;
        }
        offset += line.len();
    }
    let error = || rejected("Selected text hunk is not available");
    let header_end = header_end.ok_or_else(error)?;
    let start = selected.ok_or_else(error)?;
    let mut selected = Vec::with_capacity(header_end + end - start);
    selected.extend_from_slice(&patch[..header_end]);
    selected.extend_from_slice(&patch[start..end]);
    Ok(selected)
}

fn command_input(command: &mut Command, input: &[u8]) -> io::Result<()> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped Git stdin");
    let (result, write) = thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        (
            child.wait_with_output(),
            writer.join().expect("Git stdin writer panicked"),
        )
    });
    let result = result?;
    if !result.status.success() {
        return Err(git_failure(&result.stderr));
    }
    write
}

fn parse_records<'a, const N: usize, T>(
    mut bytes: &'a [u8],
    mut make: impl FnMut([&'a [u8]; N]) -> io::Result<T>,
) -> io::Result<Vec<T>> {
    let mut output = Vec::new();
    while !bytes.is_empty() {
        output.push(make(fields(&mut bytes)?)?);
    }
    Ok(output)
}

fn fields<'a, const N: usize>(rest: &mut &'a [u8]) -> io::Result<[&'a [u8]; N]> {
    let mut output = [&[][..]; N];
    for part in &mut output {
        let bytes = *rest;
        let until = bytes.iter().position(|&b| b == 0).ok_or_else(invalid)?;
        let (field, suffix) = bytes.split_at(until);
        *part = field;
        *rest = &suffix[1..];
    }
    Ok(output)
}

fn oid(bytes: &[u8]) -> io::Result<&str> {
    if !matches!(bytes.len(), 40 | 64)
        || !bytes
            .iter()
            .all(|&b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(rejected("Expected a full Git object ID"));
    }
    str::from_utf8(bytes).map_err(|_| invalid())
}

fn output_oid(bytes: &[u8]) -> io::Result<&str> {
    oid(bytes.strip_suffix(b"\n").ok_or_else(invalid)?)
}

fn git_failure(stderr: &[u8]) -> io::Error {
    if stderr.is_empty() {
        return rejected("Git command failed");
    }
    rejected(display(stderr.strip_suffix(b"\n").unwrap_or(stderr)))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Unexpected Git history output")
}

fn rejected(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo(tempfile::TempDir);

    impl Repo {
        fn new() -> Self {
            let this = Self(tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap());
            this.run(&["init", "-q", "-b", "main"]);
            this.run(&["config", "user.name", "History Test"]);
            this.run(&["config", "user.email", "history@example.invalid"]);
            this.run(&["config", "commit.gpgsign", "false"]);
            this.run(&["config", "core.hooksPath", ".git/no-hooks"]);
            this
        }

        fn root(&self) -> &Path {
            self.0.path()
        }

        fn run(&self, args: &[&str]) -> Vec<u8> {
            checked(git(self.root()).args(args)).unwrap()
        }

        fn write(&self, path: impl AsRef<Path>, text: &str) {
            std::fs::write(self.root().join(path), text).unwrap();
        }

        fn commit(&self, subject: &str) -> String {
            self.run(&["add", "-A"]);
            self.run(&["commit", "-qm", subject]);
            output_oid(&self.run(&["rev-parse", "HEAD"]))
                .unwrap()
                .into()
        }
    }

    #[test]
    fn root_and_file_to_directory_patches_keep_exact_paths() {
        let repo = Repo::new();
        assert!(commits(repo.root(), None, 10).unwrap().is_empty());
        let odd = Path::new(OsStr::from_bytes(b":(glob)[]\t\n\xff"));
        repo.write(odd, "odd path\n");
        repo.write("switch", "original file\n");
        let initial = repo.commit("root");
        let roots = commit_files(repo.root(), &initial, None).unwrap();
        let file = roots.iter().find(|f| f.path == odd).unwrap();
        assert!(
            commit_diff(repo.root(), &initial, None, file)
                .unwrap()
                .ends_with(b"+odd path\n")
        );
        assert!(commit_files(repo.root(), &initial, Some(1)).is_err());

        std::fs::remove_file(repo.root().join("switch")).unwrap();
        std::fs::create_dir(repo.root().join("switch")).unwrap();
        repo.write("switch/child", "nested file\n");
        let tip = repo.commit("file becomes a directory");
        let files = commit_files(repo.root(), &tip, None).unwrap();
        let removed = files
            .iter()
            .find(|f| f.path == Path::new("switch"))
            .unwrap();
        let patch = commit_diff(repo.root(), &tip, None, removed).unwrap();
        assert!(patch.ends_with(b"-original file\n"));
        assert!(
            !patch
                .windows(b"nested file".len())
                .any(|bytes| bytes == b"nested file")
        );
    }

    #[test]
    fn partial_apply_revalidates_hunk_and_leaves_index_unchanged() {
        let repo = Repo::new();
        let mut contents = (1..=24).map(|n| format!("line {n}\n")).collect::<String>();
        repo.write("file", &contents);
        let base = repo.commit("base");
        contents = contents
            .replace("line 1\n", "first changed\n")
            .replace("line 24\n", "last changed\n");
        repo.write("file", &contents);
        let tip = repo.commit("two hunks");
        checkout_commit(repo.root(), &base).unwrap();
        let files = commit_files(repo.root(), &tip, None).unwrap();
        let shown = commit_diff(repo.root(), &tip, None, &files[0]).unwrap();
        assert!(apply_commit_file(repo.root(), &tip, None, &files[0], b"stale", Some(1)).is_err());
        apply_commit_file(repo.root(), &tip, None, &files[0], &shown, Some(1)).unwrap();
        assert!(repo.run(&["diff", "--cached"]).is_empty());
        let file = std::fs::read_to_string(repo.root().join("file")).unwrap();
        assert!(file.starts_with("line 1\n"));
        assert!(file.ends_with("last changed\n"));
    }

    #[test]
    fn stash_preview_and_apply_use_oid_after_a_new_entry_moves_the_slot() {
        let repo = Repo::new();
        repo.write("tracked", "base\n");
        repo.commit("base");
        repo.write("first", "untracked from first\n");
        create_stash(repo.root(), "first").unwrap();
        let first = stashes(repo.root()).unwrap().remove(0);
        repo.write("second", "untracked from second\n");
        create_stash(repo.root(), "second").unwrap();
        let entries = stashes(repo.root()).unwrap();
        assert_ne!(entries[0].oid, first.oid);
        assert_eq!(entries[1].oid, first.oid);
        let files = stash_files(repo.root(), &first).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, Path::new("first"));
        assert!(
            stash_diff(repo.root(), &first, &files[0])
                .unwrap()
                .ends_with(b"+untracked from first\n")
        );
        apply_stash(repo.root(), &first).unwrap();
        assert!(repo.root().join("first").is_file());
        assert!(!repo.root().join("second").exists());
        assert_eq!(stashes(repo.root()).unwrap(), entries);
    }

    #[test]
    fn deletion_refuses_moved_and_unmerged_branches() {
        let repo = Repo::new();
        repo.write("base", "base\n");
        let base = repo.commit("base");
        create_branch(repo.root(), "feature", &base).unwrap();
        let selected = branches(repo.root())
            .unwrap()
            .into_iter()
            .find(|b| b.name == "feature")
            .unwrap();
        checkout_branch(repo.root(), &selected).unwrap();
        assert!(delete_branch(repo.root(), &selected).is_err());
        repo.write("other", "unmerged\n");
        repo.commit("unmerged");
        repo.run(&["switch", "main"]);
        assert!(delete_branch(repo.root(), &selected).is_err());
        let fresh = branches(repo.root())
            .unwrap()
            .into_iter()
            .find(|b| b.name == "feature")
            .unwrap();
        assert!(delete_branch(repo.root(), &fresh).is_err());
        repo.run(&["branch", "-f", "feature", &base]);
        delete_branch(repo.root(), &selected).unwrap();
        assert!(
            branches(repo.root())
                .unwrap()
                .iter()
                .all(|b| b.name != "feature")
        );
    }

    #[test]
    fn cherry_pick_replays_selected_ids_in_input_order() {
        let repo = Repo::new();
        repo.write("file", "initial\n");
        let base = repo.commit("base");
        create_branch(repo.root(), "destination", &base).unwrap();
        repo.write("file", "first\n");
        let first = repo.commit("first pick");
        repo.write("file", "second\n");
        let second = repo.commit("second pick");
        repo.run(&["switch", "destination"]);
        cherry_pick(repo.root(), &[&first, &second], None).unwrap();
        let log = commits(repo.root(), None, 2).unwrap();
        assert_eq!(
            log.iter()
                .map(|row| row.subject.as_str())
                .collect::<Vec<_>>(),
            ["second pick", "first pick"]
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join("file")).unwrap(),
            "second\n"
        );
    }

    #[test]
    fn merge_preview_and_cherry_pick_honor_the_selected_parent() {
        let repo = Repo::new();
        repo.write("base", "initial\n");
        let base = repo.commit("base");
        create_branch(repo.root(), "side", &base).unwrap();
        repo.write("left", "from main\n");
        let left = repo.commit("main change");
        repo.run(&["switch", "side"]);
        repo.write("right", "from side\n");
        let right = repo.commit("side change");
        repo.run(&["switch", "main"]);
        repo.run(&["merge", "--no-ff", "-m", "merge", "side"]);
        let log = commits(repo.root(), None, 1).unwrap();
        let merge = &log[0];
        assert_eq!(merge.parents, [left, right]);
        let first = commit_files(repo.root(), &merge.oid, None).unwrap();
        let second = commit_files(repo.root(), &merge.oid, Some(2)).unwrap();
        assert_eq!(first[0].path, Path::new("right"));
        assert_eq!(second[0].path, Path::new("left"));
        assert!(commit_diff(repo.root(), &merge.oid, None, &second[0]).is_err());
        repo.run(&["switch", "side"]);
        assert!(cherry_pick(repo.root(), &[merge.oid.as_str()], None).is_err());
        cherry_pick(repo.root(), &[merge.oid.as_str()], Some(2)).unwrap();
        assert!(repo.root().join("left").is_file());
    }

    #[test]
    fn graph_retains_both_merge_edges_until_they_rejoin() {
        fn entry(id: &str, parents: &[&str]) -> Commit {
            Commit {
                oid: id.into(),
                parents: parents.iter().map(|&id| id.into()).collect(),
                author: String::new(),
                date: String::new(),
                subject: String::new(),
            }
        }
        let commits = [
            entry("merge", &["left", "right"]),
            entry("right", &["root"]),
            entry("left", &["root"]),
            entry("root", &[]),
        ];
        let rows = graph(&commits);
        assert_eq!(rows[0].after, ["left", "right"]);
        assert_eq!(rows[1].lane, 1);
        assert_eq!(rows[2].after, ["root"]);
        assert!(rows[3].after.is_empty());
    }
}
