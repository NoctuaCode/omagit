use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use toml_edit::{DocumentMut, Item, Table, Value};

const DEFAULT_CONFIG: &str = "\
[appearance]
# Use the terminal's background (and its transparency, if enabled). Toggle with prefix then T.
transparent = false

[layout]
# Show the diff panes one above the other instead of side by side. Toggle with prefix then t.
stacked = false

[keys]
# Press this before a secondary shortcut. Use Ctrl plus a letter other than C, D, I, M or U.
prefix = \"ctrl-b\"
";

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
    pub fn load(path: &Path) -> io::Result<Self> {
        let Some(table) = read(path)? else {
            write(path, DEFAULT_CONFIG, false)?;
            return Ok(Self::default());
        };
        Ok(Self {
            transparent: boolean(&table, "appearance", "transparent")?.unwrap_or_default(),
            stacked: boolean(&table, "layout", "stacked")?.unwrap_or_default(),
            prefix: prefix(&table)?,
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

fn read(path: &Path) -> io::Result<Option<DocumentMut>> {
    match fs::read_to_string(path) {
        Ok(text) => text.parse().map(Some).map_err(|_| invalid("invalid TOML")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn prefix(table: &Table) -> io::Result<char> {
    let Some(value) = setting(table, "keys", "prefix")? else {
        return Ok(DEFAULT_PREFIX);
    };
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
