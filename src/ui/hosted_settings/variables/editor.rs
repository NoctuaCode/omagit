use std::{
    env, fs,
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

mod terminal;
pub(in crate::ui::hosted_settings) use terminal::TerminalEdit;

// A terminal launcher can return its own status instead of the editor's status.
// Record the latter without passing the variable value through argv or the shell.
const POPUP: &str = r#"umask 077; result=$1; shift; "$@"; code=$?; printf '%s\n' "$code" > "$result"; exit "$code""#;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        let output = Command::new("mktemp")
            .args(["-d", "--"])
            .arg(env::temp_dir().join("omagit-variable.XXXXXXXX"))
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(
                "Could not create a private variable edit directory.",
            ));
        }
        let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        Ok(Self(PathBuf::from(std::ffi::OsStr::from_bytes(path))))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Launch {
    Embedded,
    Desktop,
    DesktopPopup,
}

pub(in crate::ui::hosted_settings) struct Editor {
    program: String,
    args: Vec<String>,
    launch: Launch,
}

impl Editor {
    pub(in crate::ui::hosted_settings) fn from_env() -> io::Result<Self> {
        let ssh = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()));
        match env::var("EDITOR") {
            Ok(setting) => Self::parse(&setting, ssh),
            Err(env::VarError::NotPresent) => Self::parse("", ssh),
            Err(env::VarError::NotUnicode(_)) => {
                Err(io::Error::other("$EDITOR must be valid UTF-8."))
            }
        }
    }

    fn parse(setting: &str, ssh: bool) -> io::Result<Self> {
        let setting = if setting.trim().is_empty() {
            "nano"
        } else {
            setting
        };
        let mut words = shlex::split(setting)
            .ok_or_else(|| io::Error::other("Invalid quoting in $EDITOR."))?
            .into_iter();
        let program = words
            .next()
            .filter(|word| !word.is_empty())
            .ok_or_else(|| io::Error::other("$EDITOR needs an executable."))?;
        let name = Path::new(&program)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let vim = matches!(
            name,
            "vim" | "nvim" | "neovim" | "vi" | "vim.basic" | "vim.tiny"
        );
        let embedded = vim
            || matches!(name, "nano" | "pico" | "micro" | "hx" | "helix" | "fresh")
            || name == "omarchy-launch-editor"
                && words
                    .as_slice()
                    .first()
                    .is_some_and(|arg| arg == "--terminal");
        if ssh && !embedded {
            return Self::parse("nano", false);
        }
        let mut args = words.collect::<Vec<_>>();
        if vim && name != "vi" {
            args.extend(
                [
                    "-n",
                    "-i",
                    "NONE",
                    "--cmd",
                    "set nomodeline",
                    "-c",
                    "set noundofile nobackup nowritebackup nofixendofline",
                ]
                .map(str::to_owned),
            );
        } else if name == "nano" {
            // Preserve a CI/CD value without a final newline and avoid user-configured backups.
            args.extend(["-I", "-L", "-N"].map(str::to_owned));
        }
        let launch = if embedded {
            Launch::Embedded
        } else if name == "omarchy-launch-editor" {
            Launch::DesktopPopup
        } else {
            Launch::Desktop
        };
        Ok(Self {
            program,
            args,
            launch,
        })
    }

    pub(in crate::ui::hosted_settings) fn embedded(&self) -> bool {
        self.launch == Launch::Embedded
    }

    fn desktop_command(&self, file: &Path, result: &Path) -> Command {
        if self.launch == Launch::Desktop {
            let mut editor = Command::new(&self.program);
            editor.args(&self.args).arg(file);
            return editor;
        }
        let mut popup = if let Some(pane) =
            env::var_os("TMUX_PANE").filter(|_| env::var_os("TMUX").is_some())
        {
            let mut command = Command::new("tmux");
            command
                .args([
                    "display-popup",
                    "-E",
                    "-w",
                    "85%",
                    "-h",
                    "85%",
                    "-T",
                    "Edit CI/CD variable",
                    "-t",
                ])
                .arg(pane);
            command
        } else {
            let mut command = Command::new("xdg-terminal-exec");
            command.args([
                "--app-id=org.omarchy.terminal",
                "--title=Edit CI/CD variable",
                "--",
            ]);
            command
        };
        popup
            .args(["sh", "-c", POPUP, "omagit-editor"])
            .arg(result)
            .arg(&self.program)
            .args(&self.args)
            .arg(file);
        popup
    }

    pub(in crate::ui::hosted_settings) fn edit_desktop(
        self,
        original: Option<String>,
    ) -> io::Result<Option<String>> {
        let edit = EditFile::new(original)?;
        let result = edit.scratch.0.join("exit-status");
        let status = self
            .desktop_command(&edit.path, &result)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| io::Error::other(format!("Could not launch the editor: {error}")))?;
        if self.launch == Launch::DesktopPopup {
            match fs::read_to_string(result).as_deref() {
                Ok("0\n") => (),
                Ok("127\n") => {
                    return Err(io::Error::other(
                        "The popup could not find the editor. Check $EDITOR.",
                    ));
                }
                Ok(_) => return Err(unsuccessful()),
                Err(_) => {
                    return Err(io::Error::other(
                        "Editor popup closed without reporting a result. No change was staged.",
                    ));
                }
            }
        } else if !status.success() {
            return Err(unsuccessful());
        }
        edit.changed_value()
    }
}

fn unsuccessful() -> io::Error {
    io::Error::other("Editor exited unsuccessfully. No change was staged.")
}

struct EditFile {
    scratch: Scratch,
    path: PathBuf,
    original: Option<String>,
    before: SystemTime,
}

impl EditFile {
    fn new(original: Option<String>) -> io::Result<Self> {
        let scratch = Scratch::new()?;
        let path = scratch.0.join("value.txt");
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        output.write_all(original.as_deref().unwrap_or_default().as_bytes())?;
        let before = output.metadata()?.modified()?;
        Ok(Self {
            scratch,
            path,
            original,
            before,
        })
    }

    fn changed_value(&self) -> io::Result<Option<String>> {
        let value = fs::read_to_string(&self.path)?;
        if self.original.as_deref() == Some(value.as_str())
            || self.original.is_none()
                && value.is_empty()
                && fs::metadata(&self.path)?.modified()? == self.before
        {
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_editors_open_in_app_with_editor_arguments_intact() {
        for ssh in [false, true] {
            for name in ["vi", "vim", "nvim", "neovim", "nano"] {
                let editor =
                    Editor::parse(&format!("'/opt/my editors/{name}' 'some option'"), ssh).unwrap();
                assert!(editor.embedded(), "{name}");
                assert_eq!(editor.program, format!("/opt/my editors/{name}"));
                assert_eq!(editor.args[0], "some option");
            }
        }
    }

    #[test]
    fn graphical_editor_is_replaced_with_nano_only_over_ssh() {
        let gui = Editor::parse("code --wait", false).unwrap();
        assert!(!gui.embedded());
        assert_eq!(gui.args, ["--wait"]);

        for setting in ["", "code --wait", "omarchy-launch-editor"] {
            let nano = Editor::parse(setting, true).unwrap();
            assert!(nano.embedded());
            assert_eq!(nano.program, "nano");
            assert_eq!(nano.args, ["-I", "-L", "-N"]);
        }
    }
}
