use std::{
    fs::File,
    io::{Seek, Write},
    os::unix::ffi::OsStrExt,
};

use super::*;

const GITHUB_PUBLIC_TOKENS: &[&str] = &["GH_TOKEN", "GITHUB_TOKEN"];
const GITHUB_ENTERPRISE_TOKENS: &[&str] = &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"];
const GITLAB_TOKENS: &[&str] = &[
    "GITLAB_TOKEN",
    "GITLAB_ACCESS_TOKEN",
    "OAUTH_TOKEN",
    "JOB_TOKEN",
    "CI_JOB_TOKEN",
];

// Git appends the operation (`get`, `store`, or `erase`) to this fixed snippet.
// https://git-scm.com/docs/gitcredentials#_custom_helpers
const CLONE_HELPER: &str = r#"credential.helper=!f() {
    protocol= host=
    while IFS= read -r line && [ -n "$line" ]; do
        case "$line" in
            protocol=*) protocol=${line#protocol=} ;;
            host=*) host=${line#host=} ;;
        esac
    done
    if [ "$1" = get ] && [ "$protocol" = https ] && [ "$host" = "$OMAGIT_CLONE_HOST" ]; then
        printf 'username=%s\npassword=%s\n\n' "$OMAGIT_CLONE_USER" "$OMAGIT_CLONE_TOKEN"
    fi
}; f"#;

