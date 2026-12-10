use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use ratatui::{Terminal, backend::TestBackend};

use super::{App, KeyCode, KeyEvent, KeyModifiers};
use crate::config::Settings;

#[test]
fn first_load_creates_a_commented_config_without_a_toggle() {
    let fixture = Fixture::new();
    let path = fixture.root.join("config.toml");
    let previous = Settings::load(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("Toggle with prefix then T.\ntransparent = false"));
    assert!(text.contains("Toggle with prefix then t.\nstacked = false"));
    assert!(text.contains("prefix = \"ctrl-b\""));
    Settings {
        transparent: true,
        ..previous
    }
    .save(&path, previous)
    .unwrap();

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("Toggle with prefix then T.\ntransparent = true"));
    assert!(text.contains("Toggle with prefix then t.\nstacked = false"));
}

#[test]
fn saving_preferences_preserves_toml_comments_and_formatting() {
    let fixture = Fixture::new();
    let path = fixture.root.join("config.toml");
    let original = "\
# Personal settings
[layout]  # Diff panes
\"stacked\"  =  false  # Stack on narrow terminals

[appearance]
# Let the terminal supply the background.
transparent = false # Opt in

[keys]
prefix = 'Ctrl+A' # Use a different prefix

[other]
label = 'keep # literally'  # Leave unknown settings alone.

# End of file
";
    fs::write(&path, original).unwrap();
    let previous = Settings::load(&path).unwrap();
    let transparent = Settings {
        transparent: true,
        ..previous
    };
    transparent.save(&path, previous).unwrap();
    Settings {
        stacked: true,
        ..transparent
    }
    .save(&path, transparent)
    .unwrap();

    let expected = original
        .replace("\"stacked\"  =  false", "\"stacked\"  =  true")
        .replace("transparent = false", "transparent = true");
    assert_eq!(fs::read_to_string(path).unwrap(), expected);
}

#[test]
fn refuses_to_overwrite_an_invalid_settings_file() {
    let fixture = Fixture::new();
    let path = fixture.root.join("config.toml");
    let previous = Settings::default();
    let changed = Settings {
        transparent: true,
        ..previous
    };
    for invalid in [
        "[appearance\n",
        "[layout]\nstacked = \"yes\"\n",
        "[keys]\nprefix = 2\n",
        "[keys]\nprefix = \"ctrl-d\"\n",
        "[keys]\nprefix = \"ctrl-i\"\n",
    ] {
        fs::write(&path, invalid).unwrap();
        assert_eq!(
            Settings::load(&path).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            changed.save(&path, previous).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
}

#[test]
fn secondary_shortcuts_require_a_one_shot_prefix_in_tree_and_diff() {
    let fixture = Fixture::new();
    let mut app = App::new(&fixture.repo);
    let prefix = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
    let before = app.settings;
    let palette = app.theme.palette;
    let normal = app.bindings(150, palette).to_string();
    assert!(normal.contains("Ctrl+B More"));
    assert!(!normal.contains("Layout"));
    key(&mut app, KeyCode::Char('t'));
    assert!(app.settings == before);

    app.key(prefix);
    assert_eq!(app.bindings(150, palette).to_string(), normal);
    let popup = screen(&mut app);
    assert!(popup.contains("Which-Key · Ctrl+B") && popup.contains("Toggle transparency"));
    assert!(!app.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
    key(&mut app, KeyCode::Char('t'));
    assert!(!app.settings.stacked);

    app.key(prefix);
    key(&mut app, KeyCode::Char('t'));
    key(&mut app, KeyCode::Char('t'));
    assert!(app.settings.stacked);

    app.in_preview = true;
    app.key(prefix);
    key(&mut app, KeyCode::Esc);
    assert!(app.in_preview);
    key(&mut app, KeyCode::Char('T'));
    assert!(!app.settings.transparent);
    app.key(prefix);
    app.key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT));
    assert!(app.settings.transparent);
}

#[test]
fn configured_prefix_replaces_ctrl_b() {
    let fixture = Fixture::new();
    let path = fixture.root.join("config.toml");
    fs::write(&path, "[keys]\nprefix = 'Ctrl+A'\n").unwrap();
    let mut app = App::new(&fixture.repo);
    app.settings = Settings::load(&path).unwrap();
    let bindings = app.bindings(80, app.theme.palette).to_string();
    assert!(bindings.contains("Ctrl+A More"));
    app.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    key(&mut app, KeyCode::Char('t'));
    assert!(!app.settings.stacked);
    app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    key(&mut app, KeyCode::Char('t'));
    assert!(app.settings.stacked);
}

#[test]
fn searches_keybindings_by_action_and_configured_chord_without_running_them() {
    let fixture = Fixture::new();
    let mut app = App::new(&fixture.repo);
    app.settings.prefix = 'a';
    key(&mut app, KeyCode::Char('?'));
    assert!(!screen(&mut app).contains("Search keybindings"));
    app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    app.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT));
    assert!(screen(&mut app).contains("Search keybindings"));

    for ch in "dscd".chars() {
        key(&mut app, KeyCode::Char(ch));
    }
    assert!(screen(&mut app).contains("Discard changes"));
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Discard changes"));
    for _ in 0..4 {
        key(&mut app, KeyCode::Backspace);
    }
    app.paste("ctrl+a T");
    let matches = screen(&mut app);
    assert!(matches.contains("Ctrl+A T") && matches.contains("Toggle transparency"));
    assert!(!matches.contains("Discard changes"));
    key(&mut app, KeyCode::Esc);
    assert!(!screen(&mut app).contains("Toggle transparency"));
    assert!(!app.settings.transparent);
}

