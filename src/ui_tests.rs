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
fn keymap_file_remaps_commands_and_help_without_changing_text_input() {
    let fixture = Fixture::new();
    let path = fixture.root.join("keymap.toml");
    fs::write(&path, "\
prefix = 'Ctrl+A'
[direct]
'/' = ['F6', 'Ctrl+F']
'q' = 'p'
[after_prefix]
'T' = 'F8'
'?' = 'F9'
").unwrap();
    let mut app = App::new(&fixture.repo);
    app.keymap = super::Keymap::load(&path, app.settings.prefix).unwrap();

    key(&mut app, KeyCode::Char('/'));
    assert!(app.dialog.is_none());
    key(&mut app, KeyCode::F(6));
    assert!(matches!(app.dialog, Some(super::Dialog::PanelSearch(_))));
    key(&mut app, KeyCode::Char('/'));
    assert!(screen(&mut app).contains("/▏"));
    key(&mut app, KeyCode::Esc);
    app.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(matches!(app.dialog, Some(super::Dialog::PanelSearch(_))));
    key(&mut app, KeyCode::Esc);

    let open_prefix = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
    app.key(open_prefix);
    let popup = screen(&mut app);
    assert!(popup.contains("Which-Key · Ctrl+A"));
    assert!(popup.contains("F8  Toggle transparency"));
    key(&mut app, KeyCode::Char('T'));
    assert!(!app.settings.transparent);
    app.key(open_prefix);
    key(&mut app, KeyCode::F(8));
    assert!(app.settings.transparent);

    app.key(open_prefix);
    key(&mut app, KeyCode::F(9));
    app.paste("ctrl+a f8");
    assert!(screen(&mut app).contains("Ctrl+A F8  ·  Toggle transparency"));
    key(&mut app, KeyCode::Esc);

    app.key(open_prefix);
    key(&mut app, KeyCode::F(9));
    app.paste("fuzzy-find");
    assert!(screen(&mut app).contains("F6 / Ctrl+F  ·  Fuzzy-find"));
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('q'));
    assert!(app.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)));
    assert!(app.dialog.is_none());
}

#[test]
fn keymap_rejects_duplicate_physical_keys_and_the_active_prefix() {
    let fixture = Fixture::new();
    let path = fixture.root.join("keymap.toml");
    for (text, diagnostic) in [
        ("[direct]\n'j' = 'J'\n'k' = 'Shift+J'\n", "assigned more than once"),
        ("prefix = 'Ctrl+A'\n[direct]\n'j' = 'Ctrl+A'\n", "reserved for the prefix"),
        ("[after_prefix]\n'b' = 'F5'\n", "no shortcut"),
    ] {
        fs::write(&path, text).unwrap();
        let error = super::Keymap::load(&path, 'b').err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains(diagnostic));
    }
}

fn find(app: &mut App, query: &str) {
    key(app, KeyCode::Char('/'));
    app.paste(query);
}

#[test]
fn panel_search_moves_the_changes_cursor_without_opening_or_staging() {
    let fixture = Fixture::new();
    let original = (1..=30).map(|n| format!("line {n}\n")).collect::<String>();
    fixture.write("earlier.txt", "earlier\n");
    fixture.write("target-file.txt", &original);
    fixture.commit_base();
    fixture.write("earlier.txt", "uncommitted\n");
    fixture.write(
        "target-file.txt",
        &original
            .replace("line 1\n", "first edit\n")
            .replace("line 30\n", "searchable final edit\n"),
    );
    let mut app = App::new(&fixture.repo);

    find(&mut app, "TgFl");
    assert!(screen(&mut app).contains("› target-file.txt"));
    assert!(matches!(app.rows[app.cursor].node, super::Node::Project));
    key(&mut app, KeyCode::Enter);
    assert!(
        matches!(&app.rows[app.cursor].node, super::Node::File(path) if path == Path::new("target-file.txt"))
    );

    find(&mut app, "earlier");
    key(&mut app, KeyCode::Esc);
    assert!(
        matches!(&app.rows[app.cursor].node, super::Node::File(path) if path == Path::new("target-file.txt"))
    );
    key(&mut app, KeyCode::Tab);
    assert!(app.in_preview);
    find(&mut app, "srchble fnl");
    assert!(screen(&mut app).contains("› searchable final edit"));
    key(&mut app, KeyCode::Enter);
    assert!(app.in_preview && app.hunk == 1);
    assert!(app.dialog.is_none());
    assert_eq!(fixture.git(&["diff", "--cached", "--name-only"]), "");

    find(&mut app, "earlier");
    assert!(screen(&mut app).contains("No matches"));
    key(&mut app, KeyCode::Enter);
    assert!(app.in_preview && app.hunk == 1 && app.dialog.is_some());
}

#[test]
fn panel_search_jumps_within_branches_graph_details_and_picks() {
    let fixture = Fixture::new();
    fixture.write("base", "original text\n");
    fixture.commit("navigation root");
    let oid = fixture.git(&["rev-parse", "HEAD"]).trim().to_owned();
    fixture.git(&["branch", "topic/alpha"]);
    fixture.git(&["branch", "topic/alpine"]);
    fixture.write("base", "updated text\n");
    fixture.commit("second revision");
    let checkout = fixture.git(&["branch", "--show-current"]);
    let mut app = App::new(&fixture.repo);
    key(&mut app, KeyCode::Char('2'));

    find(&mut app, "tpa");
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    let history = app.history.as_ref().unwrap();
    assert_eq!(history.branches[history.cursor].name, "topic/alpine");
    assert!(!history.graph_focused);
    assert_eq!(fixture.git(&["branch", "--show-current"]), checkout);
    key(&mut app, KeyCode::Enter);

    find(&mut app, "nvg rt");
    assert!(screen(&mut app).contains("› navigation root"));
    key(&mut app, KeyCode::Enter);
    app.key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        super::KeyEventKind::Repeat,
    ));
    let history = app.history.as_ref().unwrap();
    assert_eq!(
        history.graph[history.active_commit().unwrap()]
            .oid
            .as_deref(),
        Some(oid.as_str())
    );
    assert!(history.details.is_none());
    assert!(app.picks.entries.is_empty());

    key(&mut app, KeyCode::Enter); // A fresh Enter still opens details.
    find(&mut app, "orignl txt");
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("original text"));
    assert!(app.history.as_ref().unwrap().details.is_some());
    key(&mut app, KeyCode::Esc);
    app.add_pick("1".repeat(40), None, "First pick".into());
    app.add_pick(oid, None, "Navigation root".into());
    key(&mut app, KeyCode::Tab);
    find(&mut app, "nvg rt");
    key(&mut app, KeyCode::Enter);
    assert!(app.history.as_ref().unwrap().picks_focused);
    assert_eq!(
        app.picks.entries[app.picks.cursor].subject,
        "Navigation root"
    );
    assert!(app.picks.pending.is_none() && app.picks.entries.len() == 2);
}

