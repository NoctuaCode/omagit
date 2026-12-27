use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use toml_edit::{DocumentMut, Item, Table, Value};

use crate::desktop::{BorderStyle, PaletteOverrides, Theme, parse_rgb};

pub(crate) mod keymap;

const DEFAULT_CONFIG: &str = include_str!("../defaults/config.toml");

const DEFAULT_PREFIX: char = 'b';

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settings {
    pub transparent: bool,
    pub stacked: bool,
    pub prefix: char,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            transparent: false,
            stacked: false,
            prefix: DEFAULT_PREFIX,
        }
    }
}

impl Settings {
    #[cfg(test)]
    pub fn load(path: &Path) -> io::Result<Self> {
        let table = load(path)?;
        Self::from_table(&table)
    }

    pub(crate) fn load_with_appearance(path: &Path) -> io::Result<(Self, io::Result<Theme>)> {
        let table = load(path)?;
        Ok((Self::from_table(&table)?, appearance(&table, path)))
    }

    fn from_table(table: &Table) -> io::Result<Self> {
        Ok(Self {
            transparent: boolean(table, "appearance", "transparent")?.unwrap_or_default(),
            stacked: boolean(table, "layout", "stacked")?.unwrap_or_default(),
            prefix: prefix(table)?,
        })
    }

    pub fn save(self, path: &Path, previous: Self) -> io::Result<()> {
        let (mut table, previous) = match read(path)? {
            Some(table) => (table, previous),
            None => (
                DEFAULT_CONFIG.parse().expect("valid built-in settings"),
                Self::default(),
            ),
        };
        prefix(&table)?;
        for (section, key, value, changed) in [
            (
                "appearance",
                "transparent",
                self.transparent,
                self.transparent != previous.transparent,
            ),
            (
                "layout",
                "stacked",
                self.stacked,
                self.stacked != previous.stacked,
            ),
        ] {
            let existing = boolean(&table, section, key)?;
            if existing.is_none() || changed {
                let section = table
                    .entry(section)
                    .or_insert_with(toml_edit::table)
                    .as_table_like_mut()
                    .expect("validated settings section");
                let mut next = Value::from(value);
                if let Some(current) = section.get_mut(key) {
                    let current = current.as_value_mut().expect("validated boolean");
                    std::mem::swap(current.decor_mut(), next.decor_mut());
                    *current = next;
                } else {
                    section.insert(key, Item::Value(next));
                }
            }
        }
        write(path, &table.to_string(), true)
    }
}

fn load(path: &Path) -> io::Result<DocumentMut> {
    if let Some(table) = read(path)? {
        return Ok(table);
    }
    write(path, DEFAULT_CONFIG, false)?;
    Ok(DEFAULT_CONFIG.parse().expect("valid built-in settings"))
}

fn appearance(table: &Table, path: &Path) -> io::Result<Theme> {
    let string = |key| {
        setting(table, "appearance", key)?
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| invalid(format!("appearance.{key} must be a string")))
            })
            .transpose()
    };
    let style = string("borders")?.unwrap_or("plain");
    let rounded = match string("border_corners")?.unwrap_or("square") {
        "square" => false,
        "rounded" => true,
        _ => {
            return Err(invalid(
                "appearance.border_corners must be square or rounded",
            ));
        }
    };
    let borders = match (style, rounded) {
        ("plain", false) => BorderStyle::Plain,
        ("plain", true) => BorderStyle::Rounded,
        ("dashed", false) => BorderStyle::Dashed,
        ("dashed", true) => BorderStyle::RoundedDashed,
        ("double", false) => BorderStyle::Double,
        ("thick", false) => BorderStyle::Thick,
        ("none", _) => BorderStyle::None,
        ("double" | "thick", true) => {
            return Err(invalid(
                "appearance.border_corners can only round plain or dashed lines",
            ));
        }
        _ => {
            return Err(invalid(
                "appearance.borders must be plain, double, thick, dashed, or none",
            ));
        }
    };

    let mut overrides = PaletteOverrides::default();
    if let Some(colors) = setting(table, "appearance", "colors")? {
        let colors = colors
            .as_table_like()
            .ok_or_else(|| invalid("appearance.colors must be a table"))?;
        for (key, value) in colors.iter() {
            let color = value.as_str().and_then(parse_rgb).ok_or_else(|| {
                invalid(format!(
                    "appearance.colors.{key:?} must be a \"#RRGGBB\" color"
                ))
            })?;
            if !overrides.set(key, color) {
                return Err(invalid(format!("unknown appearance.colors role {key:?}")));
            }
        }
    }

    let colors_file = string("colors_file")?;
    match string("theme")?.unwrap_or("omarchy") {
        "custom" => {
            let file = colors_file
                .filter(|file| !file.trim().is_empty())
                .ok_or_else(|| {
                    invalid("appearance.theme = \"custom\" requires appearance.colors_file")
                })?;
            let file = path.parent().unwrap_or_else(|| Path::new("")).join(file);
            Theme::custom(&file, borders, overrides)
        }
        "omarchy" | "builtin" if colors_file.is_some() => Err(invalid(
            "appearance.colors_file requires appearance.theme = \"custom\"",
        )),
        "omarchy" => Ok(Theme::omarchy(borders, overrides)),
        "builtin" => Ok(Theme::builtin(borders, overrides)),
        _ => Err(invalid("appearance.theme must be omarchy, builtin, or custom")),
    }
}