#[test]
fn left_folds_an_open_folder_and_moves_a_closed_folder_to_its_parent() {
    let fixture = Fixture::new();
    fixture.write("group/file.txt", "new\n");
    let mut app = App::new(&fixture.repo);

    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("file.txt"));
    key(&mut app, KeyCode::Left);
    assert!(!screen(&mut app).contains("file.txt"));
    key(&mut app, KeyCode::Left);
    assert!(app.rows[app.cursor].node == super::Node::Project);
}

#[test]
fn sync_bindings_refresh_branch_status_and_only_push_after_confirmation() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    let mut app = App::new(&fixture.repo);
    assert!(screen(&mut app).contains("main –"));

    let remote = fixture.root.join("remote.git");
    let peer = fixture.root.join("peer");
    fixture.git(&[
        "init",
        "--bare",
        "-q",
        "-b",
        "main",
        remote.to_str().unwrap(),
    ]);
    fixture.git(&["remote", "add", "shared", remote.to_str().unwrap()]);
    fixture.git(&["push", "-qu", "shared", "main"]);
    fixture.git(&["config", "status.aheadBehind", "false"]);
    fixture.git(&[
        "clone",
        "-q",
        remote.to_str().unwrap(),
        peer.to_str().unwrap(),
    ]);
    let peer_commit = || {
        git(
            &peer,
            &[
                "-c",
                "user.name=Sindri Regression",
                "-c",
                "user.email=sindri@example.invalid",
                "commit",
                "--no-gpg-sign",
                "--allow-empty",
                "-qm",
                "remote change",
            ],
        );
        git(&peer, &["push", "-q"]);
    };
    peer_commit();
    app.refresh();
    assert!(screen(&mut app).contains("main ↑0 ↓0"));
    let base = fixture.git(&["rev-parse", "HEAD"]);
    let fetch_head = fixture.repo.join(".git/FETCH_HEAD");
    fs::write(&fetch_head, format!("{}\t\tprevious fetch\n", base.trim())).unwrap();

    key(&mut app, KeyCode::Char('f'));
    assert!(screen(&mut app).contains("Append to FETCH_HEAD (-a)"));
    key(&mut app, KeyCode::Char('a'));
    await_sync(&mut app);
    assert!(screen(&mut app).contains("main ↑0 ↓1"));
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), base);
    assert!(
        fs::read_to_string(fetch_head)
            .unwrap()
            .contains("previous fetch\n")
    );

    app.in_preview = true;
    key(&mut app, KeyCode::Char('p'));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(
        fixture.git(&["rev-parse", "HEAD"]),
        git(&remote, &["rev-parse", "main"])
    );
    assert!(screen(&mut app).contains("main ↑0 ↓0"));

    fixture.git(&[
        "commit",
        "--allow-empty",
        "--no-gpg-sign",
        "-qm",
        "local change",
    ]);
    fixture.write("staged.txt", "staged\n");
    fixture.git(&["add", "staged.txt"]);
    fixture.write("untracked.txt", "untracked\n");
    app.refresh();
    assert!(screen(&mut app).contains("main +* ↑1 ↓0"));
    let local = fixture.git(&["rev-parse", "HEAD"]);
    let before = git(&remote, &["rev-parse", "main"]);

    app.key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT));
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Confirm push"));
    key(&mut app, KeyCode::Esc);
    assert_eq!(git(&remote, &["rev-parse", "main"]), before);
    app.key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT));
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(git(&remote, &["rev-parse", "main"]), local);
    assert!(screen(&mut app).contains("main +* ↑0 ↓0"));

    git(&peer, &["pull", "--ff-only", "-q"]);
    peer_commit();
    fixture.git(&["commit", "--no-gpg-sign", "-qm", "divergent local change"]);
    let before = fixture.git(&["rev-parse", "HEAD"]);
    key(&mut app, KeyCode::Char('p'));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    let rendered = screen(&mut app);
    assert!(rendered.contains("main * ↑1 ↓1") && rendered.contains("Pull failed"));
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), before);
    assert_eq!(
        fixture.git(&["status", "--porcelain"]),
        "?? untracked.txt\n"
    );

    key(&mut app, KeyCode::Char('p'));
    key(&mut app, KeyCode::Char('r'));
    await_sync(&mut app);
    assert!(screen(&mut app).contains("main * ↑1 ↓0"));
    assert_eq!(
        fixture.git(&["rev-parse", "HEAD^"]),
        git(&remote, &["rev-parse", "main"])
    );

    fixture.git(&["tag", "release-test"]);
    app.key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT));
    key(&mut app, KeyCode::Char('t'));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(git(&remote, &["tag", "--list"]), "release-test\n");

    prefix_force(&mut app);
    assert!(screen(&mut app).contains("Rewrite the upstream"));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    let published = fixture.git(&["rev-parse", "HEAD"]);
    assert_eq!(git(&remote, &["rev-parse", "main"]), published);

    key(&mut app, KeyCode::Char('c'));
    assert!(screen(&mut app).contains("Amend last commit"));
    key(&mut app, KeyCode::Char('a'));
    assert!(screen(&mut app).contains("divergent local change"));
    app.paste(" amended");
    key(&mut app, KeyCode::Enter);
    let amended = fixture.git(&["rev-parse", "HEAD"]);
    assert_ne!(published, amended);
    assert_eq!(
        fixture.git(&["log", "-1", "--format=%s"]),
        "divergent local change amended\n"
    );

    prefix_force(&mut app);
    key(&mut app, KeyCode::Esc);
    assert_eq!(git(&remote, &["rev-parse", "main"]), published);
    prefix_force(&mut app);
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(git(&remote, &["rev-parse", "main"]), amended);

    git(&peer, &["fetch", "-q"]);
    git(&peer, &["reset", "--hard", "origin/main"]);
    peer_commit();
    let advanced = git(&remote, &["rev-parse", "main"]);
    for fetch_first in [false, true] {
        if fetch_first {
            key(&mut app, KeyCode::Char('f'));
            key(&mut app, KeyCode::Enter);
            await_sync(&mut app);
        }
        prefix_force(&mut app);
        key(&mut app, KeyCode::Enter);
        await_sync(&mut app);
        assert!(screen(&mut app).contains("Push failed"));
        assert_eq!(git(&remote, &["rev-parse", "main"]), advanced);
    }
}

