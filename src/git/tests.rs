use crate::{config, diff, history, index, rewrite, stash, status, worktree};

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("status-fixture-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Sindri",
            "-c",
            "user.email=sindri@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn unborn_worktree_resolves_from_a_subdirectory() {
    let fixture = Fixture::new();
    git(&fixture.0, &["init", "-q", "-b", "main"]);
    let child = fixture.0.join("child");
    fs::create_dir(&child).unwrap();
    fs::write(child.join("untracked\nfile"), "content\n").unwrap();
    let result = status::read(&child).unwrap().unwrap();
    assert_eq!(result.root, fixture.0);
    assert_eq!(result.branch, "main (no commits)");
    let [entry] = result.entries.as_slice() else {
        panic!("expected one untracked path")
    };
    assert_eq!((entry.index, entry.worktree), ('.', '?'));
    assert_eq!(entry.path, Path::new("child/untracked\nfile"));
    assert_eq!(entry.label, "child/untracked\\nfile");
}

#[test]
fn linked_worktree_reports_index_and_worktree_changes_and_rename_source() {
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let linked = fixture.0.join("linked");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    fs::write(source.join("mixed"), "original\n").unwrap();
    fs::write(source.join("old name"), "rename me\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "initial"]);
    git(
        &source,
        &["worktree", "add", "-qb", "review", linked.to_str().unwrap()],
    );
    fs::write(linked.join("mixed"), "staged\n").unwrap();
    git(&linked, &["add", "mixed"]);
    fs::write(linked.join("mixed"), "unstaged\n").unwrap();
    git(&linked, &["mv", "old name", "new name"]);

    let result = status::read(&linked).unwrap().unwrap();
    assert_eq!(result.root, linked);
    assert_eq!(result.branch, "review");
    assert_eq!(result.entries.len(), 2);
    let mixed = result
        .entries
        .iter()
        .find(|entry| entry.path == Path::new("mixed"))
        .unwrap();
    assert_eq!((mixed.index, mixed.worktree), ('M', 'M'));
    let renamed = result
        .entries
        .iter()
        .find(|entry| entry.path == Path::new("new name"))
        .unwrap();
    assert_eq!((renamed.index, renamed.worktree), ('R', '.'));
    assert_eq!(renamed.original.as_deref(), Some(Path::new("old name")));
    assert!(status::read(&source).unwrap().unwrap().entries.is_empty());
}

#[test]
fn discovery_includes_depth_two_without_following_links() {
    let fixture = Fixture::new();
    let root = fixture.0.join("scan");
    let inside = root.join("one/two");
    let deeper = inside.join("three");
    let outside = fixture.0.join("outside");
    fs::create_dir_all(&deeper).unwrap();
    fs::create_dir(&outside).unwrap();
    for repo in [&root, &inside, &deeper, &outside] {
        git(repo, &["init", "-q", "-b", "main"]);
    }
    std::os::unix::fs::symlink(&outside, root.join("alias")).unwrap();
    let mut config: config::Config = toml::from_str("[diff]\nlayout = 'unified'").unwrap();
    assert!(config.diff.layout == config::DiffLayout::Unified);
    assert_eq!(
        config.projects.discover(&root),
        vec![root.clone(), inside.clone()]
    );
    config.projects.roots = vec![root.clone()];
    config.projects.scan_depth = 3;
    assert_eq!(
        config.projects.discover(&fixture.0),
        vec![root, inside, deeper]
    );
}

#[test]
fn previews_keep_index_and_worktree_diffs_separate() {
    let fixture = Fixture::new();
    let root = fixture.0.clone();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("file"), "baseline\n").unwrap();
    git(&root, &["add", "file"]);
    git(&root, &["commit", "-qm", "initial"]);
    fs::write(root.join("file"), "staged\n").unwrap();
    git(&root, &["add", "file"]);
    fs::write(root.join("file"), "worktree\n").unwrap();

    let mut target = diff::Target {
        root,
        path: "file".into(),
        original: None,
        untracked: false,
        layer: diff::Layer::Staged,
        generation: 0,
    };
    let staged = diff::read(&target).unwrap();
    assert!(
        staged
            .split
            .contains(&("    1 - baseline".into(), "    1 + staged".into()))
    );
    assert!(!staged.unified.iter().any(|line| line == "+worktree"));

    target.layer = diff::Layer::Unstaged;
    let unstaged = diff::read(&target).unwrap();
    assert!(
        unstaged
            .split
            .contains(&("    1 - staged".into(), "    1 + worktree".into()))
    );
    assert!(!unstaged.unified.iter().any(|line| line == "-baseline"));
}

