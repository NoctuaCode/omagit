use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use ratatui::style::Color;
use serde_yaml_ng::{Mapping, Value};

#[derive(Clone, Copy, PartialEq)]
pub struct Palette {
    pub foreground: Color,
    pub background: Color,
    pub accent: Color,
    pub red: Color,
    pub green: Color,
    pub yellow: Color,
    pub orange: Color,
    pub muted: Color,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            foreground: Color::Rgb(192, 202, 245),
            background: Color::Rgb(26, 27, 38),
            accent: Color::Rgb(122, 162, 247),
            red: Color::Rgb(247, 118, 142),
            green: Color::Rgb(158, 206, 106),
            yellow: Color::Rgb(224, 175, 104),
            orange: Color::Rgb(255, 158, 100),
            muted: Color::Rgb(126, 135, 167),
        }
    }
}

pub(crate) fn config_home() -> Option<PathBuf> {
    xdg_config().or_else(home_config)
}

impl Palette {
    pub(crate) fn surface(self, transparent: bool) -> Color {
        if transparent {
            Color::Reset
        } else {
            self.background
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let colors = toml_edit::Document::parse(text).ok()?;
        let color = |key: &str| {
            let hex = colors.get(key)?.as_str()?.strip_prefix('#')?;
            if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok().map(Color::from_u32)
        };
        let red = color("color1")?;
        let yellow = color("color3")?;
        Some(Self {
            foreground: color("foreground")?,
            background: color("background")?,
            accent: color(if colors.contains_key("accent") {
                "accent"
            } else {
                "color4"
            })?,
            red,
            green: color("color2")?,
            yellow,
            // Omarchy themes have no orange slot: take red's warmth and the green between red and yellow.
            orange: match (red, yellow) {
                (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
                    Color::Rgb(r1.max(r2), g1.midpoint(g2), b1.min(b2))
                }
                _ => yellow,
            },
            muted: color(if colors.contains_key("color8") {
                "color8"
            } else {
                "color7"
            })?,
        })
    }
}

/// Blends `weight`/255 of `over` into `base`; non-RGB colors keep `base`.
pub fn mix(base: Color, over: Color, weight: u8) -> Color {
    let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (base, over) else {
        return base;
    };
    let blend = |a: u8, b: u8| {
        ((u16::from(a) * u16::from(255 - weight) + u16::from(b) * u16::from(weight)) / 255) as u8
    };
    Color::Rgb(blend(r1, r2), blend(g1, g2), blend(b1, b2))
}

pub struct Theme {
    pub palette: Palette,
    path: Option<PathBuf>,
}

impl Theme {
    pub fn new() -> Self {
        let mut theme = Self {
            palette: Palette::default(),
            path: xdg_config()
                .or_else(home_config)
                .map(|base| base.join("omarchy/current/theme/colors.toml")),
        };
        theme.refresh();
        theme
    }

    pub fn refresh(&mut self) -> bool {
        // Reopen the unresolved path so directory replacements and symlink switches are visible.
        let Some(next) = self
            .path
            .as_deref()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| Palette::parse(&text))
        else {
            return false;
        };
        let changed = self.palette != next;
        self.palette = next;
        changed
    }
}

fn directory(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn xdg_config() -> Option<PathBuf> {
    directory("XDG_CONFIG_HOME").filter(|base| base.is_absolute())
}

fn home_config() -> Option<PathBuf> {
    directory("HOME")
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".config"))
}

pub(crate) fn glab_config() -> Option<PathBuf> {
    if let Some(base) = directory("GLAB_CONFIG_DIR") {
        return Some(base.join("config.yml"));
    }
    let system = directory("XDG_CONFIG_DIRS").unwrap_or_else(|| PathBuf::from("/etc/xdg"));
    home_config()
        .into_iter()
        .chain(xdg_config())
        .chain(env::split_paths(system.as_os_str()))
        .filter(|base| base.is_absolute())
        .map(|base| base.join("glab-cli/config.yml"))
        .find(|path| path.is_file())
}

#[expect(dead_code, reason = "retained for hosted project discovery")]
pub fn hosts() -> BTreeSet<String> {
    let gh = directory("GH_CONFIG_DIR")
        .or_else(|| {
            xdg_config()
                .or_else(home_config)
                .map(|base| base.join("gh"))
        })
        .map(|base| base.join("hosts.yml"));
    let mut hosts = BTreeSet::new();
    for (path, gitlab) in [(gh, false), (glab_config(), true)] {
        let Some(mut config) = path
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_yaml_ng::from_slice::<Mapping>(&bytes).ok())
        else {
            continue;
        };
        if gitlab {
            let Some(Value::Mapping(per_host)) = config.swap_remove("hosts") else {
                continue;
            };
            config = per_host;
        }
        // Return only host keys; values and parser diagnostics can contain credentials.
        for key in config.into_keys() {
            if let Value::String(mut host) = key
                && host.bytes().any(|byte| byte.is_ascii_alphanumeric())
                && host.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']')
                })
            {
                host.make_ascii_lowercase();
                hosts.insert(host);
            }
        }
    }
    hosts
}

pub fn copy_path(path: &Path) -> io::Result<()> {
    copy_bytes(path.as_os_str().as_encoded_bytes())
}

pub fn copy_text(text: &str) -> io::Result<()> {
    copy_bytes(text.as_bytes())
}

fn copy_bytes(bytes: &[u8]) -> io::Result<()> {
    let candidates: [(&str, &str, &[&str]); 3] = [
        ("WAYLAND_DISPLAY", "wl-copy", &["--type", "text/plain"]),
        ("DISPLAY", "xclip", &["-selection", "clipboard"]),
        ("DISPLAY", "xsel", &["--clipboard", "--input"]),
    ];
    for (display, program, args) in candidates {
        if env::var_os(display).is_none_or(|value| value.is_empty()) {
            continue;
        }
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let written = child.stdin.take().expect("piped stdin").write_all(bytes);
        if child.wait().is_ok_and(|status| status.success()) && written.is_ok() {
            return Ok(());
        }
    }
    Err(io::Error::other(
        "Clipboard unavailable. Use wl-copy on Wayland or xclip/xsel on X11.",
    ))
}