#[test]
fn commit_menu_requires_staging_unless_empty_is_selected_and_can_sign_off() {
    let fixture = Fixture::new();
    fixture.write("base", "base\n");
    fixture.commit_base();
    let mut app = App::new(&fixture.repo);
    let head = fixture.git(&["rev-parse", "HEAD"]);
    key(&mut app, KeyCode::Char('c'));
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("No staged changes to commit."));
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), head);

    key(&mut app, KeyCode::Char('c'));
    key(&mut app, KeyCode::Char('e'));
    app.paste("empty on purpose");
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        fixture.git(&["log", "-1", "--format=%s"]),
        "empty on purpose\n"
    );
    assert_eq!(fixture.git(&["diff", "HEAD^", "HEAD"]), "");

    fixture.write("base", "updated\n");
    fixture.git(&["add", "base"]);
    app.refresh();
    key(&mut app, KeyCode::Char('c'));
    key(&mut app, KeyCode::Char('s'));
    app.paste("signed off");
    key(&mut app, KeyCode::Enter);
    assert!(
        fixture
            .git(&["log", "-1", "--format=%B"])
            .contains("Signed-off-by: Sindri Regression <sindri@example.invalid>")
    );
    assert_eq!(fixture.git(&["show", "HEAD:base"]), "updated\n");
}

fn prefix_force(app: &mut App) {
    app.key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT));
    key(app, KeyCode::Char('f'));
}