#[test]
fn stage_and_unstage_literal_path_in_unborn_worktree() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "main"]);
    let name = Path::new(":(glob)*");
    fs::write(root.join(name), "selected\n").unwrap();
    fs::write(root.join("other"), "untouched\n").unwrap();
    index::file(root, name, None, true).unwrap();
    let changes = status::read(root).unwrap().unwrap().entries;
    assert!(
        changes
            .iter()
            .any(|entry| entry.path == name && entry.index == 'A')
    );
    assert!(
        changes
            .iter()
            .any(|entry| entry.path == Path::new("other") && entry.index == '.')
    );
    index::file(root, name, None, false).unwrap();
    assert!(
        status::read(root)
            .unwrap()
            .unwrap()
            .entries
            .iter()
            .all(|entry| entry.worktree == '?')
    );
    assert_eq!(fs::read_to_string(root.join(name)).unwrap(), "selected\n");
}

#[test]
fn stages_and_unstages_one_hunk_and_rejects_stale_preview() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "main"]);
    let baseline = (1..=35).map(|n| format!("line {n}\n")).collect::<String>();
    fs::write(root.join("file"), &baseline).unwrap();
    fs::write(root.join("other"), "before\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);
    fs::write(root.join("other"), "already staged\n").unwrap();
    git(root, &["add", "other"]);
    let changed = baseline
        .replace("line 2\n", "line 2\nfirst change\n")
        .replace("line 32\n", "second change\n");
    fs::write(root.join("file"), &changed).unwrap();
    let mut target = diff::Target {
        root: root.clone(),
        path: "file".into(),
        original: None,
        untracked: false,
        layer: diff::Layer::Unstaged,
        generation: 0,
    };
    let shown = diff::read(&target).unwrap();
    let worktree = changed.replace("second change", "newer change");
    fs::write(root.join("file"), &worktree).unwrap();
    assert!(index::hunk(&target, &shown.raw, 1).is_err());
    let shown = diff::read(&target).unwrap();
    index::hunk(&target, &shown.raw, 1).unwrap();
    let indexed = || index::checked(status::git(root).args(["show", ":file"])).unwrap();
    assert_eq!(
        indexed(),
        baseline.replace("line 32\n", "newer change\n").as_bytes()
    );

    target.layer = diff::Layer::Unstaged;
    let shown = diff::read(&target).unwrap();
    index::hunk(&target, &shown.raw, 0).unwrap();
    target.layer = diff::Layer::Staged;
    let staged = diff::read(&target).unwrap();
    index::hunk(&target, &staged.raw, 1).unwrap();
    assert_eq!(
        indexed(),
        baseline
            .replace("line 2\n", "line 2\nfirst change\n")
            .as_bytes()
    );
    target.path = "other".into();
    assert!(
        diff::read(&target)
            .unwrap()
            .unified
            .iter()
            .any(|line| line == "+already staged")
    );
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), worktree);
}

