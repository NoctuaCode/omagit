use std::{
    env, fs,
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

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

struct Editor {
    program: String,
    args: Vec<String>,
    popup: bool,
}

impl Editor {
    fn parse(setting: &str) -> io::Result<Self> {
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
        let vim = matches!(name, "vim" | "nvim" | "vi" | "vim.basic" | "vim.tiny");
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
        let popup = vim
            || matches!(
                name,
                "nano" | "micro" | "hx" | "helix" | "omarchy-launch-editor"
            );
        Ok(Self {
            program,
            args,
            popup,
        })
    }

    fn command(&self, file: &Path, result: &Path) -> Command {
        if !self.popup {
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
}

pub(super) fn edit(original: Option<&str>) -> io::Result<Option<String>> {
    let setting = match env::var("EDITOR") {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => String::new(),
        Err(env::VarError::NotUnicode(_)) => {
            return Err(io::Error::other("$EDITOR must be valid UTF-8."));
        }
    };
    let editor = Editor::parse(&setting)?;
    let scratch = Scratch::new()?;
    let file = scratch.0.join("value.txt");
    let result = scratch.0.join("exit-status");
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)?;
    output.write_all(original.unwrap_or_default().as_bytes())?;
    let before = output.metadata()?.modified()?;
    drop(output);

    let status = editor
        .command(&file, &result)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            io::Error::other(format!(
                "Could not launch the editor{}: {error}",
                if editor.popup { " popup" } else { "" }
            ))
        })?;
    if editor.popup {
        match fs::read_to_string(result).as_deref() {
            Ok("0\n") => (),
            Ok("127\n") => {
                return Err(io::Error::other(
                    "The popup could not find the editor. Check $EDITOR or install Nano.",
                ));
            }
            Ok(_) => {
                return Err(io::Error::other(
                    "Editor exited without returning a saved value.",
                ));
            }
            Err(_) => {
                return Err(io::Error::other(
                    "Editor popup closed without reporting a result. No change was staged.",
                ));
            }
        }
    } else if !status.success() {
        return Err(io::Error::other(
            "Editor exited unsuccessfully. No change was staged.",
        ));
    }
    let value = fs::read_to_string(&file)?;
    if original == Some(value.as_str())
        || original.is_none() && value.is_empty() && fs::metadata(file)?.modified()? == before
    {
        Ok(None)
    } else {
        Ok(Some(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_choose_a_popup_for_nano_and_vim_and_preserve_editor_arguments() {
        let nano = Editor::parse("").unwrap();
        assert!(nano.popup && nano.program == "nano");
        assert!(nano.args.iter().any(|arg| arg == "-L"));
        let vim = Editor::parse("'/opt/my vim/vim' -u 'my vimrc'").unwrap();
        assert!(vim.popup);
        assert_eq!(vim.program, "/opt/my vim/vim");
        assert_eq!(&vim.args[..2], ["-u", "my vimrc"]);
        let gui = Editor::parse("code --wait").unwrap();
        assert!(!gui.popup);
        assert_eq!(gui.args, ["--wait"]);
    }
}
