use std::{collections::BTreeSet, ffi::OsStr, io, os::unix::ffi::OsStrExt, path::Path};

use super::{App, Mode, Tab, browse};
use crate::{diff::Layer, index, rewrite::Amend, stash, status};

impl App {
    pub(super) fn status_binding(&mut self, group: char, key: char) {
        if self.pending.is_some() || self.mutation.is_some() {
            return;
        }
        match (self.tab, group, key) {
            (Tab::Status, 'c', 'a' | 'm') => self.amend_binding(key == 'a'),
            (Tab::Status, 's', 'm' | 'a' | 'u' | 'U') => {
                self.bulk_index(matches!(key, 'm' | 'a'), matches!(key, 'm' | 'u'));
            }
            (Tab::Status, 'k', 'h') => self.discard_hunk_binding(),
            (Tab::Status | Tab::Stash, 'z', 'z' | 's' | 'k') => {
                self.create_stash_binding(key);
            }
            (Tab::Stash, 'z', 'w' | 'b') => self.selected_stash_binding(key == 'b'),
            _ => {}
        }
    }

    pub(super) fn toggle_path_mark(&mut self) {
        if self.tab != Tab::Status || self.mode != Mode::Status || self.pending.is_some() {
            return;
        }
        let Some((_, entry)) = self.entry() else {
            return;
        };
        if let Some(mark) = self
            .status_marks
            .iter()
            .position(|path| *path == entry.path)
        {
            self.status_marks.swap_remove(mark);
        } else {
            let path = entry.path.clone();
            self.status_marks.push(path);
        }
    }

    fn bulk_index(&mut self, stage: bool, marked: bool) {
        let Some(status) = &self.status else { return };
        let root = status.root.clone();
        let marks: BTreeSet<&Path> = if marked {
            self.status_marks
                .iter()
                .map(|path| path.as_path())
                .collect()
        } else {
            BTreeSet::new()
        };
        let mut paths = BTreeSet::new();
        for entry in &status.entries {
            if marked && !marks.contains(entry.path.as_path()) {
                continue;
            }
            if entry.conflicted() {
                self.problem = "Resolve conflicted files individually with s".into();
                return;
            }
            let change = if stage { entry.worktree } else { entry.index };
            if change == '.' {
                continue;
            }
            paths.insert(&entry.path);
            if change == 'R'
                && let Some(original) = &entry.original
            {
                paths.insert(original);
            }
        }
        if paths.is_empty() {
            self.problem = if marked && marks.is_empty() {
                "Mark paths with M in the Status list first"
            } else if stage {
                "No unstaged changes in the selected scope"
            } else {
                "No staged changes in the selected scope"
            }
            .into();
            return;
        }
        let verb = if stage { "Stage" } else { "Unstage" };
        let scope = if marked { "marked" } else { "all" };
        let count = paths.len();
        let paths: Vec<_> = paths.into_iter().cloned().collect();
        self.confirm_binding(
            format!("{verb} {scope} Status changes · {count} paths\nWorking files will not change"),
            false,
            Box::new(move |current, _| {
                same_worktree(current, &root)?;
                index::files(current, &paths, stage)
            }),
        );
    }

    fn amend_binding(&mut self, include_staged: bool) {
        if self.operation.is_some() || self.edit.is_some() {
            self.problem = "Finish or cancel the active operation before amending".into();
            return;
        }
        let Some(root) = self.status.as_ref().map(|status| status.root.clone()) else {
            return;
        };
        self.load_binding(
            "Reading amendment target",
            move |root| Amend::read(root, include_staged),
            move |app, target| {
                let heading = if include_staged {
                    "Amend with staged changes · keep commit message"
                } else {
                    "Amend message only · leave staged changes untouched"
                };
                let reference = display_name(&target.reference);
                let tip = &target.tip;
                app.confirm_binding(
                    format!("{heading}\n{reference} @ {tip}\nRecovery: refs/sindri/recovery/{tip}\nContinue only if this commit has never been shared."),
                    !include_staged,
                    Box::new(move |current, input| {
                        same_worktree(current, &root)?;
                        target.run(current, input)
                    }),
                );
            },
        );
    }

    fn discard_hunk_binding(&mut self) {
        let Some((status, entry)) = self.entry() else {
            return;
        };
        let selection = (|| {
            let target = self.wanted.as_ref()?;
            let patch = self.patch.as_ref()?.as_ref().ok()?;
            if self.mode != Mode::Preview
                || self.layer != Layer::Unstaged
                || entry.conflicted()
                || target.layer != Layer::Unstaged
                || target.untracked
                || target.original.is_some()
                || target.root != status.root
                || target.path != entry.path
                || target.generation != self.generation
            {
                return None;
            }
            let (selected, _) = browse::selected_hunk(patch, self.layout, self.scroll.0)?;
            let header = patch
                .raw
                .split(|&byte| byte == b'\n')
                .filter(|line| line.starts_with(b"@@ "))
                .nth(selected)?;
            Some((
                target.clone(),
                patch.raw.clone(),
                selected,
                status::display(header),
            ))
        })();
        let Some((target, shown, selected, header)) = selection else {
            self.problem = "Open the preview and select an unstaged tracked text hunk".into();
            return;
        };
        self.confirm_binding(
            format!(
                "Discard unstaged hunk {} · {}\n{header}\nStaged changes will stay intact",
                selected + 1,
                entry.label
            ),
            false,
            Box::new(move |root, _| {
                same_worktree(root, &target.root)?;
                index::discard_hunk(&target, &shown, selected)
            }),
        );
    }

    fn create_stash_binding(&mut self, key: char) {
        let Some(root) = self.status.as_ref().map(|status| status.root.clone()) else {
            return;
        };
        let (mode, title) = match key {
            's' => (stash::Create::Staged, "Stash staged changes only"),
            'k' => (
                stash::Create::KeepStaged,
                "Stash tracked and untracked changes, keeping staged changes",
            ),
            _ => (stash::Create::All, "Stash tracked and untracked changes"),
        };
        self.confirm_binding(
            format!(
                "{title}\n{}\nEnter a stash message",
                display_name(root.as_os_str())
            ),
            true,
            Box::new(move |current, message| {
                same_worktree(current, &root)?;
                mode.run(current, &message)
            }),
        );
    }

    fn selected_stash_binding(&mut self, branch: bool) {
        let Some(root) = self.status.as_ref().map(|status| status.root.clone()) else {
            return;
        };
        let Some(item) = self.browse.selected_stash() else {
            self.problem = "Select a stash entry first".into();
            return;
        };
        let heading = if branch {
            "Create a branch from the stash's original base and restore it\nEnter a branch name"
        } else {
            "Apply stash without restoring its saved index state"
        };
        self.confirm_binding(
            format!(
                "{heading}\n{} @ {}\nThe stash entry will be kept",
                item.selector, item.oid
            ),
            branch,
            Box::new(move |current, name| {
                same_worktree(current, &root)?;
                if branch {
                    stash::branch(current, &item, &name)
                } else {
                    stash::apply_worktree(current, &item)
                }
            }),
        );
    }
}

fn display_name(name: &OsStr) -> String {
    status::display(name.as_bytes())
}

fn same_worktree(current: &Path, expected: &Path) -> io::Result<()> {
    if current != expected {
        return Err(io::Error::other(
            "Worktree changed; refresh and confirm again",
        ));
    }
    Ok(())
}