#[test]
fn discard_restores_from_index_and_ignore_matches_only_literal_name() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "main"]);
    let file = Path::new("file");
    fs::write(root.join(file), "staged\n").unwrap();
    git(root, &["add", "file"]);
    fs::write(root.join(file), "unstaged\n").unwrap();
    worktree::discard(root, file, false).unwrap();
    assert_eq!(fs::read_to_string(root.join(file)).unwrap(), "staged\n");
    let tracked = status::read(root).unwrap().unwrap().entries;
    assert_eq!((tracked[0].index, tracked[0].worktree), ('A', '.'));
    fs::write(root.join("a*b"), "ignore\n").unwrap();
    fs::write(root.join("axb"), "show\n").unwrap();
    worktree::ignore(root, Path::new("a*b")).unwrap();
    let entries = status::read(root).unwrap().unwrap().entries;
    assert!(entries.iter().any(|entry| entry.path == Path::new("axb")));
    assert!(!entries.iter().any(|entry| entry.path == Path::new("a*b")));
}

#[test]
fn rewrites_local_linear_history_without_touching_the_worktree() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Sindri"]);
    git(root, &["config", "user.email", "sindri@example.invalid"]);
    for (name, value) in [("first", "one"), ("second", "two"), ("third", "three")] {
        fs::write(root.join(name), value).unwrap();
        git(root, &["add", name]);
        git(root, &["commit", "-qm", name]);
    }
    let initial = history::commits(root, None, 3).unwrap();
    let original = initial[0].oid.clone();
    rewrite::Operation::Reword {
        commit: initial[1].oid.clone(),
        message: "replacement".into(),
    }
    .run(root, "main", &original)
    .unwrap();
    let reworded = history::commits(root, None, 3).unwrap();
    assert_eq!(reworded[1].subject, "replacement");
    assert_eq!(reworded[2].oid, initial[2].oid);
    let tip = reworded[0].oid.clone();
    rewrite::Operation::Squash {
        commits: vec![reworded[1].oid.clone(), reworded[0].oid.clone()],
    }
    .run(root, "main", &tip)
    .unwrap();
    assert_eq!(history::commits(root, None, 3).unwrap().len(), 2);
    assert_eq!(
        history::commits(root, Some(&original), 1).unwrap()[0].oid,
        original
    );
    git(
        root,
        &[
            "show-ref",
            "--verify",
            &format!("refs/sindri/recovery/{original}"),
        ],
    );
    assert!(status::read(root).unwrap().unwrap().entries.is_empty());
    assert_eq!(fs::read_to_string(root.join("third")).unwrap(), "three");
}

#[test]
fn stash_removal_checks_snapshot_and_pop_conflict_keeps_entry() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("file"), "base\n").unwrap();
    git(root, &["add", "file"]);
    git(root, &["commit", "-qm", "base"]);
    fs::write(root.join("file"), "older\n").unwrap();
    git(root, &["stash", "push", "-m", "older"]);
    let (entries, snapshot) = stash::list(root).unwrap();
    let old = snapshot.unwrap();
    fs::write(root.join("file"), "newer\n").unwrap();
    git(root, &["stash", "push", "-m", "newer"]);
    assert!(stash::remove(root, &entries[0], &old, false).is_err());
    let (entries, snapshot) = stash::list(root).unwrap();
    let latest = snapshot.unwrap();
    fs::write(root.join("file"), "conflicting\n").unwrap();
    assert!(stash::remove(root, &entries[0], &latest, true).is_err());
    assert_eq!(stash::list(root).unwrap().0, entries);
    git(root, &["restore", "file"]);
    stash::remove(root, &entries[0], &latest, true).unwrap();
    let (remaining, snapshot) = stash::list(root).unwrap();
    assert_eq!(remaining[0].oid, entries[1].oid);
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "newer\n");
    stash::remove(root, &remaining[0], &snapshot.unwrap(), false).unwrap();
    assert!(stash::list(root).unwrap().0.is_empty());
}