impl Server {
    pub(super) fn pin(&self, project: &str) -> io::Result<Self> {
        if !matches!(self.auth, Auth::Cli) {
            return Ok(self.clone());
        }
        let mut command = self.cli_command();
        match self.forge {
            Forge::Github => {
                command.args(["auth", "token", "--hostname", &self.host]);
            }
            Forge::Gitlab => {
                let subfolder = servers::gitlab_subfolder(&self.host)
                    .map_or(String::new(), |path| format!("{path}/"));
                command.args([
                    "auth",
                    "credential-helper",
                    "--repo",
                    &format!("https://{}/{subfolder}{project}", self.host),
                ]);
            }
        }
        // Credential helper output is read only by this process. Never surface its stdout or stderr.
        let bytes = run(&mut command, None).map_err(|_| {
            io::Error::other(format!(
                "Could not read credentials for {} using {}. Check CLI authentication.",
                self.host,
                self.forge.cli()
            ))
        })?;
        let credential_error = || {
            io::Error::other(format!(
                "No usable credentials for {}. Check CLI authentication.",
                self.host
            ))
        };
        let mut gitlab_base = None;
        let secret: Arc<str> = match self.forge {
            Forge::Github => std::str::from_utf8(&bytes)
                .map_err(|_| credential_error())?
                .trim()
                .into(),
            Forge::Gitlab => {
                let reply: Value =
                    serde_json::from_slice(&bytes).map_err(|_| credential_error())?;
                if reply["type"].as_str() != Some("success") {
                    return Err(credential_error());
                }
                let instance = reply["instance_url"]
                    .as_str()
                    .ok_or_else(credential_error)?;
                gitlab_base = Some(gitlab_instance_base(&self.host, instance)?);
                reply["token"]["token"]
                    .as_str()
                    .ok_or_else(credential_error)?
                    .into()
            }
        };
        if secret.is_empty() || !secret.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(credential_error());
        }
        Ok(Self {
            auth: Auth::Pinned {
                secret,
                gitlab_base,
            },
            ..self.clone()
        })
    }

    pub(super) fn clone_repository(&self, project: &str, destination: &Path) -> io::Result<()> {
        let secret = self.request_secret()?;
        let username = match self.forge {
            Forge::Github => "x-access-token",
            Forge::Gitlab => "oauth2",
        };
        let url = format!("{}/{project}.git", self.https_base());
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os().filter(|(key, _)| key.as_bytes().starts_with(b"GIT_")) {
            command.env_remove(key);
        }
        let status = command
            .current_dir("/")
            // Ignore URL rewrites, credential stores, hooks, and other Git configuration.
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ALLOW_PROTOCOL", "https")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("SSH_ASKPASS")
            .env_remove("SSLKEYLOGFILE")
            .env("OMAGIT_CLONE_HOST", &self.host)
            .env("OMAGIT_CLONE_USER", username)
            .env("OMAGIT_CLONE_TOKEN", secret)
            .args([
                "-c",
                "credential.helper=",
                "-c",
                CLONE_HELPER,
                "-c",
                "http.followRedirects=false",
                "clone",
                "--template=",
                "--no-recurse-submodules",
                "--",
            ])
            .arg(url)
            .arg(destination)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| io::Error::new(error.kind(), "Could not start Git to clone."))?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(
                "Git could not clone the project. Check the selected profile's repository access, the connection, and the destination.",
            ))
        }
    }

    pub(super) fn api(
        &self,
        endpoint: &str,
        method: &str,
        body: Option<Value>,
    ) -> io::Result<Value> {
        let bytes = self.request(endpoint, method, body)?;
        let body = response(&bytes)?.body;
        if body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(body)
            .map_err(|_| io::Error::other("Review server returned invalid JSON."))
    }

    pub(super) fn post(&self, endpoint: &str) -> io::Result<()> {
        response(&self.request(endpoint, "POST", None)?)?;
        Ok(())
    }

    pub(super) fn pages(&self, endpoint: &str) -> io::Result<Vec<Value>> {
        self.map_pages(endpoint, Ok)
    }

    pub(super) fn map_pages<T>(
        &self,
        endpoint: &str,
        parse: impl FnMut(Value) -> io::Result<T>,
    ) -> io::Result<Vec<T>> {
        self.list_pages(endpoint, None, parse)
    }

    pub(super) fn wrapped_pages(&self, endpoint: &str, key: &str) -> io::Result<Vec<Value>> {
        self.list_pages(endpoint, Some(key), Ok)
    }

    fn list_pages<T>(
        &self,
        endpoint: &str,
        key: Option<&str>,
        mut parse: impl FnMut(Value) -> io::Result<T>,
    ) -> io::Result<Vec<T>> {
        let sep = if endpoint.contains('?') { '&' } else { '?' };
        let mut values = Vec::new();
        for page in 1.. {
            let path = format!("{endpoint}{sep}per_page=100&page={page}");
            let bytes = self.request(&path, "GET", None)?;
            let response = response(&bytes)?;
            for row in page_rows(response.body, key)? {
                values.push(parse(row)?);
            }
            // Use the relation, never the URL supplied by the peer.
            if !response.next(self.forge) {
                break;
            }
        }
        Ok(values)
    }

    pub(super) fn trace(&self, endpoint: &str) -> io::Result<String> {
        if self.forge == Forge::Gitlab {
            let bytes = self.request(endpoint, "GET", None)?;
            return Ok(String::from_utf8_lossy(response(&bytes)?.body).into_owned());
        }
        let url = self.custom_url(endpoint);
        let secret = self.request_secret()?;
        let bytes = match transfer(&url, Some(secret), Stdio::piped(), "30")? {
            Transfer::Body(bytes) => bytes,
            Transfer::Redirect(url) => transfer(&url, None, Stdio::piped(), "30")?.into_body(),
        };
        Ok(String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
    }

    pub(super) fn artifact(&self, endpoint: &str, file: &mut File) -> io::Result<()> {
        let url = self.custom_url(endpoint);
        let secret = self.request_secret()?;
        let output = Stdio::from(file.try_clone()?);
        if let Transfer::Redirect(redirect) = transfer(&url, Some(secret), output, "300")? {
            file.set_len(0)?;
            file.rewind()?;
            // The CDN or object store must never receive the forge credential.
            transfer(&redirect, None, Stdio::from(file.try_clone()?), "300")?;
        }
        Ok(())
    }

    fn request_secret(&self) -> io::Result<&str> {
        match &self.auth {
            Auth::Token(secret) | Auth::Pinned { secret, .. } => Ok(secret),
            Auth::Cli => Err(io::Error::other(
                "Review credentials were not bound to this request.",
            )),
        }
    }

    fn request(&self, endpoint: &str, method: &str, body: Option<Value>) -> io::Result<Vec<u8>> {
        self.authenticated_request(endpoint, method, body, self.request_secret()?)
    }

    fn cli_command(&self) -> Command {
        let mut command = Command::new(self.forge.cli());
        command
            .current_dir("/")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GLAB_PROMPT_DISABLED", "1")
            .env("GLAB_ENABLE_CI_AUTOLOGIN", "false")
            .env("GLAB_COLOR", "never")
            .env("NO_COLOR", "1");
        remove(
            &mut command,
            &[
                "GLAB_DEBUG_HTTP",
                "GH_DEBUG",
                "GH_FORCE_TTY",
                "CLICOLOR_FORCE",
                "GITLAB_API_HOST",
                "GLAB_API_PROTOCOL",
                "API_PROTOCOL",
            ],
        );
        match self.forge {
            Forge::Github => {
                let override_host = servers::env_host(&["GH_HOST"]);
                let public = override_host.as_deref().unwrap_or("github.com");
                if !public.eq_ignore_ascii_case(&self.host) {
                    remove(&mut command, GITHUB_PUBLIC_TOKENS);
                }
                if !override_host
                    .as_deref()
                    .is_some_and(|host| host.eq_ignore_ascii_case(&self.host))
                {
                    remove(&mut command, GITHUB_ENTERPRISE_TOKENS);
                }
            }
            Forge::Gitlab => {
                let host = servers::gitlab_token_host();
                if !host.eq_ignore_ascii_case(&self.host) {
                    remove(&mut command, GITLAB_TOKENS);
                    remove(
                        &mut command,
                        &[
                            "GITLAB_HOST",
                            "GITLAB_URI",
                            "GL_HOST",
                            "GITLAB_REPO",
                            "GITLAB_SUBFOLDER",
                            "GITLAB_ORGANIZATION_ID",
                            "GLAB_IS_OAUTH2",
                            "GLAB_CLIENT_CERT",
                            "GLAB_CLIENT_CERT_PASSWORD",
                            "GLAB_CLIENT_KEY",
                        ],
                    );
                }
            }
        }
        command
    }

    fn authenticated_request(
        &self,
        endpoint: &str,
        method: &str,
        body: Option<Value>,
        secret: &str,
    ) -> io::Result<Vec<u8>> {
        let mut config = auth_config(secret);
        let has_body = body.is_some();
        if let Some(body) = body {
            use std::fmt::Write as _;
            config.push_str("header = \"Content-Type: application/json\"\n");
            let _ = writeln!(config, "data-binary = {}", Value::String(body.to_string()));
        }
        let mut command = curl();
        command.args([
            "--show-error",
            "--include",
            "--suppress-connect-headers",
            "--no-location",
            "--max-time",
            "30",
            "--request",
            method,
            "--url",
            &self.custom_url(endpoint),
        ]);
        run(&mut command, Some(&config)).map_err(|error| {
            if has_body {
                // curl errors may quote config input, including job variable values.
                io::Error::other("Could not send the request to the selected server using curl.")
            } else {
                io::Error::other(error.to_string().replace(secret, "[redacted]"))
            }
        })
    }

    fn custom_url(&self, endpoint: &str) -> String {
        let host = &self.host;
        if self.forge == Forge::Github && (host == "github.com" || host.ends_with(".ghe.com")) {
            return format!("https://api.{host}/{endpoint}");
        }
        let base = self.https_base();
        match (self.forge, endpoint) {
            (_, "graphql") => format!("{base}/api/graphql"),
            (Forge::Github, _) => format!("{base}/api/v3/{endpoint}"),
            (Forge::Gitlab, _) => format!("{base}/api/v4/{endpoint}"),
        }
    }

    fn https_base(&self) -> std::borrow::Cow<'_, str> {
        match &self.auth {
            Auth::Pinned {
                gitlab_base: Some(base),
                ..
            } => std::borrow::Cow::Borrowed(base.as_str()),
            _ => std::borrow::Cow::Owned(format!("https://{}", self.host)),
        }
    }
}

