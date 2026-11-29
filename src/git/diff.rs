use std::{io::{self, Read}, path::PathBuf, process::{Command, Stdio}};

use crate::status::{self, display};

const LIMIT: usize = 512 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer { Staged, Unstaged }

impl Layer {
    pub(crate) fn title(self) -> &'static str {
        match self { Self::Staged => "Staged · HEAD → index", Self::Unstaged => "Unstaged · index → worktree" }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub root: PathBuf,
    pub path: PathBuf,
    pub original: Option<PathBuf>,
    pub untracked: bool,
    pub layer: Layer,
    pub generation: u64,
}

pub(crate) struct Patch {
    pub unified: Vec<String>,
    pub split: Vec<(String, String)>,
    pub raw: Vec<u8>,
}

pub(crate) fn read(target: &Target) -> io::Result<Patch> {
    let mut command = status::git(&target.root);
    command.args(["--literal-pathspecs", "-c", "diff.mnemonicPrefix=false", "diff", "--patch", "--full-index", "--no-ext-diff",
        "--no-textconv", "--no-color", "--no-relative", "--submodule=short", "--src-prefix=a/", "--dst-prefix=b/",
        "--output-indicator-new=+", "--output-indicator-old=-", "--output-indicator-context= ", "--find-renames"]);
    let no_index = target.untracked && target.layer == Layer::Unstaged;
    if target.untracked && target.layer == Layer::Staged { return Ok(parse(b"")); }
    if no_index {
        if !target.root.join(&target.path).symlink_metadata()?.file_type().is_file() {
            return Ok(parse(b"Preview unavailable for this untracked file type"));
        }
        command.args(["--no-index", "--", "/dev/null"]).arg(&target.path);
    } else {
        if target.layer == Layer::Staged { command.arg("--cached"); }
        command.arg("--").arg(&target.path);
        if let Some(old) = &target.original { command.arg(old); }
    }
    capture(command, no_index)
}

fn capture(mut command: Command, no_index: bool) -> io::Result<Patch> {
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut bytes = Vec::new();
    let read = child.stdout.take().unwrap().take((LIMIT + 1) as u64).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > LIMIT { let _ = child.kill(); }
    let exit = child.wait()?;
    read?;
    if bytes.len() > LIMIT { return Ok(parse(b"Patch truncated: exceeds the 512 KiB preview limit")); }
    if !(exit.success() || no_index && exit.code() == Some(1)) {
        return Err(io::Error::other(format!("Git diff unavailable ({exit})")));
    }
    Ok(parse(&bytes))
}

pub(crate) fn parse(bytes: &[u8]) -> Patch {
    let mut patch = Patch { unified: Vec::new(), split: Vec::new(), raw: bytes.to_vec() };
    let mut lines = bytes.strip_suffix(b"\n").unwrap_or(bytes).split(|&byte| byte == b'\n');
    if bytes.is_empty() { return patch; }
    let mut old = 0;
    let mut new = 0;
    let mut hunk = false;
    let mut deleted = Vec::new();
    let mut added = Vec::new();
    for line in &mut lines {
        let raw = display(line);
        patch.unified.push(raw.clone());
        if hunk && let Some((&marker, text)) = line.split_first() {
            match marker {
                b'-' => { deleted.push(numbered(old, '-', text)); old += 1; continue; }
                b'+' => { added.push(numbered(new, '+', text)); new += 1; continue; }
                b'\\' if line == b"\\ No newline at end of file" => {
                    if let Some(previous) = added.last_mut().or_else(|| deleted.last_mut()) {
                        previous.push_str(" [no newline]");
                        continue;
                    }
                }
                _ => {}
            }
        }
        flush(&mut patch.split, &mut deleted, &mut added);
        if let Some((left, right)) = coordinates(line) {
            (old, new) = (left, right);
            hunk = true;
            patch.split.push((raw.clone(), raw));
        } else if hunk && let Some(text) = line.strip_prefix(b" ") {
            patch.split.push((numbered(old, ' ', text), numbered(new, ' ', text)));
            old += 1;
            new += 1;
        } else {
            if line.starts_with(b"diff --git ") { hunk = false; }
            patch.split.push((raw, String::new()));
        }
    }
    flush(&mut patch.split, &mut deleted, &mut added);
    patch
}

fn coordinates(line: &[u8]) -> Option<(usize, usize)> {
    fn start(range: &[u8], sign: u8) -> Option<usize> {
        let digits = range.strip_prefix(&[sign])?.split(|&b| b == b',').next()?;
        std::str::from_utf8(digits).ok()?.parse().ok()
    }
    let mut fields = line.strip_prefix(b"@@ ")?.split(|&byte| byte == b' ');
    Some((start(fields.next()?, b'-')?, start(fields.next()?, b'+')?))
}

fn numbered(number: usize, marker: char, text: &[u8]) -> String {
    format!("{number:>5} {marker} {}", display(text))
}

fn flush(rows: &mut Vec<(String, String)>, deleted: &mut Vec<String>, added: &mut Vec<String>) {
    let mut left = deleted.drain(..);
    let mut right = added.drain(..);
    while left.len() != 0 || right.len() != 0 {
        rows.push((left.next().unwrap_or_default(), right.next().unwrap_or_default()));
    }
}
