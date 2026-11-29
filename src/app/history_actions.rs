use std::path::{Component, Path};

use crate::history::{self, HistorySource};

use super::{App, Tab};

impl App {
    pub(super) fn history_binding(&mut self, group: char, key: char) -> bool {
        let Some(status) = &self.status else {
            return false;
        };
        match (self.tab, group, key) {
            (Tab::Commits, 'l', 'o') => {
                if let Err(problem) = self.browse.load_older(&status.root) {
                    self.show_binding_result("Commit history", problem.into());
                }
            }
            (Tab::Commits, 'l', 'f') => self.input_binding(
                "Find: ref:… path:… author:… message:… oid:… (empty = HEAD)",
                |app, input| match search_source(&input) {
                    Ok(source) => {
                        if let Some(status) = &app.status {
                            app.browse.open_history(&status.root, source);
                        }
                    }
                    Err(problem) => app.show_binding_result("Find commits", problem.into()),
                },
            ),
            (Tab::Commits, 'l', 'r') => {
                self.browse
                    .open_history(&status.root, HistorySource::Reflog);
            }
            (Tab::Commits | Tab::Branches, 'd', 'd') => {
                if let Some(selected) = self.browse.revision_target() {
                    self.input_binding(
                        "Compare this revision with (empty = HEAD)",
                        move |app, input| {
                            app.read_binding_result("Compare revisions", move |root| {
                                history::compare(root, ref_or_head(&input), &selected)
                            });
                        },
                    );
                } else {
                    self.show_binding_result("Compare revisions", "Select a revision first".into());
                }
            }
            (Tab::Commits | Tab::Branches, 'd', 'r') => self.input_binding(
                "Compare two patch series · old-base..old-tip | new-base..new-tip",
                |app, input| {
                    app.read_binding_result("Compare patch series", move |root| {
                        let (old, new) = input
                            .split_once('|')
                            .and_then(|(old, new)| Some((series(old)?, series(new)?)))
                            .ok_or_else(|| {
                                std::io::Error::other("Enter old-base..old-tip | new-base..new-tip")
                            })?;
                        history::compare_series(root, old, new)
                    });
                },
            ),
            (Tab::Commits, 'V', 'v') => {
                if self.edit.is_some() || self.operation.is_some() {
                    self.show_binding_result(
                        "Revert",
                        "Finish or abort the active operation first".into(),
                    );
                } else {
                    match self.browse.revert_action(&status.branch) {
                        Ok(action) => self.confirm_binding(action.title, action.input, action.run),
                        Err(problem) => self.show_binding_result("Revert", problem.into()),
                    }
                }
            }
            _ => return false,
        }
        true
    }
}

fn ref_or_head(value: &str) -> &str {
    let value = value.trim();
    if value.is_empty() { "HEAD" } else { value }
}

fn series(value: &str) -> Option<(&str, &str)> {
    let (base, tip) = value.split_once("..")?;
    let (base, tip) = (base.trim(), tip.trim());
    (!base.is_empty() && !tip.is_empty() && !tip.starts_with('.')).then_some((base, tip))
}

fn search_source(input: &str) -> Result<HistorySource, &'static str> {
    let input = input.trim_start();
    if input.is_empty() {
        return Ok(HistorySource::Head);
    }
    let (field, value) = match input.split_once(':') {
        Some((field @ ("ref" | "path" | "author" | "message" | "oid"), value)) => (field, value),
        _ => ("message", input),
    };
    let value = if field == "path" { value } else { value.trim() };
    if value.is_empty() || value.as_bytes().contains(&0) {
        return Err("Enter a non-empty search value");
    }
    Ok(match field {
        "ref" => HistorySource::Ref(value.into()),
        "path" => {
            let path = Path::new(value);
            if path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
                return Err("Enter a repository-relative file or directory path");
            }
            HistorySource::Path(value.into())
        }
        "author" => HistorySource::Author(value.into()),
        "oid" => HistorySource::Oid(value.into()),
        _ => HistorySource::Message(value.into()),
    })
}
