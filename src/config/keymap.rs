use std::{borrow::Cow, collections::HashMap, io, path::Path};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use toml_edit::Item;

use super::{invalid, parse_prefix, read, write};

const DEFAULT_KEYMAP: &str = include_str!("../../defaults/keymap.toml");

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Chord(KeyCode, KeyModifiers);

impl Chord {
    fn normalize(code: KeyCode, modifiers: KeyModifiers) -> Self {
        match code {
            KeyCode::BackTab => Self(code, modifiers | KeyModifiers::SHIFT),
            KeyCode::Tab if modifiers.contains(KeyModifiers::SHIFT) => {
                Self(KeyCode::BackTab, modifiers)
            }
            KeyCode::Char(ch) => {
                let ch = if modifiers.contains(KeyModifiers::SHIFT) {
                    ch.to_ascii_uppercase()
                } else {
                    ch
                };
                let modifiers = if modifiers.difference(KeyModifiers::SHIFT).is_empty() {
                    KeyModifiers::NONE
                } else {
                    modifiers
                };
                Self(KeyCode::Char(ch), modifiers)
            }
            _ => Self(code, modifiers),
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let mut key = text.trim();
        let mut modifiers = KeyModifiers::NONE;
        while let Some((name, rest)) = key.split_once('+').filter(|(name, _)| !name.is_empty()) {
            let modifier = match name.to_ascii_lowercase().as_str() {
                "ctrl" => KeyModifiers::CONTROL,
                "alt" => KeyModifiers::ALT,
                "shift" => KeyModifiers::SHIFT,
                _ => return None,
            };
            if modifiers.contains(modifier) {
                return None;
            }
            modifiers.insert(modifier);
            key = rest;
        }
        let mut chars = key.chars();
        let code = match (chars.next(), chars.next()) {
            (Some(ch), None) if !ch.is_control() => KeyCode::Char(
                if modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !modifiers.contains(KeyModifiers::SHIFT)
                {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                },
            ),
            _ => match key.to_ascii_lowercase().as_str() {
                "esc" => KeyCode::Esc,
                "enter" => KeyCode::Enter,
                "tab" => KeyCode::Tab,
                "space" => KeyCode::Char(' '),
                "backspace" => KeyCode::Backspace,
                "delete" => KeyCode::Delete,
                "insert" => KeyCode::Insert,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "pgup" => KeyCode::PageUp,
                "pgdn" => KeyCode::PageDown,
                "up" | "↑" => KeyCode::Up,
                "down" | "↓" => KeyCode::Down,
                "left" | "←" => KeyCode::Left,
                "right" | "→" => KeyCode::Right,
                name => KeyCode::F(
                    name.strip_prefix('f')?
                        .parse::<u8>()
                        .ok()
                        .filter(|n| (1..=24).contains(n))?,
                ),
            },
        };
        Some(Self::normalize(code, modifiers))
    }

    fn label(self) -> String {
        let Self(code, modifiers) = self;
        let mut label = String::new();
        for (modifier, name) in [
            (KeyModifiers::CONTROL, "Ctrl+"),
            (KeyModifiers::ALT, "Alt+"),
            (KeyModifiers::SHIFT, "Shift+"),
        ] {
            if modifiers.contains(modifier) {
                label.push_str(name);
            }
        }
        match code {
            KeyCode::Char(' ') => label.push_str("Space"),
            KeyCode::Char(ch) => label.push(if modifiers.is_empty() {
                ch
            } else {
                ch.to_ascii_uppercase()
            }),
            KeyCode::BackTab => label.push_str("Tab"),
            KeyCode::Esc => label.push_str("Esc"),
            KeyCode::PageUp => label.push_str("PgUp"),
            KeyCode::PageDown => label.push_str("PgDn"),
            _ => label.push_str(&code.to_string()),
        }
        label
    }
}

#[derive(Default)]
pub(crate) struct Bindings {
    replacements: HashMap<Chord, Vec<Chord>>,
    dispatch: HashMap<Chord, Chord>,
}

impl Bindings {
    fn parse(section: &str, item: &Item) -> io::Result<Self> {
        let mut bindings = Self::default();
        let table = item
            .as_table_like()
            .ok_or_else(|| invalid(format!("{section} must be a table")))?;
        for (name, value) in table.iter() {
            let logical = Chord::parse(name)
                .ok_or_else(|| invalid(format!("{section}: invalid original key {name:?}")))?;
            if section == "after_prefix"
                && !matches!(
                    logical,
                    Chord(
                        KeyCode::Char('t' | 'T' | 'y' | 'r' | 'p' | '?') | KeyCode::Esc,
                        KeyModifiers::NONE
                    )
                )
            {
                return Err(invalid(format!("{section}: no shortcut for {name:?}")));
            }
            let mut keys = Vec::new();
            let mut add = |value: Option<&str>| {
                let physical = value
                    .and_then(Chord::parse)
                    .ok_or_else(|| invalid(format!("{section}.{name}: expected a valid key")))?;
                if bindings.dispatch.insert(physical, logical).is_some() {
                    return Err(invalid(format!(
                        "{section}: {} is assigned more than once",
                        physical.label()
                    )));
                }
                keys.push(physical);
                Ok(())
            };
            if let Some(array) = value.as_array() {
                for value in array {
                    add(value.as_str())?;
                }
            } else {
                add(value.as_str())?;
            }
            if bindings.replacements.insert(logical, keys).is_some() {
                return Err(invalid(format!(
                    "{section}.{name}: original key is listed more than once"
                )));
            }
        }
        Ok(bindings)
    }