// glab supplies the base URL along with its credential. Use it only on the selected host.
fn gitlab_instance_base(host: &str, instance: &str) -> io::Result<String> {
    let authority = format!("https://{host}");
    let instance = instance.trim_end_matches('/');
    if instance.strip_prefix(&authority).is_some_and(|suffix| {
        suffix.is_empty()
            || suffix
                .strip_prefix('/')
                .is_some_and(|path| valid_path(&format!("{path}/project")))
    }) {
        Ok(instance.into())
    } else {
        Err(io::Error::other(
            "GitLab CLI returned an API endpoint outside the selected HTTPS host.",
        ))
    }
}

fn curl() -> Command {
    let mut command = Command::new("curl");
    command
        .args([
            // Ignore .curlrc, including any local redirect, credential, or output options.
            "--disable",
            "--silent",
            "--globoff",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--config",
            "-",
        ])
        .env_remove("SSLKEYLOGFILE");
    command
}

fn auth_config(secret: &str) -> String {
    format!(
        "header = {}\n",
        Value::String(format!("Authorization: Bearer {secret}"))
    )
}

enum Transfer {
    Body(Vec<u8>),
    Redirect(String),
}

impl Transfer {
    fn into_body(self) -> Vec<u8> {
        match self {
            Self::Body(bytes) => bytes,
            Self::Redirect(_) => unreachable!("credential-free transfers follow redirects"),
        }
    }
}

