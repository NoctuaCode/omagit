use std::{fs, io, os::unix::ffi::OsStrExt, path::{Path, PathBuf}};

use crate::{history::{self, Stash}, index::checked, status::git};

const STASH: &str = "refs/stash";

pub(crate) fn list(root: &Path) -> io::Result<(Vec<Stash>, Option<Vec<u8>>)> {
    let path = logfile(root).ok();
    let before = path.as_ref().and_then(|path| fs::read(path).ok());
    let entries = history::stashes(root)?;
    let after = path.as_ref().and_then(|path| fs::read(path).ok());
    if before != after { return Err(io::Error::other("Stash list changed while loading; refresh")); }
    Ok((entries, after))
}

pub(crate) fn remove(root: &Path, item: &Stash, shown: &[u8], pop: bool) -> io::Result<()> {
    let path = logfile(root)?;
    let repository = git2::Repository::open(root).map_err(git2_error)?;
    let mut transaction = repository.transaction().map_err(git2_error)?;
    transaction.lock_ref(STASH).map_err(git2_error)?;
    let stale = || io::Error::other("Stash list changed; refresh and confirm again");
    if fs::read(&path)? != shown { return Err(stale()); }
    let position: usize = item.selector.strip_prefix("stash@{").and_then(|value| value.strip_suffix('}'))
        .and_then(|value| value.parse().ok()).ok_or_else(stale)?;
    let mut reflog = repository.reflog(STASH).map_err(git2_error)?;
    let identity = git2::Oid::from_str(&item.oid).map_err(git2_error)?;
    if reflog.get(position).is_none_or(|entry| entry.id_new() != identity) { return Err(stale()); }
    if reflog.get(0).map(|entry| entry.id_new()) != Some(repository.refname_to_id(STASH).map_err(git2_error)?) {
        return Err(io::Error::other("Stash ref and reflog disagree; refusing to remove an entry"));
    }
    reflog.remove(position, true).map_err(git2_error)?;
    if reflog.is_empty() {
        transaction.remove(STASH).map_err(git2_error)?;
    } else {
        if position == 0 {
            let next = reflog.get(0).unwrap().id_new();
            // The replacement reflog is supplied below. A signature is still needed by libgit2.
            let signature = reflog.get(0).unwrap().committer().to_owned();
            transaction.set_target(STASH, next, Some(&signature), "Sindri stash removal").map_err(git2_error)?;
        }
        transaction.set_reflog(STASH, reflog).map_err(git2_error)?;
    }
    if pop { history::apply_stash(root, item)?; }
    transaction.commit().map_err(|error| {
        io::Error::other(format!("Stash removal may be incomplete; refresh before retrying: {error}"))
    })
}

fn logfile(root: &Path) -> io::Result<PathBuf> {
    let format = checked(git(root).args(["rev-parse", "--show-ref-format"]))?;
    if format != b"files\n" { return Err(io::Error::other("Exact stash removal requires Git's files reference backend")); }
    let common = checked(git(root).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    let raw = common.strip_suffix(b"\n").ok_or_else(|| io::Error::other("Git did not report its common directory"))?;
    Ok(Path::new(std::ffi::OsStr::from_bytes(raw)).join("logs/refs/stash"))
}

fn git2_error(error: git2::Error) -> io::Error { io::Error::other(error) }
