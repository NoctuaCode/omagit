use std::{
    io::{self, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread,
};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    style::Style,
    widgets::{Borders, Clear},
};
use termwiz::input::{KeyCode as TerminalKey, KeyCodeEncodeModes, KeyboardEncoding, Modifiers};
use tui_term::widget::PseudoTerminal;

use super::{EditFile, Editor, unsuccessful};
use crate::desktop::Palette;

pub(in crate::ui::hosted_settings) struct TerminalEdit {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    input: Sender<String>,
    parser: Arc<Mutex<vt100::Parser>>,
    dirty: Arc<AtomicBool>,
    file: EditFile,
}

impl TerminalEdit {
    pub(in crate::ui::hosted_settings) fn start(
        editor: Editor,
        original: Option<String>,
        body: Rect,
    ) -> io::Result<Self> {
        let inner = popup_area(body).inner(ratatui::layout::Margin::new(1, 1));
        let size = if inner.is_empty() {
            PtySize::default()
        } else {
            pty_size(inner)
        };
        Self::spawn(editor.program, editor.args, original, size).map_err(|error| {
            io::Error::other(format!("Could not start the terminal editor: {error}"))
        })
    }

    fn spawn(
        program: String,
        args: Vec<String>,
        original: Option<String>,
        size: PtySize,
    ) -> io::Result<Self> {
        let file = EditFile::new(original)?;
        let pair = native_pty_system()
            .openpty(size)
            .map_err(io::Error::other)?;
        let mut reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let mut writer = pair.master.take_writer().map_err(io::Error::other)?;
        let mut command = CommandBuilder::new(&program);
        command.args(args);
        command.arg(&file.path);
        command.env("TERM", "xterm-256color");
        // Don't let an inherited terminal-size override mask PTY resize events.
        command.env_remove("LINES");
        command.env_remove("COLUMNS");
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(io::Error::other)?;
        drop(pair.slave);

        // Keep escape sequences inside the popup and retain no terminal scrollback.
        let parser = Arc::new(Mutex::new(vt100::Parser::new(size.rows, size.cols, 0)));
        let dirty = Arc::new(AtomicBool::new(false));
        let screen = Arc::clone(&parser);
        let output_changed = Arc::clone(&dirty);
        thread::spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        screen.lock().unwrap().process(&buffer[..count]);
                        output_changed.store(true, Ordering::Relaxed);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        // A long paste must not block Omagit's UI if the editor stops reading.
        let (input, keys) = mpsc::channel::<String>();
        thread::spawn(move || {
            for key in keys {
                if writer.write_all(key.as_bytes()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            master: pair.master,
            input,
            parser,
            dirty,
            file,
        })
    }

    pub(in crate::ui::hosted_settings) fn poll(&mut self) -> Option<io::Result<Option<String>>> {
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) if status.success() => Some(self.file.changed_value()),
            Ok(Some(_)) => Some(Err(unsuccessful())),
            Err(error) => Some(Err(error)),
        }
    }

    pub(in crate::ui::hosted_settings) fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
    }

    pub(in crate::ui::hosted_settings) fn key(&self, key: KeyEvent) {
        let application_cursor = self.parser.lock().unwrap().screen().application_cursor();
        if let Some(bytes) = encode_key(key, application_cursor) {
            let _ = self.input.send(bytes);
        }
    }

    pub(in crate::ui::hosted_settings) fn paste(&self, text: &str) {
        let bracketed = self.parser.lock().unwrap().screen().bracketed_paste();
        let mut bytes = String::with_capacity(text.len() + if bracketed { 12 } else { 0 });
        if bracketed {
            bytes.push_str("\x1b[200~");
        }
        bytes.extend(text.chars().filter_map(|ch| match ch {
            '\r' => None,
            '\n' if !bracketed => Some('\r'),
            '\n' | '\t' => Some(ch),
            ch if !ch.is_control() => Some(ch),
            _ => None,
        }));
        if bracketed {
            bytes.push_str("\x1b[201~");
        }
        let _ = self.input.send(bytes);
    }

    pub(in crate::ui::hosted_settings) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        body: Rect,
        base: Style,
        palette: Palette,
    ) -> io::Result<()> {
        let area = popup_area(body);
        let block = palette
            .block(Borders::ALL)
            .title(" Edit CI/CD variable ")
            .title_bottom(" Ctrl+Alt+Q discard ")
            .style(base)
            .border_style(base.fg(palette.accent));
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        if inner.is_empty() {
            frame.render_widget(block, area);
            return Ok(());
        }

        let mut parser = self.parser.lock().unwrap();
        if parser.screen().size() != (inner.height, inner.width) {
            parser.screen_mut().set_size(inner.height, inner.width);
            self.master
                .resize(pty_size(inner))
                .map_err(io::Error::other)?;
        }
        frame.render_widget(
            PseudoTerminal::new(parser.screen())
                .block(block)
                .style(base),
            area,
        );
        Ok(())
    }
}