fn transfer(url: &str, secret: Option<&str>, output: Stdio, timeout: &str) -> io::Result<Transfer> {
    use std::fmt::Write as _;

    let failure = || io::Error::other("Could not download from the review server using curl.");
    let mut config = secret.map_or_else(String::new, auth_config);
    // A redirected URL may itself contain a signed credential. Keep it off the command line.
    let _ = writeln!(config, "url = {}", Value::String(url.to_owned()));
    let mut command = curl();
    command
        .args([
            "--fail",
            "--max-time",
            timeout,
            "--disallow-username-in-url",
            "--write-out",
            "%{stderr}%{http_code}\n%{redirect_url}",
        ])
        .stdout(output)
        .stderr(Stdio::piped());
    if secret.is_some() {
        command.arg("--no-location");
    } else {
        remove(&mut command, GITHUB_PUBLIC_TOKENS);
        remove(&mut command, GITHUB_ENTERPRISE_TOKENS);
        remove(&mut command, GITLAB_TOKENS);
        command.args(["--location", "--proto-redir", "=https", "--max-redirs", "5"]);
    }

    let reply = run_with_input(&mut command, &config).map_err(|_| failure())?;
    let report = std::str::from_utf8(&reply.stderr).map_err(|_| failure())?;
    let (status, redirect) = report.split_once('\n').ok_or_else(failure)?;
    let status = status.parse::<u16>().map_err(|_| failure())?;
    match (reply.status.success(), status) {
        (true, 200) => Ok(Transfer::Body(reply.stdout)),
        (true, 301 | 302 | 303 | 307 | 308) if secret.is_some() => {
            Ok(Transfer::Redirect(download_redirect(redirect)?.to_owned()))
        }
        (_, 400..=599) | (true, 100..=399) => Err(http_error(status)),
        _ => Err(failure()),
    }
}

fn download_redirect(url: &str) -> io::Result<&str> {
    if url.starts_with("https://") && !url.chars().any(char::is_control) {
        Ok(url)
    } else {
        Err(io::Error::other(
            "Review server returned an unsafe download redirect.",
        ))
    }
}

fn remove(command: &mut Command, keys: &[&str]) {
    for key in keys {
        command.env_remove(key);
    }
}

fn run(command: &mut Command, input: Option<&str>) -> io::Result<Vec<u8>> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(input) = input {
        output(run_with_input(command, input)?)
    } else {
        output(command.stdin(Stdio::null()).output()?)
    }
}

fn run_with_input(command: &mut Command, input: &str) -> io::Result<std::process::Output> {
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    let write = child.stdin.take().unwrap().write_all(input.as_bytes());
    let result = child.wait_with_output()?;
    write?;
    Ok(result)
}

fn http_error(status: u16) -> io::Error {
    let kind = match status {
        400 => io::ErrorKind::InvalidInput,
        401 | 403 => io::ErrorKind::PermissionDenied,
        404 => io::ErrorKind::NotFound,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(
        kind,
        format!("Review server returned HTTP {status}. Check the selected host and credentials."),
    )
}

fn page_rows(body: &[u8], key: Option<&str>) -> io::Result<Vec<Value>> {
    match key {
        None => serde_json::from_slice(body)
            .map_err(|_| io::Error::other("Expected a JSON list from the review server.")),
        Some(key) => serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|mut page| page.get_mut(key)?.as_array_mut().map(std::mem::take))
            .ok_or_else(|| {
                io::Error::other(format!("Expected a {key} list from the review server."))
            }),
    }
}

struct Response<'a> {
    body: &'a [u8],
    headers: std::str::Lines<'a>,
}

impl Response<'_> {
    fn next(&self, forge: Forge) -> bool {
        self.headers
            .clone()
            .filter_map(|line| line.split_once(':'))
            .any(|(key, value)| {
                (forge == Forge::Gitlab
                    && key.eq_ignore_ascii_case("x-next-page")
                    && !value.trim().is_empty())
                    || (key.eq_ignore_ascii_case("link")
                        && value.split(',').any(|link| {
                            link.split_once('>').is_some_and(|(_, parameters)| {
                                parameters
                                    .split(';')
                                    .skip(1)
                                    .any(|part| matches!(part.trim(), "rel=\"next\"" | "rel=next"))
                            })
                        }))
            })
    }
}

