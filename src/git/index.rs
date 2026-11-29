use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    process::Command,
};

use crate::{
    diff::{self, Layer, Target},
    status,
};

pub(crate) fn file(
    root: &Path,
    path: &Path,
    original: Option<&Path>,
    stage: bool,
) -> io::Result<()> {
    let mut command = status::git(root);
    command.arg("--literal-pathspecs");
    if stage {
        command.args(["add", "-A", "--"]);
    } else {
        command.args(["reset", "-q", "--"]);
    }
    command.arg(path);
    if let Some(original) = original {
        command.arg(original);
    }
    checked(&mut command)?;
    Ok(())
}

pub(crate) fn files(root: &Path, paths: &[PathBuf], stage: bool) -> io::Result<()> {
    if paths.is_empty() {
        return Err(io::Error::other("No paths selected"));
    }
    let (index, lock_file, lock) = lock_index(root)?;
    let index_dir = index
        .parent()
        .ok_or_else(|| io::Error::other("Index has no parent"))?;
    let temporary = tempfile::tempdir_in(index_dir)?;
    let private = temporary.path().join("index");
    match fs::metadata(&index) {
        Ok(metadata) => {
            lock_file.set_permissions(metadata.permissions())?;
            fs::copy(&index, &private)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let fresh = status::read(root)?.ok_or_else(|| io::Error::other("Not a Git worktree"))?;
    if fresh.root != root {
        return Err(io::Error::other("Worktree changed; refresh Status"));
    }
    let selected: BTreeSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let covered = |path: &Path| path.ancestors().any(|part| selected.contains(part));
    for entry in &fresh.entries {
        if entry.conflicted()
            && (covered(&entry.path) || entry.original.as_deref().is_some_and(covered))
        {
            return Err(io::Error::other(
                "Resolve conflicted files individually with s",
            ));
        }
        if covered(&entry.path) && !selected.contains(entry.path.as_path()) {
            return Err(io::Error::other(
                "A selected path now covers an unselected file; refresh Status",
            ));
        }
    }
    let entries = || {
        checked(
            status::git(root)
                .env("GIT_INDEX_FILE", &private)
                .args(["ls-files", "-v", "--stage", "-z"]),
        )
    };
    let before = entries()?;
    let mut input = tempfile::tempfile_in(temporary.path())?;
    for path in paths {
        input.write_all(path.as_os_str().as_bytes())?;
        input.write_all(b"\0")?;
    }
    input.rewind()?;
    let mut command = status::git(root);
    command.env("GIT_INDEX_FILE", &private).args([
        "-c",
        "core.splitIndex=false",
        "--literal-pathspecs",
    ]);
    if stage {
        command.args(["add", "-A"]);
    } else {
        // A pathspec reset uses the empty tree when HEAD is unborn and never moves HEAD.
        command.args(["reset", "-q"]);
    }
    checked(
        command
            .args(["--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(std::process::Stdio::from(input)),
    )?;
    let after = entries()?;
    if !outside_entries(&before, &selected).eq(outside_entries(&after, &selected)) {
        return Err(io::Error::other(
            "The selection would change other index entries; refresh and select all affected paths",
        ));
    }
    publish_index(&index, &private, lock_file, lock)
}

fn outside_entries<'a>(
    records: &'a [u8],
    selected: &'a BTreeSet<&Path>,
) -> impl Iterator<Item = &'a [u8]> {
    records.split(|&byte| byte == 0).filter(move |record| {
        record
            .splitn(2, |&byte| byte == b'\t')
            .nth(1)
            .is_some_and(|path| !selected.contains(Path::new(OsStr::from_bytes(path))))
    })
}

pub(crate) fn hunk(target: &Target, shown: &[u8], selected: usize) -> io::Result<()> {
    if target.original.is_some() || target.untracked {
        return Err(io::Error::other(
            "Select a text hunk in a tracked file without a rename",
        ));
    }
    let reverse = target.layer == Layer::Staged;
    let (index, lock_file, lock) = lock_index(&target.root)?;
    lock_file.set_permissions(fs::metadata(&index)?.permissions())?;
    let fresh = diff::read(target)?;
    if fresh.raw != shown {
        return Err(io::Error::other(
            "Diff changed; refreshed without updating the index",
        ));
    }
    let (selected, body_start) = single_hunk(shown, selected)?;
    let temporary = tempfile::tempdir_in(
        index
            .parent()
            .ok_or_else(|| io::Error::other("Index has no parent"))?,
    )?;
    let private = temporary.path().join("index");
    let patch = temporary.path().join("patch");
    fs::copy(&index, &private)?;
    fs::write(&patch, &selected)?;
    let mut source = OsString::from(":");
    source.push(&target.path);
    let read_blob = || {
        checked(
            status::git(&target.root)
                .env("GIT_INDEX_FILE", &private)
                .args(["cat-file", "blob"])
                .arg(&source),
        )
    };
    let expected = apply_at_original_position(&read_blob()?, &selected[body_start..], reverse)?;
    let mut apply = status::git(&target.root);
    apply.env("GIT_INDEX_FILE", &private).args([
        "-c",
        "core.splitIndex=false",
        "-c",
        "apply.ignoreWhitespace=no",
        "apply",
        "--cached",
        "--whitespace=nowarn",
    ]);
    if reverse {
        apply.arg("--reverse");
    }
    checked(apply.arg("--").arg(patch))?;
    if read_blob()? != expected {
        return Err(io::Error::other(
            "Git did not apply this hunk at its original position",
        ));
    }
    publish_index(&index, &private, lock_file, lock)
}

fn publish_index(
    index: &Path,
    private: &Path,
    mut lock_file: File,
    mut lock: IndexLock,
) -> io::Result<()> {
    io::copy(&mut File::open(private)?, &mut lock_file)?;
    lock_file.sync_all()?;
    drop(lock_file);
    fs::rename(lock.0.as_ref().unwrap(), index)?;
    lock.0 = None;
    Ok(())
}

pub(crate) fn discard_hunk(target: &Target, shown: &[u8], selected: usize) -> io::Result<()> {
    if target.layer != Layer::Unstaged
        || target.untracked
        || target.original.is_some()
        || !target
            .path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other(
            "Select an unstaged text hunk in a tracked file without a rename",
        ));
    }
    let (patch, body_start) = single_hunk(shown, selected)?;
    if !patch[..body_start]
        .split(|&byte| byte == b'\n')
        .any(|line| {
            line.starts_with(b"index ")
                && (line.ends_with(b" 100644") || line.ends_with(b" 100755"))
        })
    {
        return Err(io::Error::other(
            "Hunk discard requires a modified regular file",
        ));
    }
    let stale = || io::Error::other("Worktree or diff changed; refresh and confirm again");
    let path = target.root.join(&target.path);
    let parent = path.parent().ok_or_else(stale)?;
    if parent.canonicalize()? != parent {
        return Err(stale());
    }
    let (_index, _, _lock) = lock_index(&target.root)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let before = file.metadata()?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(io::Error::other(
            "Hunk discard requires a regular file without hard links",
        ));
    }
    let mut original = Vec::new();
    io::Read::read_to_end(&mut file, &mut original)?;
    if diff::read(target)?.raw != shown {
        return Err(stale());
    }
    let replacement = apply_at_original_position(&original, &patch[body_start..], true)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&replacement)?;
    temporary.as_file().set_permissions(before.permissions())?;
    temporary.as_file().sync_all()?;
    let after = fs::symlink_metadata(&path)?;
    if parent.canonicalize()? != parent
        || (
            before.dev(),
            before.ino(),
            before.len(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (
            after.dev(),
            after.ino(),
            after.len(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec(),
        )
    {
        return Err(stale());
    }
    let (file, backup) = temporary.keep().map_err(|error| error.error)?;
    drop(file);
    if let Err(error) = exchange(&path, &backup) {
        let _ = fs::remove_file(&backup);
        return Err(error);
    }
    if !matches!(unchanged_backup(&backup, &before, &original), Ok(true)) {
        let restored = exchange(&path, &backup).is_ok();
        return Err(io::Error::other(format!(
            "File changed during discard. {} Recovery copy retained at {}",
            if restored {
                "The displaced file was restored."
            } else {
                "Check both copies before editing."
            },
            status::display(backup.as_os_str().as_bytes()),
        )));
    }
    if fs::remove_file(&backup).is_err() {
        return Err(io::Error::other(format!(
            "Hunk discarded. Could not remove recovery copy at {}",
            status::display(backup.as_os_str().as_bytes()),
        )));
    }
    Ok(())
}

fn unchanged_backup(path: &Path, original: &fs::Metadata, bytes: &[u8]) -> io::Result<bool> {
    use io::Read;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let actual = file.metadata()?;
    if (actual.dev(), actual.ino(), actual.len(), actual.mode())
        != (
            original.dev(),
            original.ino(),
            original.len(),
            original.mode(),
        )
    {
        return Ok(false);
    }
    let mut buffer = [0; 8192];
    for chunk in bytes.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..chunk.len()])?;
        if buffer[..chunk.len()] != *chunk {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn exchange(path: &Path, backup: &Path) -> io::Result<()> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let backup = std::ffi::CString::new(backup.as_os_str().as_bytes())?;
    // Keep the displaced file until its contents have been checked.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_FDCWD,
            backup.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn exchange(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Safe hunk discard requires atomic file exchange",
    ))
}