fn await_sync(app: &mut App) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !app.finish_sync() {
        assert!(
            std::time::Instant::now() < deadline,
            "Git operation did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn screen(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    terminal.backend().to_string()
}

#[test]
fn stages_and_unstages_the_marked_folder_and_file_only() {
    let fixture = Fixture::new();
    fixture.write("group/deep/tracked.txt", "base\n");
    fixture.write("unrelated.txt", "base\n");
    fixture.commit_base();
    fixture.write("group/deep/tracked.txt", "updated\n");
    fixture.write("group/deep/:(glob)*", "literal filename\n");
    fixture.write("separate.txt", "also selected\n");
    fixture.write("unrelated.txt", "leave unstaged\n");
    let before = fixture.git(&["status", "--porcelain=v1", "-z"]);
    let mut app = App::new(&fixture.repo);

    // Mark the folded group and a separate file, then hover an unrelated file.
    for ch in ['j', 'v', 'j', 'v', 'j', ' '] {
        key(&mut app, KeyCode::Char(ch));
    }
    assert_eq!(
        fixture.git(&["diff", "--cached", "--name-only", "-z"]),
        "group/deep/:(glob)*\0group/deep/tracked.txt\0separate.txt\0"
    );

    key(&mut app, KeyCode::Char(' '));
    assert_eq!(fixture.git(&["status", "--porcelain=v1", "-z"]), before);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("group/deep/tracked.txt")).unwrap(),
        "updated\n"
    );
}

#[test]
fn stashes_selected_layers_and_untracked_files_without_other_staged_work() {
    let fixture = Fixture::new();
    fixture.write("group/deep/mixed.txt", "base\n");
    fixture.write("group/gone.txt", "delete me\n");
    fixture.write("outside.txt", "base\n");
    fixture.commit_base();
    fixture.write("outside.txt", "unrelated staged\n");
    fixture.write("group/deep/mixed.txt", "selected staged\n");
    fixture.git(&["add", "--", "outside.txt", "group/deep/mixed.txt"]);
    fixture.git(&["rm", "-q", "--", "group/gone.txt"]);
    fixture.write("group/deep/mixed.txt", "selected working\n");
    fixture.write("group/deep/new.txt", "new and untracked\n");
    let before = fixture.git(&["status", "--porcelain=v1"]);
    let mut app = App::new(&fixture.repo);

    key(&mut app, KeyCode::Char('j'));
    key(&mut app, KeyCode::Char('s'));
    assert_eq!(fixture.git(&["status", "--porcelain=v1"]), before);
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        fixture.git(&["status", "--porcelain=v1"]),
        "M  outside.txt\n"
    );
    assert_eq!(fixture.git(&["show", ":outside.txt"]), "unrelated staged\n");
    assert_eq!(
        fixture.git(&["diff", "--name-only", "-z", "HEAD", "stash@{0}^2"]),
        "group/deep/mixed.txt\0group/gone.txt\0"
    );

    let recovered = fixture.root.join("recovered");
    fixture.git(&[
        "worktree",
        "add",
        "--detach",
        "-q",
        recovered.to_str().unwrap(),
        "HEAD",
    ]);
    git(&recovered, &["stash", "apply", "--index", "-q"]);
    assert_eq!(
        git(&recovered, &["show", ":group/deep/mixed.txt"]),
        "selected staged\n"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("group/deep/mixed.txt")).unwrap(),
        "selected working\n"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("group/deep/new.txt")).unwrap(),
        "new and untracked\n"
    );
    assert_eq!(
        git(&recovered, &["status", "--porcelain=v1"]),
        "MM group/deep/mixed.txt\nD  group/gone.txt\n?? group/deep/new.txt\n"
    );
}

fn key(app: &mut App, code: KeyCode) {
    app.key(KeyEvent::new(code, KeyModifiers::NONE));
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&parent).unwrap();
        let root = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!("sindri-regression-{}-{id}", std::process::id()));
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
                Err(error) => panic!("creating fixture: {error}"),
            }
        };
        let fixture = Self {
            repo: root.join("project"),
            root,
        };
        fs::create_dir(&fixture.repo).unwrap();
        fixture.git(&["init", "-q", "-b", "main"]);
        fixture.git(&["config", "user.name", "Sindri Regression"]);
        fixture.git(&["config", "user.email", "sindri@example.invalid"]);
        fixture.git(&["config", "core.hooksPath", ".git/no-hooks"]);
        fixture
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.repo, args)
    }

    fn commit_base(&self) {
        self.git(&["add", "--", "."]);
        self.git(&["commit", "--no-gpg-sign", "-qm", "base"]);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