#[test]
fn panel_search_is_available_in_hosted_tabs() {
    let fixture = Fixture::new();
    let mut app = App::new(&fixture.repo);
    key(&mut app, KeyCode::Char('0'));
    find(&mut app, "lcl chkt");
    assert!(screen(&mut app).contains("› Local checkout"));
    key(&mut app, KeyCode::Enter);
    assert!(app.in_projects && app.dialog.is_none());
    key(&mut app, KeyCode::Tab);
    find(&mut app, "lcl chkt");
    assert!(screen(&mut app).contains("No matches"));
    key(&mut app, KeyCode::Esc);

    for (tab, panel) in [('3', "Review servers"), ('4', "Pipelines")] {
        key(&mut app, KeyCode::Char(tab));
        find(&mut app, "qq");
        let rendered = screen(&mut app);
        assert!(
            rendered.contains(&format!("{panel} / qq")) && rendered.contains("No matches"),
            "{rendered}"
        );
        key(&mut app, KeyCode::Esc);
    }
}

#[test]
fn pipeline_tab_can_open_and_return_to_other_tabs_without_a_workspace() {
    let fixture = Fixture::new();
    let mut app = App::new(&fixture.root.join("missing"));
    key(&mut app, KeyCode::Char('4'));
    assert!(screen(&mut app).contains("Open a hosted repository"));
    key(&mut app, KeyCode::Char('?'));
    app.paste("job artifact");
    assert!(screen(&mut app).contains("Download the selected job artifact"));
    key(&mut app, KeyCode::Esc);

    key(&mut app, KeyCode::Char('2'));
    assert!(app.history.is_some());
    key(&mut app, KeyCode::Char('4'));
    assert!(screen(&mut app).contains("Open a hosted repository"));
    key(&mut app, KeyCode::Char('1'));
    assert!(!screen(&mut app).contains("Open a hosted repository"));

    key(&mut app, KeyCode::Char('5'));
    find(&mut app, "qq");
    let rendered = screen(&mut app);
    assert!(rendered.contains("Settings / qq") && rendered.contains("No matches"));
}

#[test]
fn remote_project_switches_forge_tabs_without_exposing_the_local_checkout() {
    let local = Fixture::new();
    local.write("local-only.txt", "uncommitted work");
    let remote = Fixture::new();
    remote.git(&[
        "remote",
        "add",
        "origin",
        "https://github.example/team/widget",
    ]);
    remote.git(&["config", "omagit.reviewProvider", "github"]);
    let mut app = App::new(&local.repo);

    key(&mut app, KeyCode::Char('0'));
    app.select_project(super::ProjectChoice::Remote(
        super::Project::discover(&remote.repo).unwrap(),
    ));
    let projects = screen(&mut app);
    assert!(projects.contains("github.example/team/widget"));
    assert!(projects.contains("0 Projects (1)"));
    assert!(!projects.contains("1 Changes ("));
    assert!(projects.contains("3 PRs") && projects.contains("4 Actions"));

    key(&mut app, KeyCode::Char('3'));
    assert!(screen(&mut app).contains("github.example/team/widget"));
    key(&mut app, KeyCode::Char('1'));
    let reviews = screen(&mut app);
    assert!(reviews.contains("github.example/team/widget"));
    assert!(reviews.contains("This tab needs a local checkout"));
    assert!(!reviews.contains("local-only.txt"));

    key(&mut app, KeyCode::Char('2'));
    let branches = screen(&mut app);
    assert!(branches.contains("Remote branches"));
    assert!(branches.contains("github.example/team/widget"));
    assert!(!branches.contains("This tab needs a local checkout"));
    assert!(!branches.contains("Commit graph"));
    app.remote_branches = super::RemoteBranches::fixture();
    assert!(screen(&mut app).contains("2 Branches (2)"));
    find(&mut app, "rls/nxt");
    assert!(screen(&mut app).contains("› release/next"));
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("│release/next"));
    assert!(app.showing_remote_branches() && app.dialog.is_none());
    key(&mut app, KeyCode::Char('4'));
    let actions = screen(&mut app);
    assert!(actions.contains("Workflow runs") && actions.contains("github.example/team/widget"));
    assert!(!actions.contains("5 Settings"));
    key(&mut app, KeyCode::Char('5'));
    assert!(screen(&mut app).contains("Workflow runs"));

    remote.git(&[
        "remote",
        "set-url",
        "origin",
        "https://gitlab.example/team/subgroup/other",
    ]);
    remote.git(&["config", "omagit.reviewProvider", "gitlab"]);
    key(&mut app, KeyCode::Char('0'));
    app.select_project(super::ProjectChoice::Remote(
        super::Project::discover(&remote.repo).unwrap(),
    ));
    key(&mut app, KeyCode::Char('3'));
    let reviews = screen(&mut app);
    assert!(reviews.contains("3 MRs") && reviews.contains("4 Pipelines"));
    assert!(reviews.contains("5 Settings"));
    assert!(reviews.contains("gitlab.example/team/subgroup/other"));
    assert!(!reviews.contains("github.example/team/widget"));
    key(&mut app, KeyCode::Char('R'));
    assert!(screen(&mut app).contains("gitlab.example/team/subgroup/other"));

    key(&mut app, KeyCode::Char('0'));
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Char('1'));
    let changes = screen(&mut app);
    assert!(changes.contains("local-only.txt"));
    assert!(changes.contains("1 Changes (1)") && changes.contains("2 Branches (0)"));
    assert_eq!(
        fs::read_to_string(local.repo.join("local-only.txt")).unwrap(),
        "uncommitted work"
    );
}

