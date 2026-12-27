use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use serde_json::Value;

mod github;
mod github_catalog;
mod gitlab;
mod gitlab_catalog;
pub(crate) mod pipeline;
mod servers;
pub(crate) mod settings;
mod transport;

pub(super) use servers::discover_servers;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    Open,
    Closed,
    Merged,
}

pub(super) struct Summary {
    pub number: u64,
    pub title: String,
    pub draft: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Request {
    pub number: u64,
    pub identity: String,
    pub title: String,
    pub author: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: RequestStatus,
    pub source: String,
    pub target: String,
    pub draft: bool,
    pub head: String,
    pub diff_version: Vec<String>,
    pub description: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RequestStatus {
    Open,
    Closed,
    Merged,
    Locked,
    #[default]
    Unknown,
}

impl RequestStatus {
    pub fn label(self, draft: bool) -> &'static str {
        match self {
            Self::Open if draft => "Draft",
            Self::Open => "Open",
            Self::Closed => "Closed",
            Self::Merged => "Merged",
            Self::Locked => "Locked",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone)]
pub(super) struct Account {
    pub id: u64,
    pub name: String,
}

pub(super) struct Details {
    pub request: Arc<Request>,
    pub ci: String,
    pub threads: Vec<Thread>,
    pub files: Vec<DiffFile>,
    pub warning: String,
}

pub(super) struct Thread {
    pub id: String,
    pub anchor: Option<Anchor>,
    pub inline: bool,
    pub resolvable: bool,
    pub resolved: bool,
    pub outdated: bool,
    pub notes: Vec<Note>,
}

pub(super) struct Note {
    pub author: String,
    pub body: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Side {
    Old,
    #[default]
    New,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Anchor {
    pub old_path: String,
    pub new_path: String,
    pub side: Side,
    pub line: usize,
    pub other: Option<usize>,
}

pub(super) struct DiffFile {
    pub old_path: String,
    pub new_path: String,
    pub patch: String,
}

#[derive(Clone)]
pub(super) struct DraftComment {
    pub body: String,
    pub anchor: Option<Anchor>,
}

#[derive(Clone)]
pub(super) enum Mutation {
    Approve,
    Merge,
    Draft(bool),
    Close,
    Assign(String),
    Description(String),
    AutoMerge,
    Resolve(String),
    Comment(DraftComment),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Forge {
    Github,
    Gitlab,
}

pub(super) struct Repository {
    pub path: String,
    pub count: Option<u64>,
}

pub(crate) struct RemoteBranch {
    pub(crate) name: String,
    pub(crate) tip: String,
    pub(crate) protected: Option<bool>,
}

#[derive(Clone, PartialEq, Eq)]
enum Auth {
    Cli,
    Token(Arc<str>),
    Pinned {
        secret: Arc<str>,
        gitlab_base: Option<String>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Server {
    host: String,
    forge: Forge,
    name: Option<Arc<str>>,
    auth: Auth,
}

struct Local {
    root: PathBuf,
    remote: String,
    remote_path: String,
    web_remote: bool,
}

#[derive(Clone)]
pub(crate) struct Project {
    server: Server,
    path: String,
    local: Option<Arc<Local>>,
}

impl std::ops::Deref for Project {
    type Target = Server;

    fn deref(&self) -> &Server {
        &self.server
    }
}

impl Project {
    pub fn discover(root: &Path) -> io::Result<Self> {
        let mut git = git(root);
        let remotes = utf8(output(git.args(["remote"]).output()?)?)?;
        let configured = git_setting(root, "omagit.reviewRemote")?;
        let mut names = remotes.lines();
        let remote = if let Some(configured) = configured.as_deref() {
            remotes.lines().find(|&name| name == configured)
        } else if remotes.lines().any(|name| name == "origin") {
            Some("origin")
        } else {
            names.next().filter(|_| names.next().is_none())
        }
        .ok_or_else(|| io::Error::other("Set omagit.reviewRemote to a hosted Git remote."))?;
        let (host, mut path, web_remote) = remote_project(root, remote)?;
        let configured_forge = match git_setting(root, "omagit.reviewProvider")?.as_deref() {
            Some("github") => Some(Forge::Github),
            Some("gitlab") => Some(Forge::Gitlab),
            None => None,
            Some(_) => {
                return Err(io::Error::other(
                    "omagit.reviewProvider must be github or gitlab.",
                ));
            }
        };
        let (servers, _) = discover_servers();
        let server = checkout_server(host, configured_forge, &servers);
        let remote_path = path.clone();
        if server.forge == Forge::Gitlab
            && web_remote
            && let Some(prefix) = servers::gitlab_subfolder(&server.host)
            && let Some(stripped) = path.strip_prefix(&format!("{prefix}/"))
            && valid_path(stripped)
        {
            path = stripped.into();
        }
        if !server.forge.valid_project_path(&path) {
            return Err(io::Error::other(
                "The review remote must point to a hosted GitHub or GitLab project.",
            ));
        }
        Ok(Self {
            server,
            path,
            local: Some(Arc::new(Local {
                root: root.into(),
                remote: remote.into(),
                remote_path,
                web_remote,
            })),
        })
    }

    pub(crate) fn clone_into(&self, destination: &Path) -> io::Result<()> {
        match destination.symlink_metadata() {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "The clone destination already exists.",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.server
            .pin(&self.path)?
            .clone_repository(&self.path, destination)
    }

    pub fn identity(&self) -> String {
        format!("{}/{}", self.host, self.path)
    }

    pub fn scope_label(&self) -> String {
        format!("{} · {}", self.identity(), self.server.profile())
    }

    pub fn same_scope(&self, other: &Self) -> bool {
        self.path.eq_ignore_ascii_case(&other.path) && self.server == other.server
    }

    #[cfg(test)]
    pub(super) fn fixture(path: &str) -> Self {
        Server {
            host: "github.example".into(),
            forge: Forge::Github,
            name: None,
            auth: Auth::Cli,
        }
        .project(path, None)
    }

    pub(super) fn account(&self) -> io::Result<Account> {
        let user = self.api("user", "GET", None)?;
        let id = number(&user, "id")?;
        let name = match self.forge {
            Forge::Github => "login",
            Forge::Gitlab => "username",
        };
        Ok(Account {
            id,
            name: text(&user, name),
        })
    }

    pub fn pinned(&self) -> io::Result<Self> {
        Ok(Self {
            server: self.server.pin(&self.path)?,
            path: self.path.clone(),
            local: self.local.clone(),
        })
    }

    pub(super) fn validate_request(&self, request: &Request) -> io::Result<()> {
        let current = match self.forge {
            Forge::Github => self.github_identity(request.number)?,
            Forge::Gitlab => self.gitlab_identity(request.number)?,
        };
        if request.identity.is_empty() || current != request.identity {
            return Err(io::Error::other(
                "The request at this repository path changed. Refresh before staging a new action.",
            ));
        }
        Ok(())
    }

    pub fn marker(&self) -> &'static str {
        match self.forge {
            Forge::Github => "#",
            Forge::Gitlab => "!",
        }
    }

    pub(crate) fn remote_branches(&self) -> io::Result<Vec<RemoteBranch>> {
        let project = self.pinned()?;
        let (endpoint, tip_field) = match project.forge {
            // https://docs.github.com/en/rest/branches/branches#list-branches
            Forge::Github => (format!("{}/branches", project.github_repo()?), "sha"),
            // https://docs.gitlab.com/api/branches/#list-repository-branches
            Forge::Gitlab => (
                format!("projects/{}/repository/branches", encoded(&project.path)),
                "id",
            ),
        };
        let mut branches = project
            .pages(&endpoint)?
            .iter()
            .map(|branch| {
                let required = |value: &Value, field: &str| {
                    value[field]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("Branch response is missing {field}."),
                            )
                        })
                };
                Ok(RemoteBranch {
                    name: required(branch, "name")?,
                    tip: required(&branch["commit"], tip_field)?,
                    protected: branch["protected"].as_bool(),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        branches.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        branches.dedup_by(|a, b| a.name == b.name);
        Ok(branches)
    }

    pub(super) fn list(&self, filter: Filter) -> io::Result<Vec<Summary>> {
        match self.forge {
            Forge::Github => self.github_list(filter),
            Forge::Gitlab => self.gitlab_list(filter),
        }
    }

    pub(super) fn details(&self, number: u64) -> io::Result<Details> {
        match self.forge {
            Forge::Github => self.github_details(number),
            Forge::Gitlab => self.gitlab_details(number),
        }
    }

    pub(super) fn apply(&self, request: &Request, action: &Mutation) -> io::Result<()> {
        match self.forge {
            Forge::Github => self.github_apply(request, action),
            Forge::Gitlab => self.gitlab_apply(request, action),
        }
    }

    pub fn validate_text(&self, text: &str) -> io::Result<()> {
        match self.forge {
            Forge::Github => Ok(()),
            Forge::Gitlab => gitlab::reject_quick_actions(text),
        }
    }

    pub fn replaces_assignee(&self) -> bool {
        matches!(self.forge, Forge::Gitlab)
    }

    pub(super) fn check_inline_revision(&self, request: &Request) -> io::Result<()> {
        match self.forge {
            Forge::Github => self.github_check_inline_revision(request),
            Forge::Gitlab => self.gitlab_check_inline_revision(request),
        }
    }

    pub(super) fn worktree_path(&self, request: &Request) -> Option<PathBuf> {
        let prefix = match self.forge {
            Forge::Github => "pr",
            Forge::Gitlab => "mr",
        };
        Some(
            self.local
                .as_ref()?
                .root
                .join(".worktrees")
                .join(format!("{prefix}-{}", request.number)),
        )
    }

    pub(super) fn worktree(&self, request: &Request) -> io::Result<()> {
        let local = self.local.as_ref().ok_or_else(|| {
            io::Error::other("Open a checkout of this repository to create a review worktree.")
        })?;
        if remote_project(&local.root, &local.remote)?
            != (
                self.host.clone(),
                local.remote_path.clone(),
                local.web_remote,
            )
        {
            return Err(io::Error::other(
                "The review remote changed; reopen Reviews.",
            ));
        }
        if !matches!(request.head.len(), 40 | 64)
            || !request.head.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(io::Error::other("The request has no valid head commit."));
        }
        let path = self.worktree_path(request).expect("checked local checkout");
        check_worktree_path(&path)?;
        let reference = match self.forge {
            Forge::Github => format!("refs/pull/{}/head", request.number),
            Forge::Gitlab => format!("refs/merge-requests/{}/head", request.number),
        };
        output(
            git(&local.root)
                .args([
                    "fetch",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--refmap=",
                    "--",
                    &local.remote,
                    &reference,
                ])
                .output()?,
        )?;
        let fetched = utf8(output(
            git(&local.root)
                .args(["rev-parse", "--verify", "FETCH_HEAD^{commit}"])
                .output()?,
        )?)?;
        if !fetched.trim_end().eq_ignore_ascii_case(&request.head) {
            return Err(io::Error::other(
                "The request head changed; refresh before creating a worktree.",
            ));
        }
        check_worktree_path(&path)?;
        output(
            git(&local.root)
                .args(["worktree", "add", "--detach", "--"])
                .arg(path)
                .arg(&request.head)
                .output()?,
        )?;
        Ok(())
    }
}

fn checkout_server(host: String, configured_forge: Option<Forge>, servers: &[Server]) -> Server {
    let preferred = configured_forge.unwrap_or_else(|| {
        if host == "github.com" || host.ends_with(".ghe.com") {
            Forge::Github
        } else {
            Forge::Gitlab
        }
    });
    let mut matching_host = servers.iter().filter(|server| server.host == host);
    let mut cli = matching_host
        .clone()
        .filter(|server| matches!(server.auth, Auth::Cli));
    if let Some(profile) = cli.clone().find(|server| server.forge == preferred) {
        return profile.clone();
    }
    let mut forge = preferred;
    if configured_forge.is_none() {
        if let Some(alternate) = cli.next() {
            return alternate.clone();
        }
        // A token-only profile can identify the forge, but checkout discovery never selects
        // a stored token implicitly. Select that named account in Projects or Reviews instead.
        if !matching_host.clone().any(|server| server.forge == preferred)
            && let Some(profile) = matching_host.next()
        {
            forge = profile.forge;
        }
    }
    Server {
        host,
        forge,
        name: None,
        auth: Auth::Cli,
    }
}

impl Server {
    pub fn profile(&self) -> &str {
        self.name.as_deref().unwrap_or_else(|| self.forge.cli())
    }

    pub fn label(&self) -> String {
        match &self.name {
            None => format!("{} · {}", self.host, self.forge.cli()),
            Some(name) => format!("{name} · {} · {}", self.host, self.forge.cli()),
        }
    }

    pub fn project(&self, path: &str, current: Option<&Project>) -> Project {
        let local = current
            .filter(|project| {
                project.forge == self.forge
                    && project.host == self.host
                    && project.path.eq_ignore_ascii_case(path)
            })
            .and_then(|project| project.local.clone());
        Project {
            path: path.into(),
            server: self.clone(),
            local,
        }
    }

    pub(super) fn catalog(
        &self,
        filter: Option<Filter>,
        mut publish: impl FnMut(Vec<Repository>) -> bool,
    ) -> io::Result<()> {
        let pinned = self.pin("omagit/catalog")?;
        let mut publish_page = |repositories: Vec<Repository>| {
            // Provider paths are later interpolated into API endpoint segments.
            if repositories
                .iter()
                .any(|repo| !self.forge.valid_project_path(&repo.path))
            {
                return Err(io::Error::other(
                    "Provider returned an invalid repository path.",
                ));
            }
            Ok(publish(repositories))
        };
        match self.forge {
            Forge::Github => pinned.github_catalog(filter, &mut publish_page),
            Forge::Gitlab => pinned.gitlab_catalog(filter, &mut publish_page),
        }
    }
}

impl Forge {
    fn valid_project_path(self, path: &str) -> bool {
        valid_path(path) && (self == Self::Gitlab || path.split('/').count() == 2)
    }

    fn cli(self) -> &'static str {
        match self {
            Self::Github => "gh",
            Self::Gitlab => "glab",
        }
    }
}

fn valid_path(path: &str) -> bool {
    path.contains('/')
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && !matches!(segment, "." | "..")
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
}

fn check_worktree_path(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::other(
            "The review worktree needs a parent directory.",
        ));
    };
    match parent.symlink_metadata() {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(io::Error::other(
                ".worktrees must be a real directory, not a symlink.",
            ));
        }
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    match path.symlink_metadata() {
        Ok(_) => Err(io::Error::other("The review worktree path already exists.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn unchanged_description(current: Option<&str>, request: &Request) -> io::Result<()> {
    if current.unwrap_or_default() != request.description {
        return Err(io::Error::other(
            "The description changed. Refresh and edit the latest version instead.",
        ));
    }
    Ok(())
}

fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn git_setting(root: &Path, name: &str) -> io::Result<Option<String>> {
    let result = git(root).args(["config", "--get", name]).output()?;
    if result.status.code() == Some(1) {
        return Ok(None);
    }
    Ok(Some(utf8(output(result)?)?.trim_end_matches('\n').into()))
}

fn remote_project(root: &Path, remote: &str) -> io::Result<(String, String, bool)> {
    // Don't surface the remote URL, which can contain credentials.
    let result = git(root)
        .args(["remote", "get-url", "--", remote])
        .output()?;
    let url = result
        .status
        .success()
        .then(|| std::str::from_utf8(&result.stdout).ok())
        .flatten();
    url.and_then(|url| {
        parse_remote(url.trim_end_matches('\n')).map(|(host, path)| {
            (
                host,
                path,
                url.starts_with("https://") || url.starts_with("http://"),
            )
        })
    })
    .ok_or_else(|| {
        io::Error::other("The review remote must point to a hosted GitHub or GitLab project.")
    })
}

fn parse_remote(url: &str) -> Option<(String, String)> {
    let (host, path, scheme) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "ssh" | "http" | "https" | "git") {
            return None;
        }
        let (host, path) = rest.split_once('/')?;
        (host, path, scheme)
    } else {
        let (host, path) = url.split_once(':')?;
        (host, path, "ssh")
    };
    let host = host.rsplit('@').next()?;
    let host = if let Some((host, port)) = host.split_once(':') {
        if !matches!(scheme, "ssh" | "git")
            && !matches!((scheme, port), ("https", "443") | ("http", "80"))
        {
            return None;
        }
        host
    } else {
        host
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if !host.bytes().next()?.is_ascii_alphanumeric()
        || !host
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b".-".contains(&ch))
        || !valid_path(path)
    {
        return None;
    }
    let host = match host {
        "ssh.github.com" => "github.com",
        "altssh.gitlab.com" => "gitlab.com",
        _ => host,
    };
    Some((host.to_ascii_lowercase(), path.into()))
}

fn output(output: std::process::Output) -> io::Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    if error.trim().is_empty() {
        Err(io::Error::other(format!(
            "Command failed: {}",
            output.status
        )))
    } else {
        Err(io::Error::other(error.trim().to_owned()))
    }
}

fn utf8(bytes: Vec<u8>) -> io::Result<String> {
    String::from_utf8(bytes).map_err(io::Error::other)
}

fn encoded(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

fn number(value: &Value, key: &str) -> io::Result<u64> {
    value[key]
        .as_u64()
        .ok_or_else(|| io::Error::other(format!("Provider response is missing {key}.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_project_paths_cannot_use_nested_namespaces() {
        assert!(Forge::Github.valid_project_path("owner/repo"));
        assert!(!Forge::Github.valid_project_path("group/sub/repo"));
        assert!(Forge::Gitlab.valid_project_path("group/sub/repo"));
        assert!(!Forge::Gitlab.valid_project_path("group/../repo"));
    }

    #[test]
    fn checkout_uses_the_named_cli_login_only_for_its_host_and_forge() {
        let login = Server {
            host: "code.example".into(),
            forge: Forge::Github,
            name: Some("Work".into()),
            auth: Auth::Cli,
        };
        let profiles = [login];
        let server = checkout_server("code.example".into(), None, &profiles);
        let local = server.project("owner/repo", None);
        assert_eq!(local.scope_label(), "code.example/owner/repo · Work");
        assert_eq!(local.marker(), "#");

        let different = checkout_server("elsewhere.example".into(), None, &profiles);
        assert_eq!(different.label(), "elsewhere.example · glab");
        let override_forge = checkout_server("code.example".into(), Some(Forge::Gitlab), &profiles);
        assert_eq!(override_forge.label(), "code.example · glab");
    }

    #[test]
    fn token_profile_informs_checkout_forge_without_selecting_the_token() {
        let profiles = [Server {
            host: "code.example".into(),
            forge: Forge::Github,
            name: Some("Bot".into()),
            auth: Auth::Token("opaque".into()),
        }];
        let server = checkout_server("code.example".into(), None, &profiles);
        assert_eq!(server.label(), "code.example · gh");
        assert!(matches!(server.auth, Auth::Cli));
    }

    #[test]
    fn clone_rejects_an_existing_destination_before_authentication() {
        let error = Project::fixture("owner/repo")
            .clone_into(Path::new("/"))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn review_remotes_keep_subgroups_and_ignore_credentials() {
        assert_eq!(
            parse_remote("https://user:password@git.example/group/sub/repo.git"),
            Some(("git.example".into(), "group/sub/repo".into()))
        );
        assert_eq!(
            parse_remote("git@github.com:owner/repo.git"),
            Some(("github.com".into(), "owner/repo".into()))
        );
        assert_eq!(
            parse_remote("ssh://git@ssh.github.com:443/owner/repo.git"),
            Some(("github.com".into(), "owner/repo".into()))
        );
        assert_eq!(
            parse_remote("ssh://git@git.example:2222/group/repo"),
            Some(("git.example".into(), "group/repo".into()))
        );
        assert_eq!(
            parse_remote("https://github.com:443/owner/repo.git"),
            Some(("github.com".into(), "owner/repo".into()))
        );
        assert_eq!(parse_remote("https://github.com:1234/owner/repo.git"), None);
        assert_eq!(parse_remote("file:///home/user/repo"), None);
        assert_eq!(parse_remote("ssh://git@host/group/../repo"), None);
    }
}
