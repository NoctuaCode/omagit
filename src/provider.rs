//! Authenticated hosted repository operations. Call from a worker, never from the terminal loop.

mod browse;
mod collaboration;
mod credentials;
mod github_graphql;
mod settings;

use std::{fmt, io::Read, sync::Arc, time::Duration};

use reqwest::{
    Method, StatusCode, Url,
    blocking::{Client, Response},
    header::{self, HeaderMap, HeaderValue},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

const LIST_PAGES: u32 = 4;
const DIFF_PAGES: u32 = 30;
const PAGE_SIZE: &str = "30";
const MAX_BODY: u64 = 8 * 1024 * 1024;

type Result<T, E = ProviderError> = std::result::Result<T, E>;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub(crate) enum ProviderKind {
    #[serde(rename = "github")]
    GitHub,
    #[serde(rename = "gitlab")]
    GitLab,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProviderError {
    InvalidHost,
    NotSignedIn,
    Forbidden,
    NotFound,
    RateLimited,
    Stale,
    Conflict,
    InvalidInput(&'static str),
    Unsupported(&'static str),
    Unavailable(&'static str),
    Transport,
    InvalidResponse,
    Rejected(u16),
    OutcomeUnknown,
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHost => f.write_str(
                "configure an HTTPS provider host without credentials, query or fragment",
            ),
            Self::NotSignedIn => f.write_str("provider token is missing, invalid or expired"),
            Self::Forbidden => f.write_str("provider denied this operation"),
            Self::NotFound => {
                f.write_str("provider resource not found or not visible to this account")
            }
            Self::RateLimited => f.write_str("provider rate limit reached"),
            Self::Stale => f.write_str("provider target changed; refresh and confirm again"),
            Self::Conflict => f.write_str("operation conflicts with current provider state"),
            Self::InvalidInput(reason) | Self::Unsupported(reason) | Self::Unavailable(reason) => {
                f.write_str(reason)
            }
            Self::Transport => f.write_str("could not communicate with the provider"),
            Self::InvalidResponse => {
                f.write_str("provider returned an invalid or oversized response")
            }
            Self::Rejected(code) => write!(f, "provider rejected the operation (HTTP {code})"),
            Self::OutcomeUnknown => {
                f.write_str("provider write outcome is unknown; refresh before trying again")
            }
        }
    }
}

impl std::error::Error for ProviderError {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Service {
    kind: ProviderKind,
    api: Url,
    graphql: Option<Url>,
}

#[derive(Clone)]
pub(crate) struct ProviderClient {
    service: Arc<Service>,
    http: Client,
}

impl fmt::Debug for ProviderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderClient")
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub(crate) struct Actor {
    pub id: u64,
    #[serde(alias = "username")]
    pub login: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Project {
    pub id: u64,
    pub path: String,
    pub name: String,
    pub web_url: String,
    pub clone_url: String,
    pub default_branch: Option<String>,
    service: Arc<Service>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostedCommit {
    pub sha: String,
    pub title: String,
    pub author: String,
    pub date: String,
    pub parents: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostedBranch {
    pub name: String,
    pub sha: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub patch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Review {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub author: String,
    pub description: Option<String>,
    pub web_url: String,
    pub source_branch: String,
    pub target_branch: String,
    pub head_sha: String,
    pub base_sha: String,
    pub assignees: Vec<Actor>,
    pub merge_status: Option<String>,
    pub changed_files: Option<u64>,
    project_id: u64,
    service: Arc<Service>,
    node_id: Option<String>,
    diff_refs: Option<DiffRefs>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct DiffRefs {
    base_sha: String,
    start_sha: String,
    head_sha: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Issue {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub author: String,
    pub description: Option<String>,
    pub web_url: String,
    pub assignees: Vec<Actor>,
    pub labels: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Comment {
    pub id: u64,
    pub author: String,
    pub body: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub thread: Option<String>,
    pub reply_target: Option<String>,
    pub resolved: Option<bool>,
}

pub(crate) use collaboration::{InlineAnchor, IssueAction, MergeMethod, Mutation, ReviewAction};
pub(crate) use credentials::cli_profiles;
pub(crate) use settings::{BranchProtection, ProjectSetting, SettingsPermissions, Variable};

pub(crate) struct ProjectPage {
    pub projects: Vec<Project>,
    pub next_page: Option<u32>,
}

impl ProviderClient {
    pub(crate) fn new(kind: ProviderKind, host: &str, token_env: &str) -> Result<Self> {
        let api = api_base(kind, host)?;
        let graphql = if kind == ProviderKind::GitHub {
            let mut url = api.clone();
            if url.path().ends_with("/api/v3/") {
                url.path_segments_mut()
                    .map_err(|_| ProviderError::InvalidHost)?
                    .pop_if_empty()
                    .pop();
            }
            Some(append(url, &["graphql"])?)
        } else {
            None
        };
        let token = credentials::resolve(kind, &api, token_env)?;
        if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(ProviderError::NotSignedIn);
        }
        let mut headers = HeaderMap::new();
        let credential_name = match kind {
            ProviderKind::GitHub => header::AUTHORIZATION,
            ProviderKind::GitLab => header::HeaderName::from_static("private-token"),
        };
        let credential = match kind {
            ProviderKind::GitHub => HeaderValue::try_from(
                zeroize::Zeroizing::new(format!("Bearer {}", token.as_str())).as_str(),
            ),
            ProviderKind::GitLab => HeaderValue::try_from(token.as_str()),
        };
        let mut credential = credential.map_err(|_| ProviderError::NotSignedIn)?;
        credential.set_sensitive(true);
        headers.insert(credential_name, credential);
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static(match kind {
                ProviderKind::GitHub => "application/vnd.github+json",
                ProviderKind::GitLab => "application/json",
            }),
        );
        if kind == ProviderKind::GitHub {
            headers.insert(
                "x-github-api-version",
                HeaderValue::from_static("2022-11-28"),
            );
        }
        let http = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .tls_sslkeylogfile(false)
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("sindri/", env!("CARGO_PKG_VERSION")))
            .default_headers(headers)
            .build()
            .map_err(|_| ProviderError::Transport)?;
        Ok(Self {
            service: Arc::new(Service { kind, api, graphql }),
            http,
        })
    }

    fn kind(&self) -> ProviderKind {
        self.service.kind
    }

    pub(crate) fn actor(&self) -> Result<Actor> {
        let actor: Actor = self.get(self.endpoint(&["user"])?)?;
        if actor.id == 0 || actor.login.is_empty() {
            return Err(ProviderError::InvalidResponse);
        }
        Ok(actor)
    }

    fn endpoint(&self, parts: &[&str]) -> Result<Url> {
        append(self.service.api.clone(), parts)
    }

    fn project_url(&self, project: &Project, tail: &[&str]) -> Result<Url> {
        if project.service != self.service || project.id == 0 {
            return Err(ProviderError::Stale);
        }
        let url = match self.kind() {
            ProviderKind::GitHub => {
                let (owner, name) = project
                    .path
                    .split_once('/')
                    .ok_or(ProviderError::InvalidResponse)?;
                if name.contains('/') {
                    return Err(ProviderError::InvalidResponse);
                }
                self.endpoint(&["repos", owner, name])?
            }
            ProviderKind::GitLab => self.endpoint(&["projects", &project.id.to_string()])?,
        };
        append(url, tail)
    }

    fn verify_write_project(&self, project: &Project) -> Result<()> {
        #[derive(Deserialize)]
        struct Identity {
            id: u64,
        }
        // GitHub uses mutable owner/name routing; never write to a replacement at that path.
        let identity: Identity = self.get(self.project_url(project, &[])?)?;
        if identity.id == project.id {
            Ok(())
        } else {
            Err(ProviderError::Stale)
        }
    }

    fn send(&self, method: Method, url: Url, body: Option<&Value>) -> Result<Response> {
        let write = method != Method::GET;
        self.send_with_intent(method, url, body, write)
    }

    fn send_with_intent(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
        write: bool,
    ) -> Result<Response> {
        if url.origin() != self.service.api.origin()
            || (!url.path().starts_with(self.service.api.path())
                && self.service.graphql.as_ref() != Some(&url))
        {
            return Err(ProviderError::InvalidHost);
        }
        let mut request = self.http.request(method, url);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().map_err(|_| {
            if write {
                ProviderError::OutcomeUnknown
            } else {
                ProviderError::Transport
            }
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        if status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN
                && (response
                    .headers()
                    .get("x-ratelimit-remaining")
                    .is_some_and(|value| value == "0")
                    || response.headers().contains_key(header::RETRY_AFTER)))
        {
            return Err(ProviderError::RateLimited);
        }
        if write && (status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT) {
            return Err(ProviderError::OutcomeUnknown);
        }
        Err(match status {
            StatusCode::UNAUTHORIZED => ProviderError::NotSignedIn,
            StatusCode::FORBIDDEN => ProviderError::Forbidden,
            StatusCode::NOT_FOUND => ProviderError::NotFound,
            StatusCode::CONFLICT => ProviderError::Conflict,
            StatusCode::PRECONDITION_FAILED => ProviderError::Stale,
            _ => ProviderError::Rejected(status.as_u16()),
        })
    }

    fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T> {
        decode(self.send(Method::GET, url, None)?)
    }

    fn write<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
    ) -> Result<T> {
        decode(self.send(method, url, body)?).map_err(|_| ProviderError::OutcomeUnknown)
    }

    fn page<T: DeserializeOwned>(&self, mut url: Url, page: u32) -> Result<(T, bool)> {
        url.query_pairs_mut()
            .append_pair("per_page", PAGE_SIZE)
            .append_pair("page", &page.to_string());
        let response = self.send(Method::GET, url, None)?;
        let next = has_next(response.headers());
        Ok((decode(response)?, next))
    }

    fn list<T: DeserializeOwned>(&self, url: Url) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        for page in 1..=LIST_PAGES {
            let (batch, next): (Vec<T>, _) = self.page(url.clone(), page)?;
            rows.extend(batch);
            if !next {
                break;
            }
        }
        Ok(rows)
    }
}

fn api_base(kind: ProviderKind, host: &str) -> Result<Url> {
    if host.is_empty()
        || host.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        || host.contains('\\')
    {
        return Err(ProviderError::InvalidHost);
    }
    let mut url = if host.contains("://") {
        Url::parse(host)
    } else {
        Url::parse(&format!("https://{host}"))
    }
    .map_err(|_| ProviderError::InvalidHost)?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ProviderError::InvalidHost);
    }
    let cloud = kind == ProviderKind::GitHub
        && matches!(url.host_str(), Some("github.com" | "api.github.com"));
    if cloud {
        if url.path() != "/" || url.port().is_some() {
            return Err(ProviderError::InvalidHost);
        }
        url.set_host(Some("api.github.com"))
            .map_err(|_| ProviderError::InvalidHost)?;
    } else {
        url = append(
            url,
            match kind {
                ProviderKind::GitHub => &["api", "v3", ""],
                ProviderKind::GitLab => &["api", "v4", ""],
            },
        )?;
    }
    Ok(url)
}

fn append(mut url: Url, parts: &[&str]) -> Result<Url> {
    if parts.is_empty() {
        return Ok(url);
    }
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| ProviderError::InvalidHost)?;
        segments.pop_if_empty();
        for part in parts {
            if matches!(*part, "." | "..") || part.chars().any(char::is_control) {
                return Err(ProviderError::InvalidInput(
                    "invalid provider resource identifier",
                ));
            }
            segments.push(part);
        }
    }
    Ok(url)
}

fn decode<T: DeserializeOwned>(response: Response) -> Result<T> {
    let mut body = Vec::new();
    response
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .map_err(|_| ProviderError::Transport)?;
    if body.len() as u64 > MAX_BODY {
        return Err(ProviderError::InvalidResponse);
    }
    serde_json::from_slice(&body).map_err(|_| ProviderError::InvalidResponse)
}

fn has_next(headers: &HeaderMap) -> bool {
    // Only consume the pagination signal; never follow an untrusted URL carrying credentials.
    headers
        .get("x-next-page")
        .is_some_and(|value| !value.as_bytes().is_empty())
        || headers
            .get_all(header::LINK)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|links| {
                links.split('>').skip(1).any(|tail| {
                    tail.split('<')
                        .next()
                        .is_some_and(|attrs| attrs.contains("rel=\"next\""))
                })
            })
}

fn validate_sha(sha: &str) -> Result<()> {
    if matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(ProviderError::InvalidInput(
            "a complete commit object identifier is required",
        ))
    }
}

#[cfg(test)]
pub(crate) fn popup_fixture() -> (ProviderClient, Project) {
    let kind = ProviderKind::GitHub;
    let service = |host| {
        Arc::new(Service {
            kind,
            api: api_base(kind, host).unwrap(),
            graphql: None,
        })
    };
    let client = ProviderClient {
        service: service("unused.example"),
        http: Client::new(),
    };
    // A different service makes the background settings probe stop before any request.
    let project = Project {
        id: 1,
        path: "team/hosted-project".into(),
        name: "hosted-project".into(),
        web_url: "https://github.example/team/hosted-project".into(),
        clone_url: "https://github.example/team/hosted-project.git".into(),
        default_branch: Some("main".into()),
        service: service("github.example"),
    };
    (client, project)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_https_host_and_base_are_preserved() {
        let base = api_base(ProviderKind::GitLab, "https://git.example:8443/team/").unwrap();
        assert_eq!(
            append(base, &["projects", "space/name"]).unwrap().as_str(),
            "https://git.example:8443/team/api/v4/projects/space%2Fname"
        );
        assert_eq!(
            api_base(ProviderKind::GitHub, "github.com")
                .unwrap()
                .as_str(),
            "https://api.github.com/"
        );
    }

    #[test]
    fn rejects_credentials_cleartext_and_path_escape() {
        for host in [
            "http://git.example",
            "https://name:secret@git.example",
            "git.example?token=secret",
            "git.example#fragment",
        ] {
            assert!(matches!(
                api_base(ProviderKind::GitLab, host),
                Err(ProviderError::InvalidHost)
            ));
        }
        assert!(
            append(
                api_base(ProviderKind::GitLab, "git.example").unwrap(),
                &["projects", ".."]
            )
            .is_err()
        );
    }

    #[test]
    fn detects_next_page_without_consuming_its_url() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::LINK,
            HeaderValue::from_static("<https://other.example/elsewhere>; rel=\"next\""),
        );
        assert!(has_next(&headers));
        headers.insert(
            header::LINK,
            HeaderValue::from_static("<https://api.github.com/user/repos?page=1>; rel=\"prev\""),
        );
        assert!(!has_next(&headers));
    }
}
