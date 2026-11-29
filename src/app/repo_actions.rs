use std::{ffi::OsStr, io, os::unix::ffi::OsStrExt, path::Path};
use zeroize::Zeroizing;

use super::{App, Tab};
use crate::{
    history::{self, Branch, Tag},
    status,
    worktree::{self, Integration, LinkedCheckout, ProjectDestination, Remote, Revision, TagPublication},
};

impl App {
    pub(super) fn repo_binding(&mut self, group: char, key: char) -> bool {
        match (group, key) {
            ('b', 'n' | 'c') => self.create_bound_branch(key == 'c'),
            ('b', 'r' | 'u') => self.change_bound_branch(key == 'u'),
            ('m', 'm') | ('r', 'b') => self.integrate_bound_revision(group == 'r'),
            ('t', 't' | 'a' | 's') => self.create_bound_tag(key),
            ('t', 'l') => {
                if self.tab != Tab::Branches {
                    self.select_tab(Tab::Branches);
                }
                if let Some(status) = &self.status {
                    self.browse.show_tags(&status.root);
                }
            }
            ('t', 'p' | 'd') => self.change_bound_tag(key == 'p'),
            ('Z', 'l' | 'o' | 'd') => self.linked_checkout_binding(key),
            ('o', 'c' | 'i') => self.new_project_binding(key == 'c'),
            ('M', 'l' | 'a' | 'r' | 'u' | 'd') => self.remote_binding(key),
            _ => return false,
        }
        true
    }

    fn bound_revision(&self) -> Option<Revision> {
        if !matches!(self.tab, Tab::Branches | Tab::Commits) {
            return None;
        }
        if let Some(tag) = self.browse.selected_tag() {
            Some(Revision::Ref(tag.reference, tag.oid))
        } else if let Some(branch) = self.browse.branch_target() {
            Some(Revision::branch(branch))
        } else {
            self.browse.revision_target().map(Revision::Commit)
        }
    }

    fn creation_revision(&mut self) -> Option<Revision> {
        let revision = self.bound_revision()
            .or_else(|| (self.tab == Tab::Status).then_some(Revision::Head));
        if revision.is_none() {
            self.show_binding_result("Revision required", "Select a revision first".into());
        }
        revision
    }

    fn create_bound_branch(&mut self, switch: bool) {
        let Some(revision) = self.creation_revision() else { return };
        self.load_binding("Branch starting point", move |root| revision.pin(root), move |app, source| {
            app.input_binding("New branch name", move |app, name| {
                let verb = if switch { "Create and switch to" } else { "Create without switching:" };
                app.confirm_binding(
                    format!("{verb} {}\nFrom: {}", label(name.as_ref()), source.label()),
                    false,
                    Box::new(move |root, _| source.new_branch(root, &name, switch)),
                );
            });
        });
    }

    fn change_bound_branch(&mut self, tracking: bool) {
        let choose = move |app: &mut App, branch: Branch| {
            if branch.remote {
                app.show_binding_result("Local branch required", "Select a local branch".into());
            } else if tracking {
                app.choose_bound_upstream(branch);
            } else {
                app.input_binding("New branch name", move |app, name| {
                    app.confirm_binding(
                        format!("Rename branch\nFrom: {}\nTo: {}", branch_label(&branch), label(name.as_ref())),
                        false,
                        Box::new(move |root, _| worktree::rename_branch(root, &branch, &name)),
                    );
                });
            }
        };
        if self.tab == Tab::Branches && let Some(branch) = self.browse.branch_target() {
            choose(self, branch);
        } else if self.tab == Tab::Status {
            self.load_binding("Current branch", |root| {
                history::branches(root)?.into_iter().find(|branch| branch.current)
                    .ok_or_else(|| io::Error::other("Switch to a local branch with a commit first"))
            }, choose);
        } else {
            self.read_binding_choices("Choose a local branch", |root| {
                Ok(history::branches(root)?.into_iter().filter(|branch| !branch.remote)
                    .map(|branch| (branch_label(&branch), branch)).collect())
            }, choose);
        }
    }