fn response(mut raw: &[u8]) -> io::Result<Response<'_>> {
    loop {
        let missing = || io::Error::other("Review server response is missing HTTP headers.");
        let (offset, delimiter) = raw
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .map(|at| (at, 4))
            .or_else(|| {
                raw.windows(2)
                    .position(|part| part == b"\n\n")
                    .map(|at| (at, 2))
            })
            .ok_or_else(missing)?;
        let headers = std::str::from_utf8(&raw[..offset]).map_err(|_| missing())?;
        let mut lines = headers.lines();
        let mut status = lines.next().ok_or_else(missing)?.split_ascii_whitespace();
        if !status
            .next()
            .is_some_and(|protocol| protocol.starts_with("HTTP/"))
        {
            return Err(missing());
        }
        let status: u16 = status
            .next()
            .and_then(|code| code.parse().ok())
            .ok_or_else(missing)?;
        raw = &raw[offset + delimiter..];
        if (100..200).contains(&status) {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(http_error(status));
        }
        return Ok(Response {
            body: raw,
            headers: lines,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_never_uses_an_absolute_link_as_a_destination() {
        let reply = response(b"HTTP/2 200 OK\r\nLink: <https://different.example/api?page=2>; rel=\"next\"\r\n\r\n[]").unwrap();
        assert!(reply.next(Forge::Github));
        assert!(reply.next(Forge::Gitlab));
        assert_eq!(reply.body, b"[]");
        let reply = response(b"HTTP/1.1 200 OK\nX-Next-Page: 2\n\n[]").unwrap();
        assert!(reply.next(Forge::Gitlab));
        assert!(!reply.next(Forge::Github));
        let reply = response(
            b"HTTP/2 200 OK\r\nLink: <https://api.github.com/jobs;rel=next>; rel=\"prev\"\r\n\r\n[]",
        )
        .unwrap();
        assert!(!reply.next(Forge::Github));
    }

    #[test]
    fn workflow_pages_read_the_requested_wrapper_not_a_bare_array() {
        for key in ["workflow_runs", "jobs", "artifacts"] {
            let body = format!(r#"{{"total_count":4,"{key}":[{{"id":17}}]}}"#);
            let rows = page_rows(body.as_bytes(), Some(key)).unwrap();
            assert_eq!(rows, [serde_json::json!({"id": 17})]);
            assert!(page_rows(body.as_bytes(), None).is_err());
            assert!(page_rows(b"[]", Some(key)).is_err());
        }
    }

    #[test]
    fn cloud_and_server_github_use_different_api_origins() {
        let server = |host: &str| Server {
            host: host.into(),
            forge: Forge::Github,
            name: None,
            auth: Auth::Cli,
        };
        assert_eq!(
            server("tenant.ghe.com").custom_url("graphql"),
            "https://api.tenant.ghe.com/graphql"
        );
        assert_eq!(
            server("github.example").custom_url("user"),
            "https://github.example/api/v3/user"
        );
    }

    #[test]
    fn gitlab_credential_is_bound_to_the_selected_https_host() {
        let host = "code.example";
        assert_eq!(
            gitlab_instance_base(host, "https://code.example/gitlab/").unwrap(),
            "https://code.example/gitlab"
        );
        for instance in [
            "https://other.example/gitlab",
            "https://code.example.other.example/gitlab",
            "https://code.example@other.example/gitlab",
            "http://code.example/gitlab",
            "https://code.example/../gitlab",
        ] {
            assert!(gitlab_instance_base(host, instance).is_err());
        }
    }

    #[test]
    fn download_redirects_reject_non_https_targets_without_exposing_signed_urls() {
        let target = "https://artifacts.example/build.zip?signature=secret";
        assert_eq!(download_redirect(target).unwrap(), target);
        for target in [
            "http://artifacts.example/build.zip?signature=secret",
            "file:///etc/secret",
            "//artifacts.example/build.zip?signature=secret",
            "https://artifacts.example/build.zip?signature=secret\n",
        ] {
            let error = download_redirect(target).unwrap_err();
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn response_distinguishes_missing_traces_from_authorization_failures() {
        for (raw, kind) in [
            (b"HTTP/2 404\r\n\r\n", io::ErrorKind::NotFound),
            (b"HTTP/2 403\r\n\r\n", io::ErrorKind::PermissionDenied),
            (b"HTTP/2 401\r\n\r\n", io::ErrorKind::PermissionDenied),
        ] {
            assert!(matches!(response(raw), Err(error) if error.kind() == kind));
        }
    }

    #[test]
    fn custom_transport_rejects_redirects_without_exposing_the_location() {
        let result = response(b"HTTP/2 302\r\nLocation: https://different.example/\r\n\r\n");
        assert!(
            matches!(result, Err(error) if error.to_string().contains("HTTP 302") && !error.to_string().contains("different.example"))
        );
    }
}