impl Drop for TerminalEdit {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) && self.child.kill().is_ok() {
            let _ = self.child.wait();
        }
    }
}

fn popup_area(body: Rect) -> Rect {
    body.inner(ratatui::layout::Margin::new(
        body.width / 20,
        body.height / 20,
    ))
}

fn pty_size(inner: Rect) -> PtySize {
    PtySize {
        rows: inner.height,
        cols: inner.width,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn encode_key(key: KeyEvent, application_cursor_keys: bool) -> Option<String> {
    let mut mods = Modifiers::NONE;
    for (outer, inner) in [
        (KeyModifiers::SHIFT, Modifiers::SHIFT),
        (KeyModifiers::CONTROL, Modifiers::CTRL),
        (KeyModifiers::ALT, Modifiers::ALT),
    ] {
        if key.modifiers.contains(outer) {
            mods |= inner;
        }
    }
    let code = match key.code {
        KeyCode::Char(ch) => TerminalKey::Char(ch),
        KeyCode::Esc => TerminalKey::Escape,
        KeyCode::Enter => TerminalKey::Enter,
        KeyCode::Tab => TerminalKey::Tab,
        KeyCode::BackTab => {
            mods |= Modifiers::SHIFT;
            TerminalKey::Tab
        }
        KeyCode::Backspace => TerminalKey::Backspace,
        KeyCode::Delete => TerminalKey::Delete,
        KeyCode::Insert => TerminalKey::Insert,
        KeyCode::Left => TerminalKey::LeftArrow,
        KeyCode::Right => TerminalKey::RightArrow,
        KeyCode::Up => TerminalKey::UpArrow,
        KeyCode::Down => TerminalKey::DownArrow,
        KeyCode::Home => TerminalKey::Home,
        KeyCode::End => TerminalKey::End,
        KeyCode::PageUp => TerminalKey::PageUp,
        KeyCode::PageDown => TerminalKey::PageDown,
        KeyCode::F(number @ 1..=24) => TerminalKey::Function(number),
        _ => return None,
    };
    code.encode(
        mods,
        KeyCodeEncodeModes {
            encoding: KeyboardEncoding::Xterm,
            application_cursor_keys,
            newline_mode: false,
            modify_other_keys: None,
        },
        true,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn terminal_editor_accepts_input_but_only_returns_successful_changes() {
        for (exit, expected) in [(0, Some("new value")), (1, None)] {
            let mut editor = TerminalEdit::spawn(
                "sh".into(),
                vec!["-c".into(), format!("test -t 0 && test -t 1 && IFS= read -r value && printf %s \"$value\" > \"$1\" || exit 2; exit {exit}"), "edit".into()],
                Some("old value".into()),
                PtySize::default(),
            ).unwrap();
            editor.paste("new value");
            editor.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let deadline = Instant::now() + Duration::from_secs(2);
            let result = loop {
                if let Some(result) = editor.poll() {
                    break result;
                }
                assert!(Instant::now() < deadline, "editor did not exit");
                thread::sleep(Duration::from_millis(5));
            };
            if let Some(expected) = expected {
                assert_eq!(result.unwrap().as_deref(), Some(expected));
            } else {
                assert_eq!(
                    editor.file.changed_value().unwrap().as_deref(),
                    Some("new value")
                );
                assert!(result.is_err());
            }
        }
    }
}