fn read(path: &Path) -> io::Result<Option<DocumentMut>> {
    match fs::read_to_string(path) {
        Ok(text) => text.parse().map(Some).map_err(|_| invalid("invalid TOML")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn prefix(table: &Table) -> io::Result<char> {
    setting(table, "keys", "prefix")?.map_or(Ok(DEFAULT_PREFIX), parse_prefix)
}

fn parse_prefix(value: &Item) -> io::Result<char> {
    if let Some((modifier, key)) = value.as_str().and_then(|text| text.split_at_checked(5))
        && (modifier.eq_ignore_ascii_case("ctrl-") || modifier.eq_ignore_ascii_case("ctrl+"))
        && let [key] = key.as_bytes()
        && key.is_ascii_alphabetic()
    {
        let key = char::from(key.to_ascii_lowercase());
        // Ctrl+C/D/U already have actions; terminals decode Ctrl+I/M as Tab/Enter.
        if !matches!(key, 'c' | 'd' | 'i' | 'm' | 'u') {
            return Ok(key);
        }
    }
    Err(invalid(
        "keys.prefix must be Ctrl plus a letter other than C, D, I, M or U",
    ))
}

fn boolean(table: &Table, section: &str, key: &str) -> io::Result<Option<bool>> {
    setting(table, section, key)?
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| invalid(format!("{section}.{key} must be a boolean")))
        })
        .transpose()
}