fn single_hunk(patch: &[u8], selected: usize) -> io::Result<(Vec<u8>, usize)> {
    let error = || io::Error::other("Select a text hunk in a modified file with unchanged mode");
    let mut offset = 0;
    let mut hunks = Vec::new();
    let mut files = 0;
    for line in patch.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b"diff --git ") {
            files += 1;
        }
        if line.starts_with(b"@@ ") {
            hunks.push(offset);
        }
        if [
            b"old mode ".as_slice(),
            b"new mode ",
            b"deleted file mode ",
            b"new file mode ",
            b"rename from ",
            b"copy from ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        {
            return Err(error());
        }
        offset += line.len();
    }
    if files != 1 {
        return Err(error());
    }
    let end_header = *hunks.first().ok_or_else(error)?;
    let start = *hunks.get(selected).ok_or_else(error)?;
    let end = hunks.get(selected + 1).copied().unwrap_or(patch.len());
    let mut output = Vec::with_capacity(end_header + end - start);
    output.extend_from_slice(&patch[..end_header]);
    output.extend_from_slice(&patch[start..end]);
    Ok((output, end_header))
}

fn apply_at_original_position(original: &[u8], hunk: &[u8], reverse: bool) -> io::Result<Vec<u8>> {
    let invalid =
        || io::Error::other("Hunk does not exactly match the source at the displayed position");
    let mut lines = hunk.split_inclusive(|&byte| byte == b'\n').peekable();
    let header = lines
        .next()
        .and_then(|line| line.strip_prefix(b"@@ -"))
        .ok_or_else(invalid)?;
    let mut ranges = header.split(|&byte| byte == b' ');
    let old = ranges.next().ok_or_else(invalid)?;
    let range = if reverse {
        ranges
            .next()
            .and_then(|range| range.strip_prefix(b"+"))
            .ok_or_else(invalid)?
    } else {
        old
    };
    let mut fields = range.split(|&byte| byte == b',');
    let number = |bytes: &[u8]| std::str::from_utf8(bytes).ok()?.parse::<usize>().ok();
    let start = fields.next().and_then(number).ok_or_else(invalid)?;
    let count = fields
        .next()
        .map(number)
        .unwrap_or(Some(1))
        .ok_or_else(invalid)?;
    let mut source = original.split_inclusive(|&byte| byte == b'\n');
    let skip = if count == 0 {
        start
    } else {
        start.checked_sub(1).ok_or_else(invalid)?
    };
    let mut output = Vec::with_capacity(original.len());
    for _ in 0..skip {
        output.extend_from_slice(source.next().ok_or_else(invalid)?);
    }
    let mut consumed = 0;
    while let Some(line) = lines.next() {
        let (&marker, mut text) = line.split_first().ok_or_else(invalid)?;
        if lines
            .peek()
            .is_some_and(|line| *line == b"\\ No newline at end of file\n")
        {
            lines.next();
            text = text.strip_suffix(b"\n").ok_or_else(invalid)?;
        }
        let marker = match (marker, reverse) {
            (b'+', true) => b'-',
            (b'-', true) => b'+',
            _ => marker,
        };
        match marker {
            b'-' | b' ' => {
                if source.next() != Some(text) {
                    return Err(invalid());
                }
                consumed += 1;
                if marker == b' ' {
                    output.extend_from_slice(text);
                }
            }
            b'+' => output.extend_from_slice(text),
            _ => return Err(invalid()),
        }
    }
    if count != consumed {
        return Err(invalid());
    }
    for line in source {
        output.extend_from_slice(line);
    }
    Ok(output)
}