#[test]
fn changes_puts_the_checkout_at_the_top_without_a_host_or_local_row() {
    let fixture = Fixture::new();
    fixture.git(&["remote", "add", "origin", "https://example.invalid/project"]);
    let mut app = App::new(&fixture.repo);
    let view = screen(&mut app);
    assert!(view.contains("│›   project"));
    assert!(!view.contains("Local") && !view.contains("example.invalid"));
}

#[test]
fn changes_shows_clean_submodules_and_nested_checkouts_with_a_git_icon() {
    let fixture = Fixture::new();
    let child = Fixture::new();
    child.write("child.txt", "base\n");
    child.commit_base();
    fixture.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        child.repo.to_str().unwrap(),
        "child-module",
    ]);
    fixture.commit_base();
    fixture.git(&[
        "clone",
        "-q",
        child.repo.to_str().unwrap(),
        "child-checkout",
    ]);
    fixture.write("child-checkout/nested.txt", "untracked\n");
    let mut app = App::new(&fixture.repo);
    app.sync_preview();
    let view = screen(&mut app);
    assert!(view.contains("  child-module"));
    assert!(view.contains(" ? child-checkout"));
    assert!(!view.contains("nested.txt"));
    assert!(app.message.is_empty(), "{}", app.message);

    key(&mut app, KeyCode::Left);
    let folded = screen(&mut app);
    assert!(!folded.contains("child-module") && !folded.contains("child-checkout"));
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("  child-module"));
}

#[test]
fn arrows_unfold_folders_enter_children_and_move_back_to_the_parent() {
    let fixture = Fixture::new();
    fixture.write("group/file.txt", "new\n");
    let mut app = App::new(&fixture.repo);

    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Right);
    let view = screen(&mut app);
    assert!(view.contains("  group"));
    assert!(view.contains(" ? file.txt"));
    key(&mut app, KeyCode::Right);
    assert!(app.rows[app.cursor].node == super::Node::File("group/file.txt".into()));
    key(&mut app, KeyCode::Left);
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
                "user.name=Omagit Regression",
                "-c",
                "user.email=omagit@example.invalid",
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
            .contains("Signed-off-by: Omagit Regression <omagit@example.invalid>")
    );
    assert_eq!(fixture.git(&["show", "HEAD:base"]), "updated\n");
}

#[test]
fn branches_tab_previews_merge_and_remote_history_without_switching() {
    let fixture = Fixture::new();
    fixture.git(&["commit", "--no-gpg-sign", "--allow-empty", "-qm", "base"]);
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.git(&[
        "commit",
        "--no-gpg-sign",
        "--allow-empty",
        "--date=2020-02-03T04:05:06+00:00",
        "-qm",
        "topic \x1b[31m",
    ]);
    fixture.git(&["update-ref", "refs/remotes/origin/topic", "HEAD"]);
    fixture.git(&["switch", "-q", "main"]);
    fixture.git(&[
        "merge",
        "--no-ff",
        "--no-gpg-sign",
        "-qm",
        "merge topic",
        "topic",
    ]);
    let mut app = App::new(&fixture.repo);
    let changes = screen(&mut app);
    assert!(changes.contains("1 Changes (0)") && changes.contains("2 Branches (3)"));
    key(&mut app, KeyCode::Char('2'));
    app.sync_preview();
    let mut colored = Terminal::new(TestBackend::new(80, 24)).unwrap();
    colored.draw(|frame| app.draw(frame)).unwrap();
    let main = colored.backend().to_string();
    assert!(main.contains("* main") && main.contains("Commit graph"));
    assert!(main.contains("merge topic") && main.contains("|\\"));
    assert!(main.contains("origin/topic"));
    let buffer = colored.backend().buffer();
    for color in [ratatui::style::Color::Red, ratatui::style::Color::Green] {
        assert!(
            buffer
                .content
                .iter()
                .any(|cell| { matches!(cell.symbol(), "|" | "/" | "\\") && cell.fg == color }),
            "missing {color:?} graph lane"
        );
    }
    let mut short = Terminal::new(TestBackend::new(80, 4)).unwrap();
    short.draw(|frame| app.draw(frame)).unwrap();
    assert!(short.backend().to_string().contains("merge topic"));
    key(&mut app, KeyCode::PageDown);
    short.draw(|frame| app.draw(frame)).unwrap();
    assert!(!short.backend().to_string().contains("merge topic"));
    key(&mut app, KeyCode::PageUp);
    short.draw(|frame| app.draw(frame)).unwrap();
    assert!(short.backend().to_string().contains("merge topic"));
    for _ in 0..2 {
        key(&mut app, KeyCode::Down);
    }
    app.sync_preview();
    let mut wide = Terminal::new(TestBackend::new(120, 24)).unwrap();
    wide.draw(|frame| app.draw(frame)).unwrap();
    let remote = wide.backend().to_string();
    assert!(remote.contains(r"topic \u{1b}[31m"), "{remote}");
    assert!(
        remote.contains("2020-02-03 · Omagit Regression"),
        "{remote}"
    );
    assert!(!remote.contains("merge topic"));
    short.draw(|frame| app.draw(frame)).unwrap();
    assert!(!short.backend().to_string().contains("2020-02-03"));
    key(&mut app, KeyCode::PageDown);
    short.draw(|frame| app.draw(frame)).unwrap();
    assert!(short.backend().to_string().contains("2020-02-03"));
    key(&mut app, KeyCode::Char(' '));
    key(&mut app, KeyCode::Char('1'));
    app.sync_preview();
    let changes = screen(&mut app);
    assert!(!changes.contains("Commit graph"));
    assert!(changes.contains("2 Branches (3)"));
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
}

