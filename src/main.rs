mod app;
mod config;
#[path = "git/diff.rs"]
mod diff;
#[cfg(test)]
#[path = "git/tests.rs"]
mod git_tests;
#[path = "git/history.rs"]
mod history;
#[path = "git/index.rs"]
mod index;
#[path = "git/operation.rs"]
mod operation;
mod provider;
#[path = "git/rewrite.rs"]
mod rewrite;
#[path = "git/stash.rs"]
mod stash;
#[path = "git/status.rs"]
mod status;
#[path = "git/worktree.rs"]
mod worktree;

fn main() -> std::io::Result<()> {
    let mut terminal = ratatui::init();
    let result = app::run(&mut terminal);
    let restored = ratatui::try_restore();
    result.and(restored)
}
