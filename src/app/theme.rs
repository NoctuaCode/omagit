use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use ratatui::{
    Frame,
    crossterm::event::KeyCode,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Clear, List, ListState, Paragraph, Wrap},
};
use serde::Deserialize;

// Bright blue is the terminal fallback and the palette's semantic accent slot.
const ACCENT: Color = Color::LightBlue;

pub(super) fn bordered() -> Block<'static> {
    Block::bordered().border_style(Style::new().fg(ACCENT))
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Theme {
    #[default]
    TokyoNight,
    Omarchy,
    Terminal,
}

impl Theme {
    const ALL: [Self; 3] = [Self::TokyoNight, Self::Omarchy, Self::Terminal];

    fn name(self) -> &'static str {
        match self {
            Self::TokyoNight => "Tokyo Night",
            Self::Omarchy => "Follow Omarchy",
            Self::Terminal => "Terminal default",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::TokyoNight => "tokyonight",
            Self::Omarchy => "omarchy",
            Self::Terminal => "terminal",
        }
    }

    fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Self::ALL
                .into_iter()
                .find(|theme| theme.id() == text.trim())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown theme")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }
}

pub(super) struct Settings {
    path: Option<PathBuf>,
    active: Theme,
    palette: Option<Palette>,
    updates: Option<Receiver<Option<Palette>>>,
    picker: Option<ListState>,
    problem: Option<String>,
}

impl Settings {
    pub(super) fn load(directory: Option<PathBuf>) -> Self {
        let path = directory.map(|dir| dir.join("theme"));
        let (active, problem) = match path.as_deref().map(Theme::load).transpose() {
            Ok(theme) => (theme.unwrap_or_default(), None),
            Err(error) => (
                Theme::default(),
                Some(format!("Could not load theme: {error}")),
            ),
        };
        let mut settings = Self {
            path,
            active,
            palette: None,
            updates: None,
            picker: None,
            problem,
        };
        settings.activate(active);
        settings
    }

    fn activate(&mut self, theme: Theme) {
        self.active = theme;
        self.palette = (theme == Theme::TokyoNight).then_some(Palette::TOKYO_NIGHT);
        self.updates = if theme == Theme::Omarchy {
            watch()
        } else {
            None
        };
    }

    fn save(&self, theme: Theme) -> io::Result<()> {
        let path = self.path.as_deref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no user configuration directory")
        })?;
        let dir = path
            .parent()
            .expect("theme path is inside the configuration directory");
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(file, "{}", theme.id())?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    pub(super) fn update(&mut self) -> bool {
        let Some(next) = self
            .updates
            .as_ref()
            .and_then(|updates| updates.try_recv().ok())
        else {
            return false;
        };
        if self.palette == next {
            return false;
        }
        self.palette = next;
        true
    }

    pub(super) fn key(&mut self, key: KeyCode) -> bool {
        let Some(picker) = &mut self.picker else {
            if key != KeyCode::F(4) {
                return false;
            }
            self.picker = Some(ListState::default().with_selected(Some(self.active as usize)));
            return true;
        };
        let index = picker.selected().unwrap_or_default();
        match key {
            KeyCode::F(4) | KeyCode::Esc => self.picker = None,
            KeyCode::Down | KeyCode::Char('j') => {
                picker.select(Some((index + 1).min(Theme::ALL.len() - 1)));
            }
            KeyCode::Up | KeyCode::Char('k') => picker.select(Some(index.saturating_sub(1))),
            KeyCode::Enter => {
                let theme = Theme::ALL[index];
                match self.save(theme) {
                    Ok(()) => {
                        if theme != self.active {
                            self.activate(theme);
                        }
                        self.picker = None;
                        self.problem = None;
                    }
                    Err(error) => self.problem = Some(format!("Could not save theme: {error}")),
                }
            }
            _ => {}
        }
        true
    }

    pub(super) fn draw(&mut self, frame: &mut Frame) {
        if let Some(picker) = &mut self.picker {
            let area = super::centered(frame.area(), 44, 10);
            let block = bordered().title(" Settings / Theme ");
            let [choices, footer] = Layout::vertical([Constraint::Length(3), Constraint::Min(0)])
                .areas(block.inner(area));
            frame.render_widget(Clear, area);
            frame.render_widget(block, area);
            let items = Theme::ALL.map(|theme| {
                let active = if theme == self.active {
                    " (active)"
                } else {
                    ""
                };
                Line::from_iter([theme.name(), active])
            });
            frame.render_stateful_widget(
                List::new(items)
                    .highlight_symbol("› ")
                    .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                choices,
                picker,
            );
            let hint = "↑/↓ Move · Enter Save · Esc Close";
            let help = match &self.problem {
                Some(problem) => Paragraph::new(vec![
                    Line::from(hint),
                    Line::from(crate::status::display(problem.as_bytes())),
                ]),
                None => Paragraph::new(hint),
            };
            frame.render_widget(help.wrap(Wrap { trim: false }), footer);
        }
        if let Some(palette) = self.palette {
            palette.apply(frame);
        }
    }
}

