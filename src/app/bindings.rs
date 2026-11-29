use ratatui::{
    Frame,
    crossterm::event::KeyCode,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Wrap},
};

use super::{App, Mode, Recovery, Tab, hosted, theme};

pub(super) type Group = (char, &'static str, &'static [(char, &'static str)]);

const PROJECT: Group = (
    'o',
    "Project",
    &[
        ('p', "Choose project"),
        ('h', "Choose host"),
        ('c', "Clone by URL"),
        ('i', "Initialize"),
    ],
);
const LOCAL: &[Group] = &[
    (
        'f',
        "Fetch",
        &[
            ('f', "Default remote"),
            ('r', "Choose remote"),
            ('a', "All remotes"),
            ('p', "Default with prune"),
            ('A', "All with prune"),
        ],
    ),
    (
        'F',
        "Pull",
        &[('f', "Fast-forward only"), ('m', "Merge"), ('r', "Rebase")],
    ),
    (
        'P',
        "Push",
        &[
            ('p', "Push upstream"),
            ('u', "Set upstream and push"),
            ('d', "Dry run"),
        ],
    ),
    (
        'Z',
        "Worktrees",
        &[('n', "New"), ('l', "List"), ('o', "Open"), ('d', "Remove")],
    ),
    (
        'M',
        "Remotes",
        &[
            ('l', "List"),
            ('a', "Add"),
            ('r', "Rename"),
            ('u', "Edit URL"),
            ('d', "Remove"),
        ],
    ),
];
const TAG: Group = (
    't',
    "Tags",
    &[('t', "Lightweight"), ('a', "Annotated"), ('s', "Signed")],
);
const STASH_CREATE: &[(char, &str)] = &[
    ('z', "Stash including untracked"),
    ('s', "Stash staged only"),
    ('k', "Stash, keep staged"),
];
const STATUS: &[Group] = &[
    (
        'c',
        "Commit",
        &[
            ('c', "Commit staged"),
            ('a', "Amend with staged changes"),
            ('m', "Amend message only"),
        ],
    ),
    (
        's',
        "Stage / unstage",
        &[
            ('m', "Stage marked"),
            ('u', "Unstage marked"),
            ('a', "Stage all"),
            ('U', "Unstage all"),
        ],
    ),
    (
        'k',
        "Discard",
        &[
            ('f', "Discard selected file changes"),
            ('h', "Discard highlighted unstaged hunk"),
        ],
    ),
    (
        'b',
        "Branch",
        &[
            ('b', "Switch"),
            ('n', "Create without switching"),
            ('c', "Create and switch"),
        ],
    ),
    ('z', "Stash", STASH_CREATE),
    TAG,
];
const COMMITS: &[Group] = &[
    (
        'l',
        "History",
        &[
            ('o', "Load older"),
            ('f', "Search history"),
            ('r', "Reflog"),
        ],
    ),
    (
        'd',
        "Diff",
        &[('d', "Compare revisions"), ('r', "Compare patch series")],
    ),
    (
        'A',
        "Apply changes",
        &[
            ('p', "Cherry-pick"),
            ('f', "Apply file"),
            ('h', "Apply hunk"),
        ],
    ),
    ('V', "Revert", &[('v', "Revert commit")]),
    (
        'r',
        "Rebase and rewrite",
        &[
            ('w', "Reword"),
            ('s', "Squash marked"),
            ('e', "Edit commit"),
        ],
    ),
    (
        'b',
        "Branch",
        &[('n', "Create from selection"), ('o', "Detach at commit")],
    ),
    TAG,
];
const BRANCHES: &[Group] = &[
    (
        'b',
        "Branch",
        &[
            ('b', "Switch selected local branch"),
            ('n', "Create from selection"),
            ('c', "Create and switch from selection"),
            ('t', "Create local tracking branch"),
            ('u', "Set / unset upstream"),
            ('r', "Rename"),
            ('d', "Delete merged branch"),
            ('o', "Detach at commit"),
        ],
    ),
    (
        'd',
        "Diff",
        &[('d', "Compare revisions"), ('r', "Compare patch series")],
    ),
    ('m', "Merge", &[('m', "Merge into current branch")]),
    (
        'r',
        "Rebase and rewrite",
        &[('b', "Rebase current branch onto selection")],
    ),
    (
        't',
        "Tags",
        &[
            ('l', "Browse tags"),
            ('t', "Lightweight"),
            ('a', "Annotated"),
            ('s', "Signed"),
            ('p', "Publish selected tag"),
            ('d', "Delete selected local tag"),
        ],
    ),
    ('N', "Review", &[('n', "Open review from local branch")]),
];
const STASH: &[Group] = &[(
    'z',
    "Stash",
    &[
        ('z', "Stash including untracked"),
        ('s', "Stash staged only"),
        ('k', "Stash, keep staged"),
        ('a', "Apply with index"),
        ('w', "Apply without index"),
        ('p', "Pop"),
        ('d', "Drop"),
        ('b', "Branch from stash"),
    ],
)];
const RECOVERY: &[(char, &str)] = &[('c', "Continue"), ('a', "Abort"), ('s', "Skip")];

#[derive(Default)]
pub(super) struct Menu {
    current: Option<char>,
    scroll: usize,
}

impl Menu {
    pub(super) fn is_open(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn close(&mut self) {
        self.current = None;
        self.scroll = 0;
    }

    fn key(&mut self, key: KeyCode, groups: &[Group]) -> Option<(char, char)> {
        match (self.current, key) {
            (None, KeyCode::Char(' ')) | (Some(' '), KeyCode::Esc) => {
                if self.is_open() {
                    self.close();
                } else {
                    self.current = Some(' ');
                }
            }
            (Some(_), KeyCode::Esc) => {
                self.current = Some(' ');
                self.scroll = 0;
            }
            (Some(_), KeyCode::Up) => self.scroll = self.scroll.saturating_sub(1),
            (Some(_), KeyCode::Down) => self.scroll = self.scroll.saturating_add(1),
            (Some(' '), KeyCode::Char(key)) if groups.iter().any(|group| group.0 == key) => {
                self.current = Some(key);
                self.scroll = 0;
            }
            (Some(family), KeyCode::Char(key))
                if groups.iter().any(|group| {
                    group.0 == family && group.2.iter().any(|entry| entry.0 == key)
                }) =>
            {
                self.close();
                return Some((family, key));
            }
            _ => {}
        }
        None
    }

    fn draw(&mut self, frame: &mut Frame, groups: &[Group]) {
        let Some(family) = self.current else { return };
        let selected = groups.iter().find(|group| group.0 == family);
        let screen = frame.area();
        if screen.width < 4 || screen.height < 3 {
            return;
        }
        let width = screen.width.min(100);
        let usable = usize::from(width - 2);
        let mut rows = Vec::new();
        let mut row = Line::default();
        let mut used = 0;
        let mut push = |key, label: &'static str| {
            let len = label.len() + 3;
            if used != 0 && used + 2 + len > usable {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if used != 0 {
                row.push_span("  ");
                used += 2;
            }
            row.push_span(Span::styled(
                format!(" {key} "),
                Style::new().add_modifier(Modifier::REVERSED),
            ));
            row.push_span(label);
            used += len;
        };
        if let Some((_, _, entries)) = selected {
            for &(key, label) in *entries {
                push(key, label);
            }
        } else {
            for &(key, label, _) in groups {
                push(key, label);
            }
        }
        if used != 0 {
            rows.push(row);
        }
        let shown = rows.len().max(1).min(usize::from(screen.height - 2));
        self.scroll = self.scroll.min(rows.len().saturating_sub(shown));
        let height = shown as u16 + 2;
        let area = Rect::new(
            screen.x + (screen.width - width) / 2,
            screen.bottom() - height,
            width,
            height,
        );
        let title = selected.map_or_else(
            || String::from(" Space · Commands "),
            |(key, label, _)| format!(" Space {key} · {label} "),
        );
        let back = if selected.is_some() {
            "Esc Back"
        } else {
            "Esc Close"
        };
        let footer = if rows.len() > shown {
            format!(" {back} · ↑/↓ Scroll ")
        } else {
            format!(" {back} ")
        };
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(rows)
                .scroll((self.scroll as u16, 0))
                .block(theme::bordered().title(title).title_bottom(footer)),
            area,
        );
    }
}

pub(super) fn draw_hints(frame: &mut Frame, footer: Rect, hints: &str) {
    frame.render_widget(Paragraph::new(hints).wrap(Wrap { trim: true }), footer);
}

impl App {
    fn binding_groups(&self) -> Vec<Group> {
        let mut groups = Vec::new();
        if let Some(view) = &self.hosted {
            groups.extend_from_slice(&view.binding_groups());
        } else if self.status.is_some() {
            if self.tab == Tab::Status
                && let Some(op) = &self.operation
                && op.allows(Recovery::Continue)
            {
                groups.push((
                    'x',
                    "Recover Git operation",
                    &RECOVERY[..if op.allows(Recovery::Skip) { 3 } else { 2 }],
                ));
            }
            if self.tab == Tab::Reviews {
                if let Some(view) = &self.reviews {
                    groups.extend_from_slice(&view.binding_groups());
                }
            } else {
                groups.extend_from_slice(match self.tab {
                    Tab::Status => STATUS,
                    Tab::Commits => COMMITS,
                    Tab::Branches => BRANCHES,
                    Tab::Stash => STASH,
                    Tab::Reviews => &[],
                });
            }
            groups.extend_from_slice(LOCAL);
        }
        groups.push(PROJECT);
        groups
    }

    pub(super) fn binding_key(&mut self, key: KeyCode) -> bool {
        if !self.menu.is_open() && key != KeyCode::Char(' ') {
            return false;
        }
        let ready = if let Some(view) = &self.hosted {
            view.bindings_ready()
        } else {
            self.pending.is_none()
                && matches!(self.mode, Mode::Status | Mode::Preview)
                && (self.tab != Tab::Reviews
                    || self
                        .reviews
                        .as_ref()
                        .is_none_or(hosted::Hosted::bindings_ready))
        };
        if !ready {
            let was_open = self.menu.is_open();
            self.menu.close();
            return was_open;
        }
        let groups = self.binding_groups();
        if let Some((family, key)) = self.menu.key(key, &groups) {
            self.run_binding(family, key);
        }
        true
    }

    pub(super) fn draw_binding_menu(&mut self, frame: &mut Frame) {
        if self.menu.is_open() {
            let groups = self.binding_groups();
            self.menu.draw(frame, &groups);
        }
    }

    fn run_binding(&mut self, family: char, key: char) {
        let command = match (family, key) {
            ('o', 'p') => "project",
            ('o', 'h') => "host",
            ('o', 'c') => "clone",
            ('o', 'i') => "init",
            ('f', 'f') => "fetch",
            ('F', 'f') => "pull --ff-only",
            ('F', 'm') => "pull --no-rebase",
            ('F', 'r') => "pull --rebase",
            ('P', 'p') if self.hosted.is_none() => "push",
            ('P', 'u') => "push --set-upstream",
            ('P', 'd') => "push --dry-run",
            ('Z', 'n') => "worktree",
            _ => "",
        };
        if !command.is_empty() {
            self.start_binding_command(command);
            return;
        }
        let hosted = if self.hosted.is_some() {
            self.hosted.as_mut()
        } else if self.tab == Tab::Reviews {
            self.reviews.as_mut()
        } else {
            None
        };
        if let Some(hosted) = hosted
            && hosted
                .binding_groups()
                .iter()
                .any(|group| group.0 == family)
        {
            let exit = hosted.binding(family, key);
            self.hosted_exit(exit);
            return;
        }
        match (family, key) {
            ('f', 'a' | 'p' | 'A') => self.fetch_binding(key != 'p', key != 'a'),
            ('x', key) => self.recover(match key {
                'c' => Recovery::Continue,
                'a' => Recovery::Abort,
                _ => Recovery::Skip,
            }),
            ('f', 'r') => self.fetch_remote_binding(),
            ('k', 'f') => {
                if self.entry().is_some_and(|(_, entry)| entry.worktree != '.') {
                    self.selected_action('d');
                } else {
                    self.problem = "Select a file with unstaged changes".into();
                }
            }
            ('c', 'c') => self.commit_staged(),
            ('b', 'b') if self.tab == Tab::Status => self.prompt(super::Prompt::Input {
                label: "Switch to branch · name",
                action: crate::worktree::Change::SwitchBranch,
            }),
            ('b', 'b' | 't') if self.tab == Tab::Branches => {
                if self
                    .browse
                    .branch_target()
                    .is_some_and(|branch| branch.remote == (key == 't'))
                {
                    self.binding_browse('o');
                } else {
                    self.problem = if key == 't' {
                        "Select a remote-tracking branch"
                    } else {
                        "Select a local branch"
                    }
                    .into();
                }
            }
            ('b', 'd') => self.binding_browse('d'),
            ('b', 'o') => {
                if let Some(oid) = self.browse.revision_target() {
                    self.confirm_binding(
                        format!("Check out commit {oid} as detached HEAD"),
                        false,
                        Box::new(move |root, _| crate::history::checkout_commit(root, &oid)),
                    );
                } else {
                    self.problem = "Select a revision first".into();
                }
            }
            ('A', 'p' | 'f' | 'h') => self.binding_browse(match key {
                'f' => 'a',
                'h' => 'A',
                _ => 'p',
            }),
            ('r', 'w' | 's' | 'e') => self.binding_browse(match key {
                'w' => 'R',
                's' => 'S',
                _ => 'E',
            }),
            ('N', 'n') if self.tab == Tab::Branches => self.binding_browse('n'),
            ('z', 'a' | 'p' | 'd') if self.tab == Tab::Stash => self.binding_browse(key),
            _ => {
                if !self.history_binding(family, key) && !self.repo_binding(family, key) {
                    self.status_binding(family, key);
                }
            }
        }
    }

    fn binding_browse(&mut self, key: char) {
        let Some(status) = &self.status else { return };
        match key {
            'E' if self.edit.is_some() => {
                self.problem = "Finish or cancel the active amendment first".into()
            }
            'E' if self.browse.edit_target().is_none() => {
                self.problem = "Select a commit from the current branch first".into()
            }
            'n' if self.browse.local_branch().is_none() => {
                self.problem = "Select a local branch first".into()
            }
            'E' | 'n' => {
                self.browse_key(KeyCode::Char(key));
            }
            _ => {
                if let Some(action) = self.browse.action(key, self.layout, &status.branch) {
                    self.prompt(super::Prompt::Browse(action));
                } else {
                    self.problem = "Action unavailable for this selection".into();
                }
            }
        }
    }
}