#[test]
fn branches_tab_opens_selected_commit_details_and_returns_to_graph() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "original content\n");
    fixture.commit_base();
    let base = fixture.git(&["rev-parse", "HEAD"]);
    fixture.write("base.txt", "updated content\n");
    fixture.write("second\nfile.txt", "new tracked file\n");
    fixture.git(&["add", "--", "base.txt", "second\nfile.txt"]);
    fixture.git(&[
        "commit",
        "--no-gpg-sign",
        "-qm",
        "latest",
        "-m",
        "Full commit message body",
    ]);
    let mut app = App::new(&fixture.repo);
    app.settings.stacked = false;
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Enter);
    app.sync_preview();
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let graph = terminal.backend().to_string();
    assert!(graph.contains("Commit graph") && !graph.contains("Commit details"));
    assert!(!graph.contains('›'));
    let highlight = ratatui::style::Modifier::BOLD;
    assert!(
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .any(|cell| { cell.symbol() == "*" && cell.modifier.contains(highlight) })
    );
    key(&mut app, KeyCode::Enter);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let latest = terminal.backend().to_string();
    assert!(latest.contains("Commit details") && latest.contains("Full commit message body"));
    assert!(
        latest.contains("updated content") && latest.contains("Author:"),
        "{latest}"
    );
    assert!(latest.contains(r"second\nfile.txt"));
    assert!(
        latest
            .lines()
            .any(|line| line.contains("Before") && line.contains("After"))
    );
    for (symbol, color) in [("-", app.theme.palette.red), ("+", app.theme.palette.green)] {
        assert!(
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| { cell.symbol() == symbol && cell.fg == color })
        );
    }
    app.settings.stacked = true;
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let stacked = terminal.backend().to_string();
    let before = stacked
        .lines()
        .position(|line| line.contains("Before"))
        .unwrap();
    let after = stacked
        .lines()
        .position(|line| line.contains("After"))
        .unwrap();
    assert!(after > before);
    key(&mut app, KeyCode::Esc);
    assert!(screen(&mut app).contains("Commit graph"));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let initial = terminal.backend().to_string();
    assert!(initial.contains(base.trim()) && initial.contains("original content"));
    assert!(!initial.contains("Full commit message body"));
    assert_eq!(fixture.git(&["status", "--porcelain"]), "");
}

fn focus_commit_preview(app: &mut App, branch_row: usize) {
    key(app, KeyCode::Char('1'));
    key(app, KeyCode::Char('2'));
    for _ in 0..branch_row {
        key(app, KeyCode::Down);
    }
    key(app, KeyCode::Enter);
    app.sync_preview();
    assert!(screen(app).contains("Commit graph"));
}

#[test]
fn branches_tab_commit_creates_branch_and_tags_without_switching() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    let base = fixture.git(&["rev-parse", "HEAD"]);
    fixture.write("later.txt", "later\n");
    fixture.commit_base();
    let tip = fixture.git(&["rev-parse", "HEAD"]);
    let mut app = App::new(&fixture.repo);
    focus_commit_preview(&mut app, 0);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char('n'));
    app.paste("from-preview");
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["rev-parse", "refs/heads/from-preview"]), base);

    focus_commit_preview(&mut app, 0);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char('t'));
    key(&mut app, KeyCode::Enter);
    app.paste("light");
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["rev-parse", "refs/tags/light"]), base);

    focus_commit_preview(&mut app, 0);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char('t'));
    key(&mut app, KeyCode::Char('a'));
    app.paste("note");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Char('A'));
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    key(&mut app, KeyCode::Char('B'));
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["cat-file", "-t", "refs/tags/note"]), "tag\n");
    assert_eq!(fixture.git(&["rev-parse", "refs/tags/note^{commit}"]), base);
    let tag = fixture.git(&["cat-file", "tag", "refs/tags/note"]);
    assert_eq!(tag.split_once("\n\n").unwrap().1, "A\nB\n");
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), tip);

    focus_commit_preview(&mut app, 0);
    let graph = screen(&mut app);
    assert!(
        graph.contains("tag: light") && graph.contains("tag: note"),
        "{graph}"
    );
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    let details = screen(&mut app);
    assert!(details.contains("Commit details"), "{details}");
    assert!(
        details.lines().any(|line| {
            line.contains("Tags:") && line.contains("light") && line.contains("note")
        }),
        "{details}"
    );
}

#[test]
fn branches_tab_commit_deletes_only_the_selected_local_tag_after_confirmation() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    fixture.git(&["tag", "--no-sign", "keep"]);
    fixture.write("later.txt", "later\n");
    fixture.commit_base();
    fixture.git(&["tag", "--no-sign", "remove"]);
    let tip = fixture.git(&["rev-parse", "HEAD"]);
    let mut app = App::new(&fixture.repo);
    focus_commit_preview(&mut app, 0);

    key(&mut app, KeyCode::Char('d'));
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["tag", "--list"]), "keep\nremove\n");
    key(&mut app, KeyCode::Esc);
    assert_eq!(fixture.git(&["tag", "--list"]), "keep\nremove\n");

    key(&mut app, KeyCode::Char('d'));
    key(&mut app, KeyCode::Enter);
    screen(&mut app);
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["tag", "--list"]), "keep\n");
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), tip);
}

#[test]
fn branches_tab_commit_checks_out_the_selected_commit_detached() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    let base = fixture.git(&["rev-parse", "HEAD"]);
    fixture.write("later.txt", "later\n");
    fixture.commit_base();
    let tip = fixture.git(&["rev-parse", "HEAD"]);
    let mut app = App::new(&fixture.repo);
    focus_commit_preview(&mut app, 0);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char('s'));
    key(&mut app, KeyCode::Enter);
    assert!(app.sync.is_none(), "an unseen checkout confirmation ran");
    let confirmation = screen(&mut app);
    assert!(confirmation.contains("refs/heads/main"), "{confirmation}");
    assert!(confirmation.contains(&base[..12]), "{confirmation}");
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), tip);
    fixture.git(&["switch", "-qc", "same-tip"]);
    key(&mut app, KeyCode::Enter);
    assert!(app.sync.is_none());
    assert!(app.message.contains("HEAD changed"));
    assert_eq!(fixture.git(&["branch", "--show-current"]), "same-tip\n");
    fixture.git(&["switch", "-q", "main"]);
    key(&mut app, KeyCode::Char('s'));
    screen(&mut app);
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(fixture.git(&["branch", "--show-current"]), "");
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), base);
    assert_eq!(fixture.git(&["rev-parse", "refs/heads/main"]), tip);
    assert!(!fixture.repo.join("later.txt").exists());
}