fn setting<'a>(table: &'a Table, section: &str, key: &str) -> io::Result<Option<&'a Item>> {
    let Some(value) = table.get(section) else {
        return Ok(None);
    };
    let table = value
        .as_table_like()
        .ok_or_else(|| invalid(format!("{section} must be a table")))?;
    Ok(table.get(key))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn write(path: &Path, contents: &str, replace: bool) -> io::Result<()> {
    // Replace the target, not a symlink managed by the user's dotfiles.
    let target = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => Some(path.canonicalize()?),
        Ok(_) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let path = target.as_deref().unwrap_or(path);
    let mut directory = fs::DirBuilder::new();
    directory.recursive(true);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        directory.mode(0o700);
        options.mode(0o600);
    }
    directory.create(path.parent().expect("settings file has a parent"))?;
    let temporary = path.with_extension(format!("toml.{}.tmp", std::process::id()));
    let mut file = options.open(&temporary)?;
    let result = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| {
        if replace {
            fs::rename(&temporary, path)
        } else {
            fs::hard_link(&temporary, path)
        }
    });
    if !replace || result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod appearance_tests {
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::Color,
        widgets::{Borders, Paragraph, Widget},
    };

    use super::*;
    use crate::desktop::Palette;

    #[test]
    fn rejects_invalid_appearance_values() {
        for (settings, diagnostic) in [
            ("theme = \"typo\"", "appearance.theme"),
            ("theme = \"custom\"", "appearance.colors_file"),
            ("colors_file = \"colors.toml\"", "appearance.theme"),
            ("borders = \"invalid\"", "appearance.borders"),
            ("borders = true", "appearance.borders"),
            ("border_corners = 5", "appearance.border_corners"),
            (
                "borders = \"double\"\nborder_corners = \"rounded\"",
                "can only round plain or dashed",
            ),
            ("colors = { foreground = \"#12345z\" }", "foreground"),
            ("colors = { foreground = 42 }", "foreground"),
            (
                "colors = { typo = \"#010203\" }",
                "unknown appearance.colors role",
            ),
        ] {
            let text = format!("[appearance]\n{settings}");
            let config: DocumentMut = text.parse().unwrap();
            let error = appearance(&config, Path::new("config.toml")).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains(diagnostic), "{settings}: {error}");
        }
    }

    #[test]
    fn loads_custom_colors_relative_to_config_or_from_an_absolute_path() {
        use std::{
            path::PathBuf,
            time::{SystemTime, UNIX_EPOCH},
        };

        struct TestDirectory(PathBuf);

        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "omagit-appearance-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let root = TestDirectory(root);
        let config_path = root.0.join("config.toml");
        let colors_path = root.0.join("custom-colors.toml");
        fs::write(
            &colors_path,
            r##"
                foreground = "#a0b0c0"
                background = "#010203"
                color1 = "#ff7070"
                color2 = "#70ff70"
                color3 = "#ffff70"
                color4 = "#7070ff"
                color7 = "#aabbcc"
            "##,
        )
        .unwrap();

        for file in [Path::new("custom-colors.toml"), colors_path.as_path()] {
            let file = Value::from(file.to_str().unwrap());
            let text = format!(
                "[appearance]\ntheme = \"custom\"\ncolors_file = {file}\n[appearance.colors]\naccent = \"#123456\""
            );
            fs::write(&config_path, text).unwrap();
            let (_, chosen) = Settings::load_with_appearance(&config_path).unwrap();
            let palette = chosen.unwrap().palette;
            assert_eq!(palette.background, Color::Rgb(1, 2, 3));
            assert_eq!(palette.accent, Color::Rgb(0x12, 0x34, 0x56));
        }

        fs::write(&colors_path, "color1 = 'invalid'").unwrap();
        let (_, chosen) = Settings::load_with_appearance(&config_path).unwrap();
        let error = chosen.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let message = error.to_string();
        assert!(message.contains("custom-colors.toml") && message.contains("color1"));
    }

    #[test]
    fn renders_selected_line_and_corner_glyphs_without_adding_sides() {
        let config: DocumentMut = r#"
            [appearance]
            theme = "builtin"
            borders = "dashed"
            border_corners = "rounded"
        "#
        .parse()
        .unwrap();
        let palette = appearance(&config, Path::new("config.toml"))
            .unwrap()
            .palette;
        assert_eq!(palette.background, Palette::default().background);
        let area = Rect::new(0, 0, 8, 4);
        let mut buffer = Buffer::empty(area);
        palette
            .block(Borders::TOP | Borders::LEFT)
            .render(area, &mut buffer);
        assert_eq!(buffer[(0, 0)].symbol(), "╭");
        assert_eq!(buffer[(2, 0)].symbol(), "╌");
        assert_eq!(buffer[(0, 1)].symbol(), "╎");
        assert_eq!(buffer[(7, 1)].symbol(), " ");
        assert_eq!(buffer[(1, 3)].symbol(), " ");
    }

    #[test]
    fn borderless_block_keeps_full_width_and_reserves_both_titles() {
        let config: DocumentMut = "[appearance]\ntheme = \"builtin\"\nborders = \"none\""
            .parse()
            .unwrap();
        let palette = appearance(&config, Path::new("config.toml"))
            .unwrap()
            .palette;
        let area = Rect::new(0, 0, 4, 3);
        let mut buffer = Buffer::empty(area);
        let block = palette
            .block(Borders::ALL)
            .title("Top!")
            .title_bottom("Help");
        Paragraph::new("Body").block(block).render(area, &mut buffer);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert_eq!(text, "Top!BodyHelp");
    }
}