    fn choose_bound_upstream(&mut self, branch: Branch) {
        let reference = branch.reference.clone();
        let previous = branch.upstream.as_deref().map_or_else(|| "none".into(), label);
        let unset = branch.upstream.is_some();
        self.read_binding_choices("Choose an upstream", move |root| {
            let refs = history::branches(root)?;
            let mut options = Vec::with_capacity(refs.len());
            if unset {
                options.push(("Unset current upstream".into(), None));
            }
            options.extend(refs.into_iter().filter(|other| other.reference != reference)
                .map(|other| (branch_label(&other), Some(other))));
            Ok(options)
        }, move |app, upstream| {
            let next = upstream.as_ref().map_or_else(|| "none".into(), branch_label);
            app.confirm_binding(
                format!("Change upstream for {}\nFrom: {previous}\nTo: {next}", branch_label(&branch)),
                false,
                Box::new(move |root, _| worktree::set_upstream(root, &branch, upstream.as_ref())),
            );
        });
    }

    fn integrate_bound_revision(&mut self, rebase: bool) {
        let choose = move |app: &mut App, revision| {
            app.load_binding(
                "Compare current and selected revisions",
                move |root| Integration::read(root, revision, rebase),
                |app, plan| app.confirm_binding(plan.title(), false, Box::new(move |root, _| plan.run(root))),
            );
        };
        if let Some(revision) = self.bound_revision() {
            choose(self, revision);
        } else {
            self.read_binding_choices("Choose a revision", |root| {
                let mut choices: Vec<_> = history::branches(root)?.into_iter().filter(|branch| !branch.current)
                    .map(|branch| (branch_label(&branch), Revision::branch(branch))).collect();
                choices.extend(history::tags(root)?.into_iter().map(|tag| {
                    (tag_label(&tag), Revision::Ref(tag.reference, tag.oid))
                }));
                Ok(choices)
            }, choose);
        }
    }

    fn create_bound_tag(&mut self, key: char) {
        let Some(revision) = self.creation_revision() else { return };
        self.load_binding("Tag target", move |root| revision.pin(root), move |app, target| {
            app.input_binding("New tag name", move |app, name| {
                let kind = match key {
                    's' => "signed",
                    'a' => "annotated",
                    _ => "lightweight",
                };
                let title = format!("Create {kind} tag {}\nAt: {}", label(name.as_ref()), target.label());
                if key == 't' {
                    app.confirm_binding(title, false, Box::new(move |root, _| target.lightweight_tag(root, &name)));
                } else {
                    app.input_binding("Tag message", move |app, message| {
                        if message.trim().is_empty() {
                            app.show_binding_result("Tag message required", "Enter a non-empty message".into());
                            return;
                        }
                        app.confirm_binding(
                            format!("{title}\nMessage: {}", label(message.as_ref())),
                            false,
                            Box::new(move |root, _| target.tag(root, &name, &message, key == 's')),
                        );
                    });
                }
            });
        });
    }

    fn change_bound_tag(&mut self, publish: bool) {
        let choose = move |app: &mut App, tag: Tag| {
            if publish {
                app.read_binding_choices("Choose tag push remote", remote_choices, move |app, remote| {
                    app.load_binding("Tag push destination", move |root| {
                        let destination = TagPublication::read(root, remote, &tag)?;
                        Ok((destination, tag))
                    }, |app, (destination, tag)| {
                        app.confirm_binding(
                            format!("Publish tag without force\n{}\nTo: {}", tag_label(&tag), destination.label()),
                            false,
                            Box::new(move |root, _| destination.run(root, &tag)),
                        );
                    });
                });
            } else {
                app.confirm_binding(
                    format!("Delete local tag only\n{}", tag_label(&tag)),
                    false,
                    Box::new(move |root, _| worktree::delete_tag(root, &tag)),
                );
            }
        };
        if self.tab == Tab::Branches && let Some(tag) = self.browse.selected_tag() {
            choose(self, tag);
        } else {
            self.read_binding_choices("Choose a local tag", |root| {
                Ok(history::tags(root)?.into_iter().map(|tag| (tag_label(&tag), tag)).collect())
            }, choose);
        }
    }

    fn linked_checkout_binding(&mut self, key: char) {
        if key == 'l' {
            self.read_binding_result("Worktrees", |root| {
                Ok(LinkedCheckout::list(root)?.into_iter().map(|tree| tree.label(root)).collect::<Vec<_>>().join("\n"))
            });
            return;
        }
        let remove = key == 'd';
        self.read_binding_choices(if remove { "Remove a linked worktree" } else { "Open a worktree" }, move |root| {
            Ok(LinkedCheckout::list(root)?.into_iter()
                .filter(|tree| if remove { tree.removable(root) } else { tree.available() })
                .map(|tree| (tree.label(root), tree)).collect())
        }, move |app, tree| {
            if remove {
                let Some(status) = &app.status else { return };
                app.confirm_binding(
                    format!("Remove clean linked worktree\n{}", tree.label(&status.root)),
                    false,
                    Box::new(move |root, _| tree.remove(root)),
                );
            } else {
                app.load_binding("Check worktree path", move |root| tree.open(root), App::open);
            }
        });
    }