#[test]
fn branches_tab_commit_cherry_picks_and_reverts_from_another_branch() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.write("topic.txt", "from topic\n");
    fixture.commit_base();
    let topic = fixture.git(&["rev-parse", "HEAD"]);
    fixture.git(&["switch", "-q", "main"]);
    fixture.write("main.txt", "keep me\n");
    fixture.commit_base();
    let main = fixture.git(&["rev-parse", "HEAD"]);
    let mut app = App::new(&fixture.repo);

    focus_commit_preview(&mut app, 1);
    key(&mut app, KeyCode::Char('C'));
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), main);
    screen(&mut app);
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(app.message, "Cherry-pick complete");
    assert_eq!(fixture.git(&["show", "HEAD:topic.txt"]), "from topic\n");
    assert_eq!(fixture.git(&["rev-parse", "HEAD^"]), main);

    focus_commit_preview(&mut app, 1);
    key(&mut app, KeyCode::Char('v'));
    screen(&mut app);
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(app.message, "Revert complete");
    assert!(!fixture.repo.join("topic.txt").exists());
    assert_eq!(fixture.git(&["show", "HEAD:main.txt"]), "keep me\n");
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
    assert_eq!(fixture.git(&["rev-parse", "refs/heads/topic"]), topic);
}

#[test]
fn branches_tab_commit_recovers_conflicts_with_confirmed_continue_or_abort() {
    for abort in [false, true] {
        let fixture = Fixture::new();
        fixture.git(&["config", "core.editor", "true"]);
        fixture.write("shared.txt", "base\n");
        fixture.commit_base();
        fixture.git(&["switch", "-qc", "topic"]);
        fixture.write("shared.txt", "incoming\n");
        fixture.commit_base();
        let topic = fixture.git(&["rev-parse", "HEAD"]);
        fixture.git(&["switch", "-q", "main"]);
        fixture.write("shared.txt", "current\n");
        fixture.commit_base();
        let main = fixture.git(&["rev-parse", "HEAD"]);
        let mut app = App::new(&fixture.repo);
        focus_commit_preview(&mut app, 1);
        key(&mut app, KeyCode::Char('C'));
        screen(&mut app);
        key(&mut app, KeyCode::Enter);
        await_sync(&mut app);
        assert_eq!(fixture.git(&["rev-parse", "CHERRY_PICK_HEAD"]), topic);
        assert_eq!(fixture.git(&["status", "--porcelain"]), "UU shared.txt\n");

        if !abort {
            fixture.write("shared.txt", "resolved\n");
            fixture.git(&["add", "shared.txt"]);
        }
        focus_commit_preview(&mut app, 0);
        key(&mut app, KeyCode::Char('a'));
        key(
            &mut app,
            if abort {
                KeyCode::Char('a')
            } else {
                KeyCode::Enter
            },
        );
        assert_eq!(fixture.git(&["rev-parse", "CHERRY_PICK_HEAD"]), topic);
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), main);
        screen(&mut app);
        key(&mut app, KeyCode::Enter);
        await_sync(&mut app);
        assert!(!fixture.repo.join(".git/CHERRY_PICK_HEAD").exists());
        assert_eq!(fixture.git(&["status", "--porcelain"]), "");
        if abort {
            assert_eq!(fixture.git(&["rev-parse", "HEAD"]), main);
            assert_eq!(
                fs::read_to_string(fixture.repo.join("shared.txt")).unwrap(),
                "current\n"
            );
        } else {
            assert_eq!(fixture.git(&["rev-parse", "HEAD^"]), main);
            assert_eq!(fixture.git(&["show", "HEAD:shared.txt"]), "resolved\n");
        }
    }
}

#[test]
fn branches_tab_commit_uses_the_explicit_second_merge_parent_for_replay() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.write("left.txt", "left\n");
    fixture.commit_base();
    fixture.git(&["switch", "-qc", "side", "main"]);
    fixture.write("right.txt", "right\n");
    fixture.commit_base();
    fixture.git(&["switch", "-q", "topic"]);
    fixture.git(&[
        "merge",
        "--no-ff",
        "--no-gpg-sign",
        "-qm",
        "merge side",
        "side",
    ]);
    fixture.git(&["switch", "-q", "main"]);
    let mut app = App::new(&fixture.repo);

    for (action, expected) in [('C', true), ('v', false)] {
        let before = fixture.git(&["rev-parse", "HEAD"]);
        focus_commit_preview(&mut app, 2);
        key(&mut app, KeyCode::Char(action));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), before);
        screen(&mut app);
        key(&mut app, KeyCode::Enter);
        await_sync(&mut app);
        assert_eq!(fixture.git(&["rev-parse", "HEAD^"]), before);
        assert_eq!(fixture.repo.join("left.txt").exists(), expected);
        assert!(!fixture.repo.join("right.txt").exists());
        assert_eq!(fixture.git(&["status", "--porcelain"]), "");
    }

    let before = fixture.git(&["rev-parse", "HEAD"]);
    focus_commit_preview(&mut app, 2);
    key(&mut app, KeyCode::Char('c'));
    screen(&mut app);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert_eq!(picks_count(&mut app), 1);
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), before);

    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Up);
    key(&mut app, KeyCode::Up);
    paste_picks(&mut app);
    assert!(screen(&mut app).contains("main"));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(fixture.git(&["rev-parse", "HEAD^"]), before);
    assert_eq!(fixture.git(&["show", "HEAD:left.txt"]), "left\n");
    assert!(!fixture.repo.join("right.txt").exists());
    assert_eq!(picks_count(&mut app), 0);
}

