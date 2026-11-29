mod app;
mod config;
mod provider;
#[path = "git/rewrite.rs"]
mod rewrite;
#[path = "git/diff.rs"]
mod diff;
#[path = "git/index.rs"]
mod index;
#[path = "git/status.rs"]
mod status;
#[path = "git/worktree.rs"]
mod worktree;
#[path = "git/history.rs"]
mod history;
#[path = "git/stash.rs"]
mod stash;
#[cfg(test)]
#[path = "git/tests.rs"]
mod git_tests;

fn main() -> std::io::Result<()> {
    let mut terminal = ratatui::init();
    let result = app::run(&mut terminal);
    let restored = ratatui::try_restore();
    result.and(restored)
}