#[test]
fn amends_earlier_commit_from_staged_tree_and_replays_descendants() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Sindri"]);
    git(root, &["config", "user.email", "sindri@example.invalid"]);
    fs::write(root.join("earlier"), "old\n").unwrap();
    git(root, &["add", "earlier"]);
    git(root, &["commit", "-qm", "first"]);
    fs::write(root.join("later"), "later\n").unwrap();
    git(root, &["add", "later"]);
    git(root, &["commit", "-qm", "second"]);
    let original = history::commits(root, None, 2).unwrap();
    fs::write(root.join("earlier"), "edited\n").unwrap();
    git(root, &["add", "earlier"]);
    rewrite::Operation::Edit {
        commit: original[1].oid.clone(),
    }
    .run(root, "main", &original[0].oid)
    .unwrap();
    let rewritten = history::commits(root, None, 2).unwrap();
    let early = rewritten[1].oid.clone() + ":earlier";
    let content = index::checked(status::git(root).args(["cat-file", "blob", &early])).unwrap();
    assert_eq!(content, b"edited\n");
    assert_eq!(fs::read_to_string(root.join("later")).unwrap(), "later\n");
    assert!(status::read(root).unwrap().unwrap().entries.is_empty());
}

mod git_operation_recovery {
    use super::{Fixture, git};
    use crate::{
        history, index,
        operation::{Action, Operation},
        status, worktree,
    };
    use std::{fs, path::Path};

    fn init(root: &Path) {
        fs::create_dir(root).unwrap();
        git(root, &["init", "-q", "-b", "main"]);
        configure(root);
    }

    fn configure(root: &Path) {
        for (key, value) in [
            ("user.name", "Sindri"),
            ("user.email", "sindri@example.invalid"),
            ("core.hooksPath", ".git"),
            ("commit.gpgsign", "false"),
            ("rerere.enabled", "false"),
        ] {
            git(root, &["config", key, value]);
        }
    }

    fn commit(root: &Path, path: &str, contents: &str, message: &str) {
        fs::write(root.join(path), contents).unwrap();
        git(root, &["add", path]);
        git(root, &["commit", "-qm", message]);
    }