#[test]
fn branches_tab_edits_the_queue_and_pastes_in_order_into_another_branch() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    let main = fixture.git(&["rev-parse", "HEAD"]);
    fixture.git(&["branch", "target"]);
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.write("series.txt", "first\n");
    fixture.commit("first pick");
    fixture.write("series.txt", "second\n");
    fixture.commit("second pick");
    fixture.write("discarded.txt", "do not paste\n");
    fixture.commit("discarded pick");
    let topic = fixture.git(&["rev-parse", "HEAD"]);
    fixture.git(&["switch", "-q", "main"]);

    let mut app = App::new(&fixture.repo);
    focus_commit_preview(&mut app, 2);
    assert_eq!(picks_count(&mut app), 0);
    assert!(!app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    assert_eq!(picks_count(&mut app), 1);
    key(&mut app, KeyCode::Char('y'));
    assert_eq!(picks_count(&mut app), 0);
    key(&mut app, KeyCode::Char('c'));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Commit details"));
    key(&mut app, KeyCode::Char('c'));
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Up);
    key(&mut app, KeyCode::Char('c'));
    assert_eq!(picks_count(&mut app), 3);

    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Char('k'));
    key(&mut app, KeyCode::Char('k'));
    key(&mut app, KeyCode::Delete);
    assert_eq!(picks_count(&mut app), 2);
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]), main);
    assert_eq!(fixture.git(&["status", "--porcelain"]), "");

    key(&mut app, KeyCode::Char('1'));
    assert!(!screen(&mut app).contains("Picks"));
    focus_commit_preview(&mut app, 2);
    assert_eq!(picks_count(&mut app), 2);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Up);

    let branches = screen(&mut app);
    paste_picks(&mut app);
    let confirm = screen(&mut app);
    assert_ne!(confirm, branches);
    assert!(confirm.contains("target"), "{confirm}");
    key(&mut app, KeyCode::Esc);
    assert_eq!(picks_count(&mut app), 2);
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
    assert_eq!(fixture.git(&["rev-parse", "target"]), main);

    paste_picks(&mut app);
    screen(&mut app);
    fixture.git(&["update-ref", "refs/heads/target", topic.trim(), main.trim()]);
    key(&mut app, KeyCode::Enter);
    assert!(app.sync.is_none());
    assert!(app.message.contains("destination branch changed"));
    assert_eq!(picks_count(&mut app), 2);
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
    fixture.git(&["update-ref", "refs/heads/target", main.trim(), topic.trim()]);
    app.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    key(&mut app, KeyCode::Char('p'));
    assert!(screen(&mut app).contains("Fast-forward only"));
    key(&mut app, KeyCode::Esc);

    key(&mut app, KeyCode::Char('p'));
    assert!(screen(&mut app).contains("target"));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(fixture.git(&["branch", "--show-current"]), "target\n");
    assert_eq!(
        fixture.git(&["log", "-2", "--reverse", "--format=%s"]),
        "first pick\nsecond pick\n"
    );
    assert_eq!(fixture.git(&["show", "HEAD:series.txt"]), "second\n");
    assert!(!fixture.repo.join("discarded.txt").exists());
    assert_eq!(fixture.git(&["rev-parse", "main"]), main);
    assert_eq!(fixture.git(&["rev-parse", "topic"]), topic);
    assert_eq!(fixture.git(&["status", "--porcelain"]), "");
    assert_eq!(picks_count(&mut app), 0);
}

#[test]
fn branches_tab_keeps_the_failed_and_unattempted_picks_until_they_succeed() {
    let fixture = Fixture::new();
    fixture.git(&["config", "core.editor", "true"]);
    fixture.write("shared.txt", "base\n");
    fixture.commit_base();
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.write("first.txt", "applied before conflict\n");
    fixture.commit("first pick");
    fixture.write("shared.txt", "incoming\n");
    fixture.commit("conflicting pick");
    let conflict = fixture.git(&["rev-parse", "HEAD"]);
    fixture.write("last.txt", "applied after recovery\n");
    fixture.commit("last pick");
    fixture.git(&["switch", "-q", "main"]);
    fixture.write("shared.txt", "current\n");
    fixture.commit_base();

    let mut app = App::new(&fixture.repo);
    focus_commit_preview(&mut app, 1);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Down);
    for _ in 0..2 {
        key(&mut app, KeyCode::Char('c'));
        key(&mut app, KeyCode::Up);
    }
    key(&mut app, KeyCode::Char('c'));
    assert_eq!(picks_count(&mut app), 3);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Up);

    paste_picks(&mut app);
    assert!(screen(&mut app).contains("main"));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(fixture.git(&["log", "-1", "--format=%s"]), "first pick\n");
    assert_eq!(fixture.git(&["rev-parse", "CHERRY_PICK_HEAD"]), conflict);
    assert_eq!(fixture.git(&["status", "--porcelain"]), "UU shared.txt\n");
    assert!(!fixture.repo.join("last.txt").exists());
    assert_eq!(picks_count(&mut app), 2);

    fixture.write("shared.txt", "resolved\n");
    fixture.git(&["add", "shared.txt"]);
    focus_commit_preview(&mut app, 0);
    key(&mut app, KeyCode::Char('a'));
    key(&mut app, KeyCode::Enter);
    screen(&mut app);
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert!(!fixture.repo.join(".git/CHERRY_PICK_HEAD").exists());
    assert_eq!(fixture.git(&["show", "HEAD:shared.txt"]), "resolved\n");
    assert_eq!(picks_count(&mut app), 1);

    focus_commit_preview(&mut app, 0);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Char('p'));
    assert!(screen(&mut app).contains("main"));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(
        fixture.git(&["log", "-3", "--reverse", "--format=%s"]),
        "first pick\nconflicting pick\nlast pick\n"
    );
    assert_eq!(fixture.git(&["status", "--porcelain"]), "");
    assert_eq!(picks_count(&mut app), 0);
}

fn paste_picks(app: &mut App) {
    app.key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
}

fn picks_count(app: &mut App) -> usize {
    let rendered = screen(app);
    rendered
        .lines()
        .filter_map(|line| line.split_once("Picks"))
        .find_map(|(_, title)| {
            title
                .split('┐')
                .next()?
                .split(|ch: char| !ch.is_ascii_digit())
                .find_map(|digits| digits.parse().ok())
        })
        .unwrap_or_else(|| panic!("missing Picks count:\n{rendered}"))
}

