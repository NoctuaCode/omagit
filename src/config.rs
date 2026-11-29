use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Config {
    pub projects: Projects,
    pub diff: Diff,
    pub providers: std::collections::BTreeMap<String, ProviderProfile>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct ProviderProfile {
    pub kind: String,
    pub host: String,
    #[serde(default)]
    pub token_env: String,
}

#[derive(Deserialize)]
#[serde(default)]
pub(crate) struct Projects {
    pub roots: Vec<PathBuf>,
    pub scan_depth: usize,
}

impl Default for Projects {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            scan_depth: 2,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Diff {
    pub layout: DiffLayout,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DiffLayout {
    #[default]
    SideBySide,
    Unified,
}

pub(crate) fn directory() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
        .map(|base| base.join("sindri"))
}

pub(crate) fn path() -> Option<PathBuf> {
    directory().map(|dir| dir.join("config.toml"))
}

impl Config {
    pub(crate) fn load() -> io::Result<Self> {
        let Some(path) = path() else {
            return Ok(Self::default());
        };
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }
}

impl Projects {
    pub(crate) fn discover(&self, launch: &Path) -> Vec<PathBuf> {
        self.discover_with_current(launch, None)
    }

    pub(crate) fn discover_with_current(
        &self,
        launch: &Path,
        current: Option<&Path>,
    ) -> Vec<PathBuf> {
        let mut queue: Vec<_> = if self.roots.is_empty() {
            vec![(launch.to_owned(), 0)]
        } else {
            self.roots
                .iter()
                .map(|root| (launch.join(root), 0))
                .collect()
        };
        if let Some(root) = current
            && !queue.iter().any(|(path, _)| path == root)
        {
            queue.push((root.to_owned(), 0));
        }
        let mut projects = BTreeSet::new();
        while let Some((dir, depth)) = queue.pop() {
            if !fs::symlink_metadata(&dir).is_ok_and(|entry| entry.is_dir()) {
                continue;
            }
            if dir.join(".git").exists()
                && let Ok(Some(root)) = crate::status::root(&dir)
                && fs::canonicalize(&dir).is_ok_and(|path| path == root)
            {
                projects.insert(root);
            }
            if depth < self.scan_depth
                && let Ok(children) = fs::read_dir(&dir)
            {
                queue.extend(children.flatten().filter_map(|child| {
                    (child.file_name() != ".git"
                        && child.file_type().is_ok_and(|kind| kind.is_dir()))
                    .then(|| (child.path(), depth + 1))
                }));
            }
        }
        projects.into_iter().collect()
    }
}