    fn conflict(root: &Path, args: &[&str]) {
        let output = status::git(root).args(args).output().unwrap();
        assert!(
            !output.status.success(),
            "expected a conflict from {args:?}"
        );
        assert!(
            status::read(root)
                .unwrap()
                .unwrap()
                .entries
                .iter()
                .any(status::Entry::conflicted),
            "{args:?} did not leave an unmerged path: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn merge_recovery_is_local_to_the_worktree_and_rejects_stale_abort() {
        let fixture = Fixture::new();
        let root = fixture.0.join("source");
        let linked = fixture.0.join("linked");
        init(&root);
        commit(&root, "shared", "base\n", "base");
        git(&root, &["switch", "-qc", "incoming"]);
        commit(&root, "shared", "incoming\n", "incoming edit");
        git(&root, &["switch", "-q", "main"]);
        git(
            &root,
            &["worktree", "add", "-qb", "topic", linked.to_str().unwrap()],
        );
        commit(&linked, "shared", "local\n", "local edit");
        conflict(&linked, &["merge", "--no-edit", "incoming"]);

        assert!(Operation::read(&root).unwrap().is_none());
        let operation = Operation::read(&linked).unwrap().unwrap();
        assert_eq!(operation.label(), "Merge");
        assert!(
            operation
                .clone()
                .run(&linked, Action::Continue)
                .unwrap_err()
                .to_string()
                .contains("Mark all conflicted paths resolved")
        );
        fs::write(linked.join("shared"), "resolved\n").unwrap();
        fs::write(linked.join("keep"), "unrelated\n").unwrap();
        index::file(&linked, Path::new("shared"), None, true).unwrap();
        operation.clone().run(&linked, Action::Continue).unwrap();
        assert!(
            operation
                .run(&linked, Action::Abort)
                .unwrap_err()
                .to_string()
                .contains("Git operation changed")
        );
        assert_eq!(
            history::commits(&linked, None, 1).unwrap()[0].parents.len(),
            2
        );
        let entries = status::read(&linked).unwrap().unwrap().entries;
        let [unrelated] = entries.as_slice() else {
            panic!("expected only the unrelated file")
        };
        assert_eq!(unrelated.path, Path::new("keep"));
        assert_eq!(unrelated.worktree, '?');
        assert_eq!(
            fs::read_to_string(linked.join("shared")).unwrap(),
            "resolved\n"
        );
    }

    #[test]
    fn rebase_skip_keeps_later_commits() {
        let fixture = Fixture::new();
        let root = fixture.0.join("source");
        init(&root);
        commit(&root, "shared", "base\n", "base");
        git(&root, &["switch", "-qc", "topic"]);
        commit(&root, "shared", "local\n", "conflicting edit");
        commit(&root, "later", "keep\n", "later edit");
        git(&root, &["switch", "-q", "main"]);
        commit(&root, "shared", "incoming\n", "incoming edit");
        git(&root, &["switch", "-q", "topic"]);
        conflict(&root, &["rebase", "--merge", "main"]);

        let operation = Operation::read(&root).unwrap().unwrap();
        assert_eq!(operation.label(), "Rebase");
        operation.run(&root, Action::Skip).unwrap();
        assert!(Operation::read(&root).unwrap().is_none());
        let history = history::commits(&root, None, 2).unwrap();
        assert_eq!(history[0].subject, "later edit");
        assert_eq!(history[1].subject, "incoming edit");
        assert_eq!(fs::read_to_string(root.join("later")).unwrap(), "keep\n");
        assert_eq!(
            fs::read_to_string(root.join("shared")).unwrap(),
            "incoming\n"
        );
    }

    #[test]
    fn pull_defaults_do_not_autostash_or_rebase_and_explicit_rebase_is_recoverable() {
        let fixture = Fixture::new();
        let upstream = fixture.0.join("upstream");
        let root = fixture.0.join("checkout");
        init(&upstream);
        commit(&upstream, "shared", "base\n", "base");
        git(
            &fixture.0,
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                root.to_str().unwrap(),
            ],
        );
        configure(&root);
        git(&root, &["config", "pull.rebase", "true"]);
        git(&root, &["config", "pull.ff", "only"]);
        git(&root, &["config", "merge.autostash", "true"]);
        git(&root, &["config", "rebase.autostash", "true"]);
        commit(&upstream, "shared", "upstream one\n", "upstream one");

        fs::write(root.join("shared"), "dirty\n").unwrap();
        assert!(worktree::pull(&root, &[]).is_err());
        assert_eq!(fs::read_to_string(root.join("shared")).unwrap(), "dirty\n");
        git(&root, &["restore", "shared"]);
        worktree::pull(&root, &[]).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("shared")).unwrap(),
            "upstream one\n"
        );

        commit(&root, "shared", "local\n", "local edit");
        commit(&upstream, "shared", "upstream two\n", "upstream two");
        assert!(worktree::pull(&root, &["--rebase", "--no-rebase"]).is_err());
        assert!(worktree::pull(&root, &[]).is_err());
        assert!(Operation::read(&root).unwrap().is_none());
        assert_eq!(
            history::commits(&root, None, 1).unwrap()[0].subject,
            "local edit"
        );

        let error = worktree::pull(&root, &["--rebase"]).unwrap_err();
        assert!(error.to_string().contains("Rebase paused."));
        let operation = Operation::read(&root).unwrap().unwrap();
        assert_eq!(operation.label(), "Rebase");
        assert!(
            worktree::pull(&root, &[])
                .unwrap_err()
                .to_string()
                .contains("finish it from Status")
        );
        operation.run(&root, Action::Abort).unwrap();
        assert_eq!(fs::read_to_string(root.join("shared")).unwrap(), "local\n");
        assert!(status::read(&root).unwrap().unwrap().entries.is_empty());
    }
}