#[test]
fn branches_tab_commit_reset_cancel_preserves_layers_and_modes_reset_only_their_layers() {
    for mixed in [false, true] {
        let fixture = Fixture::new();
        fixture.write("tracked.txt", "base\n");
        fixture.commit_base();
        let base = fixture.git(&["rev-parse", "HEAD"]);
        fixture.write("tracked.txt", "tip\n");
        fixture.commit_base();
        let tip = fixture.git(&["rev-parse", "HEAD"]);
        fixture.write("tracked.txt", "staged\n");
        fixture.git(&["add", "tracked.txt"]);
        fixture.write("tracked.txt", "working\n");
        let mut app = App::new(&fixture.repo);
        focus_commit_preview(&mut app, 0);
        key(&mut app, KeyCode::Down);
        let mode = if mixed {
            KeyCode::Char('m')
        } else {
            KeyCode::Enter
        };

        key(&mut app, KeyCode::Char('R'));
        key(&mut app, mode);
        key(&mut app, KeyCode::Esc);
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), tip);
        assert_eq!(fixture.git(&["show", ":tracked.txt"]), "staged\n");
        assert_eq!(
            fs::read_to_string(fixture.repo.join("tracked.txt")).unwrap(),
            "working\n"
        );

        key(&mut app, KeyCode::Char('R'));
        key(&mut app, mode);
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), tip);
        screen(&mut app);
        key(&mut app, KeyCode::Enter);
        await_sync(&mut app);
        assert_eq!(fixture.git(&["rev-parse", "refs/heads/main"]), base);
        assert_eq!(
            fixture.git(&["show", ":tracked.txt"]),
            if mixed { "base\n" } else { "staged\n" }
        );
        assert_eq!(
            fs::read_to_string(fixture.repo.join("tracked.txt")).unwrap(),
            "working\n"
        );
    }
}

#[test]
fn branches_tab_commit_preview_only_bindings_leave_the_branch_list_usable() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    let mut app = App::new(&fixture.repo);
    key(&mut app, KeyCode::Char('2'));
    app.sync_preview();
    let branches = screen(&mut app);
    for binding in ['c', 'v', 't', 'a'] {
        key(&mut app, KeyCode::Char(binding));
        assert_eq!(screen(&mut app), branches, "branch list binding {binding}");
    }
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Commit details"));
}

#[test]
fn branches_tab_manages_local_branches_and_upstream() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    let mut app = App::new(&fixture.repo);
    key(&mut app, KeyCode::Char('2'));

    key(&mut app, KeyCode::Char('n'));
    assert!(screen(&mut app).contains("Create a branch from main"));
    app.paste("topic");
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
    assert_eq!(
        fixture.git(&["rev-parse", "topic"]),
        fixture.git(&["rev-parse", "main"])
    );

    key(&mut app, KeyCode::Char('j'));
    key(&mut app, KeyCode::Char('r'));
    app.paste("renamed");
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        fixture.git(&["branch", "--list", "--format=%(refname:short)"]),
        "main\nrenamed\n"
    );

    key(&mut app, KeyCode::Char('j'));
    key(&mut app, KeyCode::Char('u'));
    assert!(screen(&mut app).contains("upstream for renamed"));
    app.paste("nonexistent");
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("No matching upstream branches"));
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('u'));
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        fixture.git(&["rev-parse", "--symbolic-full-name", "renamed@{upstream}"]),
        "refs/heads/main\n"
    );
    key(&mut app, KeyCode::Char('u'));
    key(&mut app, KeyCode::Delete);
    assert_eq!(
        fixture.git(&["for-each-ref", "--format=%(upstream)", "refs/heads/renamed"]),
        "\n"
    );

    key(&mut app, KeyCode::Char('s'));
    assert_eq!(fixture.git(&["branch", "--show-current"]), "renamed\n");
    key(&mut app, KeyCode::Char('b'));
    app.paste("main");
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");
    key(&mut app, KeyCode::Char('j'));
    key(&mut app, KeyCode::Char('d'));
    assert!(screen(&mut app).contains("Delete local branch renamed"));
    key(&mut app, KeyCode::Esc);
    assert_eq!(
        fixture.git(&["branch", "--list", "--format=%(refname:short)", "renamed"]),
        "renamed\n"
    );
    key(&mut app, KeyCode::Char('d'));
    key(&mut app, KeyCode::Enter);
    assert!(fixture.git(&["branch", "--list", "renamed"]).is_empty());
}

#[test]
fn branches_tab_confirms_merge_and_rebase_and_refuses_unmerged_delete() {
    let fixture = Fixture::new();
    fixture.write("base.txt", "base\n");
    fixture.commit_base();
    fixture.git(&["switch", "-qc", "topic"]);
    fixture.write("topic.txt", "topic\n");
    fixture.git(&["add", "topic.txt"]);
    fixture.git(&["commit", "--no-gpg-sign", "-qm", "topic commit"]);
    let topic = fixture.git(&["rev-parse", "topic"]);
    fixture.git(&["switch", "-q", "main"]);
    fixture.write("main.txt", "main\n");
    fixture.git(&["add", "main.txt"]);
    fixture.git(&["commit", "--no-gpg-sign", "-qm", "main commit"]);
    let mut app = App::new(&fixture.repo);
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Char('j'));

    key(&mut app, KeyCode::Char('d'));
    key(&mut app, KeyCode::Enter);
    assert_eq!(fixture.git(&["rev-parse", "topic"]), topic);
    assert!(app.message.contains("not fully merged"));

    let main = fixture.git(&["rev-parse", "main"]);
    key(&mut app, KeyCode::Char('m'));
    assert!(screen(&mut app).contains("Merge topic into refs/heads/main"));
    assert_eq!(fixture.git(&["rev-parse", "main"]), main);
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('m'));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(app.message, "Merge complete");
    fixture.git(&["merge-base", "--is-ancestor", "topic", "main"]);

    fixture.git(&["config", "rebase.updateRefs", "true"]);
    key(&mut app, KeyCode::Char('s'));
    assert_eq!(fixture.git(&["branch", "--show-current"]), "topic\n");
    key(&mut app, KeyCode::Char('k'));
    key(&mut app, KeyCode::Char('R'));
    assert!(screen(&mut app).contains("Rebase refs/heads/topic onto main"));
    fixture.write("dirty.txt", "leave unchanged\n");
    key(&mut app, KeyCode::Enter);
    assert!(app.message.contains("Commit or stash"));
    assert_eq!(fixture.git(&["rev-parse", "topic"]), topic);
    fixture.git(&["add", "dirty.txt"]);
    fixture.git(&["commit", "--no-gpg-sign", "-qm", "topic-only commit"]);
    fixture.git(&["branch", "marker", "topic"]);
    let original_tip = fixture.git(&["rev-parse", "topic"]);
    app.refresh();
    key(&mut app, KeyCode::Char('R'));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(app.message, "Rebase complete");
    fixture.git(&["merge-base", "--is-ancestor", "main", "topic"]);
    assert_ne!(fixture.git(&["rev-parse", "topic"]), original_tip);
    assert_eq!(fixture.git(&["rev-parse", "marker"]), original_tip);
}