#[derive(Deserialize)]
struct Colors {
    foreground: String,
    background: String,
    selection_foreground: Option<String>,
    selection_background: Option<String>,
    accent: Option<String>,
    color4: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Palette {
    foreground: Color,
    background: Color,
    selection: Option<(Color, Color)>,
    accent: Color,
}

impl Palette {
    const TOKYO_NIGHT: Self = Self {
        foreground: Color::Rgb(192, 202, 245),
        background: Color::Rgb(26, 27, 38),
        selection: Some((Color::Rgb(192, 202, 245), Color::Rgb(51, 70, 124))),
        accent: Color::Rgb(122, 162, 247),
    };

    fn load(path: &Path) -> Option<Self> {
        let colors: Colors = toml::from_str(&fs::read_to_string(path).ok()?).ok()?;
        let selection = colors
            .selection_foreground
            .and_then(|fg| fg.parse().ok())
            .zip(colors.selection_background.and_then(|bg| bg.parse().ok()));
        Some(Self {
            foreground: colors.foreground.parse().ok()?,
            background: colors.background.parse().ok()?,
            selection,
            accent: colors
                .accent
                .and_then(|color| color.parse().ok())
                .or_else(|| colors.color4.and_then(|color| color.parse().ok()))
                .unwrap_or(ACCENT),
        })
    }

    fn apply(self, frame: &mut Frame) {
        // Popup clears reset cells, so apply fallback colors after every widget has rendered.
        for cell in &mut frame.buffer_mut().content {
            if cell.fg == Color::Reset
                && cell.bg == Color::Reset
                && cell.modifier.contains(Modifier::REVERSED)
                && let Some((fg, bg)) = self.selection
            {
                cell.modifier.remove(Modifier::REVERSED);
                cell.set_fg(fg).set_bg(bg);
            } else {
                if cell.fg == Color::Reset {
                    cell.set_fg(self.foreground);
                } else if cell.fg == ACCENT {
                    cell.set_fg(self.accent);
                }
                if cell.bg == Color::Reset {
                    cell.set_bg(self.background);
                }
            }
        }
    }
}

fn watch() -> Option<Receiver<Option<Palette>>> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())?;
    let path = home.join(".config/omarchy/current/theme/colors.toml");
    let (send, receive) = mpsc::sync_channel(1);
    thread::spawn(move || {
        while send.send(Palette::load(&path)).is_ok() {
            thread::sleep(Duration::from_secs(1));
        }
    });
    Some(receive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn background(settings: &mut Settings) -> Color {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| settings.draw(frame)).unwrap();
        terminal.backend().buffer().content()[0].bg
    }

    #[test]
    fn defaults_to_tokyo_night_and_cancel_keeps_it() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut settings = Settings::load(Some(dir.path().to_owned()));
        assert_eq!(background(&mut settings), Color::Rgb(26, 27, 38));

        for key in [KeyCode::F(4), KeyCode::Down, KeyCode::Esc] {
            settings.key(key);
        }
        assert_eq!(background(&mut settings), Color::Rgb(26, 27, 38));
        assert!(!dir.path().join("theme").exists());
    }

    #[test]
    fn saving_terminal_default_recolors_and_survives_restart() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut settings = Settings::load(Some(dir.path().to_owned()));
        for key in [KeyCode::F(4), KeyCode::Down, KeyCode::Down, KeyCode::Enter] {
            settings.key(key);
        }
        assert_eq!(background(&mut settings), Color::Reset);

        let mut restarted = Settings::load(Some(dir.path().to_owned()));
        assert_eq!(background(&mut restarted), Color::Reset);
    }
}
