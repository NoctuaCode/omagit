use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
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

pub(crate) fn hunk(target: &Target, shown: &[u8], selected: usize) -> io::Result<()> {
    if target.original.is_some() || target.untracked {
        return Err(io::Error::other(
            "Select a text hunk in a tracked file without a rename",
        ));
    }
    let reverse = target.layer == Layer::Staged;
    let (index, lock_file, mut lock) = lock_index(&target.root)?;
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
    let mut lock_file = lock_file;
    io::copy(&mut File::open(private)?, &mut lock_file)?;
    lock_file.sync_all()?;
    drop(lock_file);
    fs::rename(lock.0.as_ref().unwrap(), index)?;
    lock.0 = None;
    Ok(())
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
    let invalid = || io::Error::other("Hunk does not exactly match the indexed blob");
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