pub(crate) fn guard_index(root: &Path) -> io::Result<IndexLock> {
    let (_, _, guard) = lock_index(root)?;
    Ok(guard)
}

pub(crate) struct IndexLock(Option<PathBuf>);
impl Drop for IndexLock {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn lock_index(root: &Path) -> io::Result<(PathBuf, File, IndexLock)> {
    let bytes = checked(status::git(root).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "index",
    ]))?;
    let index =
        PathBuf::from(OsStr::from_bytes(bytes.strip_suffix(b"\n").ok_or_else(
            || io::Error::other("Git did not return an index path"),
        )?));
    let mut path: OsString = index.as_os_str().into();
    path.push(".lock");
    let path = PathBuf::from(path);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((index, file, IndexLock(Some(path))))
}

pub(crate) fn staged_tree(root: &Path) -> io::Result<(IndexLock, String)> {
    let (index, _, guard) = lock_index(root)?;
    let temporary = tempfile::tempdir_in(
        index
            .parent()
            .ok_or_else(|| io::Error::other("Index has no parent"))?,
    )?;
    let private = temporary.path().join("index");
    fs::copy(&index, &private)?;
    let result = checked(
        status::git(root)
            .env("GIT_INDEX_FILE", &private)
            .arg("write-tree"),
    )?;
    let tree = String::from_utf8(result).map_err(|_| io::Error::other("Invalid staged tree"))?;
    Ok((guard, tree.trim_end().to_owned()))
}

pub(crate) fn checked(command: &mut Command) -> io::Result<Vec<u8>> {
    check(command.output()?)
}

fn check(result: std::process::Output) -> io::Result<Vec<u8>> {
    if result.status.success() {
        Ok(result.stdout)
    } else {
        Err(io::Error::other(status::display(&result.stderr)))
    }
}