#[test]
fn branches_tab_sync_targets_checked_out_branch_not_selection() {
    let fixture = Fixture::new();
    fixture.git(&["commit", "--no-gpg-sign", "--allow-empty", "-qm", "root"]);
    let remote = fixture.root.join("remote.git");
    fixture.git(&[
        "init",
        "--bare",
        "-q",
        "-b",
        "main",
        remote.to_str().unwrap(),
    ]);
    fixture.git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    fixture.git(&["branch", "topic"]);
    fixture.git(&[
        "config",
        "remote.origin.push",
        "refs/heads/topic:refs/heads/unexpected",
    ]);
    let mut app = App::new(&fixture.repo);
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Char('j'));
    key(&mut app, KeyCode::Char('P'));
    assert!(!screen(&mut app).contains("Force with lease"));
    key(&mut app, KeyCode::Char('u'));
    assert!(screen(&mut app).contains("Push refs/heads/main to origin:refs/heads/main"));
    assert!(git(&remote, &["for-each-ref", "refs/heads"]).is_empty());
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(
        git(
            &remote,
            &["for-each-ref", "--format=%(refname)", "refs/heads"]
        ),
        "refs/heads/main\n"
    );
    assert_eq!(
        fixture.git(&["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/main\n"
    );

    fixture.git(&["switch", "-q", "topic"]);
    fixture.git(&[
        "commit",
        "--no-gpg-sign",
        "--allow-empty",
        "-qm",
        "remote commit",
    ]);
    fixture.git(&[
        "push",
        "--quiet",
        "origin",
        "topic:main",
        "topic:remote-topic",
    ]);
    fixture.git(&["switch", "-q", "main"]);
    app.refresh();
    key(&mut app, KeyCode::Char('f'));
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert!(screen(&mut app).contains("origin/remote-topic"));
    let before = fixture.git(&["rev-parse", "main"]);
    key(&mut app, KeyCode::Char('p'));
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Pull origin:refs/heads/main into refs/heads/main"));
    assert_eq!(fixture.git(&["rev-parse", "main"]), before);
    key(&mut app, KeyCode::Enter);
    await_sync(&mut app);
    assert_eq!(
        fixture.git(&["log", "-1", "--format=%s"]),
        "remote commit\n"
    );
    assert_eq!(fixture.git(&["branch", "--show-current"]), "main\n");

    key(&mut app, KeyCode::Char('j'));
    key(&mut app, KeyCode::Char('j'));
    key(&mut app, KeyCode::Char('s'));
    assert_eq!(fixture.git(&["branch", "--show-current"]), "remote-topic\n");
    assert_eq!(
        fixture.git(&["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/remote-topic\n"
    );
}

#[test]
fn branches_tab_moves_highlight_before_scrolling_at_either_edge() {
    let fixture = Fixture::new();
    for subject in ["oldest", "older", "newer", "newest"] {
        fixture.git(&["commit", "--no-gpg-sign", "--allow-empty", "-qm", subject]);
    }
    let mut app = App::new(&fixture.repo);
    let mut terminal = Terminal::new(TestBackend::new(120, 6)).unwrap();
    let accent = app.theme.palette.accent;
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Enter);
    app.sync_preview();
    for (movement, top, selected_row) in [
        (None, "newest", 2),
        (Some('j'), "newest", 3),
        (Some('j'), "newest", 4),
        (Some('j'), "newer", 4),
        (Some('k'), "newer", 3),
        (Some('k'), "newer", 2),
        (Some('k'), "newest", 2),
    ] {
        if let Some(ch) = movement {
            key(&mut app, KeyCode::Char(ch));
        }
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let top_row: String = buffer.content[2 * 120..3 * 120]
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(top_row.contains(top), "{top_row}");
        assert_eq!(buffer[(28, selected_row)].bg, accent);
        assert_eq!(buffer[(118, selected_row)].bg, accent);
    }
}

#[test]
fn branches_tab_handles_unborn_and_detached_head() {
    let fixture = Fixture::new();
    let mut app = App::new(&fixture.repo);
    key(&mut app, KeyCode::Char('2'));
    app.sync_preview();
    let empty = screen(&mut app);
    assert!(empty.contains("No branches.") && empty.contains("No commits to show."));

    fixture.git(&["commit", "--no-gpg-sign", "--allow-empty", "-qm", "base"]);
    fixture.git(&["switch", "-q", "--detach"]);
    fixture.git(&[
        "commit",
        "--no-gpg-sign",
        "--allow-empty",
        "-qm",
        "detached commit",
    ]);
    app.refresh();
    app.sync_preview();
    let detached = screen(&mut app);
    assert!(detached.contains("* Detached HEAD") && detached.contains("detached commit"));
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
            let candidate = parent.join(format!("omagit-regression-{}-{id}", std::process::id()));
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
        fixture.git(&["config", "user.name", "Omagit Regression"]);
        fixture.git(&["config", "user.email", "omagit@example.invalid"]);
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
        self.commit("base");
    }

    fn commit(&self, subject: &str) {
        self.git(&["add", "--", "."]);
        self.git(&["commit", "--no-gpg-sign", "-qm", subject]);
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