    pub(crate) fn remap(&self, mut key: KeyEvent) -> Option<KeyEvent> {
        if self.is_default() {
            return Some(key);
        }
        let chord = Chord::normalize(key.code, key.modifiers);
        if let Some(&Chord(code, modifiers)) = self.dispatch.get(&chord) {
            key.code = code;
            key.modifiers = modifiers;
            Some(key)
        } else {
            (!self.replacements.contains_key(&chord)).then_some(key)
        }
    }

    pub(crate) fn is_default(&self) -> bool {
        self.replacements.is_empty()
    }

    pub(crate) fn caption<'a>(&self, defaults: &'a str) -> Cow<'a, str> {
        self.caption_without(defaults, None)
    }

    fn caption_without<'a>(&self, defaults: &'a str, reserved: Option<Chord>) -> Cow<'a, str> {
        if self.is_default() && reserved.is_none() {
            return Cow::Borrowed(defaults);
        }
        let mut keys = Vec::new();
        let mut changed = false;
        for part in defaults.split(" / ") {
            let chords: &[&str] = match part {
                "↑↓" => &["Up", "Down"],
                "j/k" => &["j", "k"],
                _ => std::slice::from_ref(&part),
            };
            for name in chords {
                let Some(chord) = Chord::parse(name) else {
                    keys.push(Cow::Borrowed(*name));
                    continue;
                };
                if let Some(replacements) = self.replacements.get(&chord) {
                    changed = true;
                    keys.extend(
                        replacements
                            .iter()
                            .filter(|&&key| Some(key) != reserved)
                            .map(|key| Cow::Owned(key.label())),
                    );
                } else if self.dispatch.contains_key(&chord) || Some(chord) == reserved {
                    changed = true;
                } else {
                    keys.push(Cow::Borrowed(*name));
                }
            }
        }
        if changed {
            Cow::Owned(keys.join(" / "))
        } else {
            Cow::Borrowed(defaults)
        }
    }
}

#[derive(Default)]
pub(crate) struct Keymap {
    prefix: Option<char>,
    pub(crate) direct: Bindings,
    pub(crate) after_prefix: Bindings,
}

impl Keymap {
    pub(crate) fn load(path: &Path, legacy_prefix: char) -> io::Result<Self> {
        let Some(table) = read(path)? else {
            write(path, DEFAULT_KEYMAP, false)?;
            return Ok(Self::default());
        };
        for (name, _) in table.iter() {
            if !matches!(name, "prefix" | "direct" | "after_prefix") {
                return Err(invalid(format!("unknown keymap setting {name:?}")));
            }
        }
        let prefix = table.get("prefix").map(parse_prefix).transpose()?;
        let map = |section| {
            table
                .get(section)
                .map(|item| Bindings::parse(section, item))
                .transpose()
                .map(Option::unwrap_or_default)
        };
        let direct = map("direct")?;
        let after_prefix = map("after_prefix")?;
        let prefix_key = Chord(
            KeyCode::Char(prefix.unwrap_or(legacy_prefix)),
            KeyModifiers::CONTROL,
        );
        if direct.dispatch.contains_key(&prefix_key) {
            return Err(invalid(format!(
                "direct: {} is reserved for the prefix",
                prefix_key.label()
            )));
        }
        Ok(Self {
            prefix,
            direct,
            after_prefix,
        })
    }

    pub(crate) fn prefix(&self, legacy_prefix: char) -> char {
        self.prefix.unwrap_or(legacy_prefix)
    }

    pub(crate) fn direct_caption<'a>(
        &self,
        defaults: &'a str,
        legacy_prefix: char,
    ) -> Cow<'a, str> {
        let prefix = self.prefix(legacy_prefix);
        self.direct.caption_without(
            defaults,
            Some(Chord(KeyCode::Char(prefix), KeyModifiers::CONTROL)),
        )
    }
}