    fn new_project_binding(&mut self, clone: bool) {
        if clone {
            self.secret_binding("Clone URL (no embedded credentials)", |app, url| {
                let url = Zeroizing::new(url);
                if let Err(error) = worktree::validate_url(&url, false) {
                    app.show_binding_result("Invalid clone URL", error.to_string());
                } else {
                    app.project_destination_binding(Some(url));
                }
            });
        } else {
            self.project_destination_binding(None);
        }
    }

    fn project_destination_binding(&mut self, url: Option<Zeroizing<String>>) {
        let title = if url.is_some() { "Clone into a new local directory" } else { "Initialize in a new local directory" };
        self.input_binding(title, move |app, value| {
            let dest = match ProjectDestination::resolve(&app.launch, &value) {
                Ok(dest) => dest,
                Err(error) => {
                    app.show_binding_result(title, error.to_string());
                    return;
                }
            };
            let path = label(dest.path.as_os_str());
            let confirm = url.as_ref().map_or_else(
                || format!("Initialize Git repository\nAt: {path}"),
                |source| format!("Clone {}\nInto: {path}", label(source.as_str().as_ref())),
            );
            app.confirm_project(confirm, dest.path.clone(), move |path| {
                dest.run(path, url.as_ref().map(|source| source.as_str()))
            });
        });
    }

    fn remote_binding(&mut self, key: char) {
        match key {
            'l' => self.read_binding_result("Configured remotes", |root| {
                let remotes = Remote::list(root)?;
                Ok(if remotes.is_empty() { "No remotes configured".into() } else {
                    remotes.into_iter().map(|remote| remote.label()).collect::<Vec<_>>().join("\n")
                })
            }),
            'a' => self.input_binding("New remote name", |app, name| {
                app.remote_url_binding("Fetch URL for the new remote", move |app, url| {
                    app.confirm_binding(
                        format!("Add remote {}\nFetch URL: {}", label(name.as_ref()), label(url.as_str().as_ref())),
                        false,
                        Box::new(move |root, _| Remote::add(root, &name, &url)),
                    );
                });
            }),
            _ => self.read_binding_choices("Choose a remote", remote_choices, move |app, remote| {
                match key {
                    'r' => app.input_binding("New remote name", move |app, name| {
                        app.confirm_binding(
                            format!("Rename remote\nFrom: {}\nTo: {}", remote.label(), label(name.as_ref())),
                            false,
                            Box::new(move |root, _| remote.rename(root, &name)),
                        );
                    }),
                    'u' => app.choose_binding("Choose which URL to edit", vec![
                        (format!("Fetch · {}", remote.urls(false)), (false, "fetch")),
                        (format!("Push · {}", remote.urls(true)), (true, "push")),
                    ], move |app, (push, kind)| {
                        app.remote_url_binding(if push { "New push URL" } else { "New fetch URL" }, move |app, url| {
                            app.confirm_binding(
                                format!("Set first {kind} URL for {}\nCurrent: {}\nNew: {}",
                                    label(&remote.name), remote.urls(push), label(url.as_str().as_ref())),
                                false,
                                Box::new(move |root, _| remote.set_url(root, push, &url)),
                            );
                        });
                    }),
                    _ => app.confirm_binding(
                        format!("Remove remote and its local tracking refs\n{}", remote.label()),
                        false,
                        Box::new(move |root, _| remote.remove(root)),
                    ),
                }
            }),
        }
    }

    fn remote_url_binding(
        &mut self,
        title: &'static str,
        run: impl FnOnce(&mut App, Zeroizing<String>) + Send + 'static,
    ) {
        self.secret_binding(title, move |app, url| {
            let url = Zeroizing::new(url);
            if let Err(error) = worktree::validate_url(&url, true) {
                app.show_binding_result("Invalid remote URL", error.to_string());
            } else {
                run(app, url);
            }
        });
    }
}

fn label(value: &OsStr) -> String {
    status::display(value.as_bytes())
}

fn branch_label(branch: &Branch) -> String {
    format!("{} · {}", label(&branch.reference), branch.oid)
}

fn tag_label(tag: &Tag) -> String {
    format!("{} · {}", label(&tag.name), tag.oid)
}

fn remote_choices(root: &Path) -> io::Result<Vec<(String, Remote)>> {
    Ok(Remote::list(root)?.into_iter().map(|remote| (remote.label(), remote)).collect())
}
