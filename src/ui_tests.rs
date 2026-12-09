use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{App, KeyCode, KeyEvent, KeyModifiers};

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
