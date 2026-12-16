use std::{
    fs::File,
    io::{Seek, Write},
};

use super::*;

const GITHUB_PUBLIC_TOKENS: &[&str] = &["GH_TOKEN", "GITHUB_TOKEN"];
const GITHUB_ENTERPRISE_TOKENS: &[&str] = &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"];
const GITLAB_TOKENS: &[&str] = &[
    "GITLAB_TOKEN",
    "GITLAB_ACCESS_TOKEN",
    "OAUTH_TOKEN",
    "JOB_TOKEN",
];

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
                    .ok_or_else(credential_error)?
                    .trim_end_matches('/');
                let authority = format!("https://{}", self.host);
                let suffix = instance
                    .strip_prefix(&authority)
                    .ok_or_else(credential_error)?;
                if !suffix.is_empty()
                    && !suffix
                        .strip_prefix('/')
                        .is_some_and(|path| valid_path(&format!("{path}/project")))
                {
                    return Err(io::Error::other(
                        "GitLab CLI returned an API endpoint outside the selected HTTPS host.",
                    ));
                }
                gitlab_base = Some(instance.into());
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
            host: self.host.clone(),
            forge: self.forge,
            auth: Auth::Pinned {
                secret,
                gitlab_base,
            },
        })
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

    pub(super) fn pages(&self, endpoint: &str) -> io::Result<Vec<Value>> {
        let sep = if endpoint.contains('?') { '&' } else { '?' };
        let mut values = Vec::new();
        for page in 1.. {
            let path = format!("{endpoint}{sep}per_page=100&page={page}");
            let bytes = self.request(&path, "GET", None)?;
            let response = response(&bytes)?;
            let rows: Vec<Value> = serde_json::from_slice(response.body)
                .map_err(|_| io::Error::other("Expected a JSON list from the review server."))?;
            values.extend(rows);
            // Follow the relation, never the URL supplied by the peer. Both provider CLIs can
            // forward credentials when their automatic pagination uses an absolute Link.
            if !response.next {
                break;
            }
        }
        Ok(values)
    }

    pub(super) fn trace(&self, endpoint: &str) -> io::Result<String> {
        let bytes = self.request(endpoint, "GET", None)?;
        Ok(String::from_utf8_lossy(response(&bytes)?.body).into_owned())
    }

    pub(super) fn artifact(&self, endpoint: &str, file: &mut File) -> io::Result<()> {
        let url = self.custom_url(endpoint);
        let secret = self.request_secret()?;
        if let Some(redirect) = artifact_transfer(&url, Some(secret), file)? {
            file.set_len(0)?;
            file.rewind()?;
            // GitLab can redirect to a CDN or object storage. Follow only over HTTPS
            // in a new curl process that never receives the GitLab credential.
            artifact_transfer(&redirect, None, file)?;
        }
        Ok(())
    }

    fn request_secret(&self) -> io::Result<&str> {
        match &self.auth {
            Auth::Token { secret, .. } | Auth::Pinned { secret, .. } => Ok(secret),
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
        let base = match &self.auth {
            Auth::Pinned {
                gitlab_base: Some(base),
                ..
            } => std::borrow::Cow::Borrowed(base.as_str()),
            _ => std::borrow::Cow::Owned(format!("https://{host}")),
        };
        match (self.forge, endpoint) {
            (_, "graphql") => format!("{base}/api/graphql"),
            (Forge::Github, _) => format!("{base}/api/v3/{endpoint}"),
            (Forge::Gitlab, _) => format!("{base}/api/v4/{endpoint}"),
        }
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

fn artifact_transfer(url: &str, secret: Option<&str>, file: &File) -> io::Result<Option<String>> {
    use std::fmt::Write as _;

    let failure = || io::Error::other("Could not download the GitLab artifact using curl.");
    let mut config = secret.map_or_else(String::new, auth_config);
    // A redirected URL may itself contain a signed credential. Keep it off the command line.
    let _ = writeln!(config, "url = {}", Value::String(url.to_owned()));
    let mut command = curl();
    command
        .args([
            "--fail",
            "--max-time",
            "300",
            "--disallow-username-in-url",
            "--write-out",
            "%{stderr}%{http_code}\n%{redirect_url}",
        ])
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::piped());
    if secret.is_some() {
        command.arg("--no-location");
    } else {
        command.args(["--location", "--proto-redir", "=https", "--max-redirs", "5"]);
    }

    let reply = run_with_input(&mut command, &config).map_err(|_| failure())?;
    let report = std::str::from_utf8(&reply.stderr).map_err(|_| failure())?;
    let (status, redirect) = report.split_once('\n').ok_or_else(failure)?;
    let status = status.parse::<u16>().map_err(|_| failure())?;
    match (reply.status.success(), status) {
        (true, 200) => Ok(None),
        (true, 301 | 302 | 303 | 307 | 308) if secret.is_some() => {
            Ok(Some(artifact_redirect(redirect)?.to_owned()))
        }
        (_, 400..=599) | (true, 100..=399) => Err(http_error(status)),
        _ => Err(failure()),
    }
}

fn artifact_redirect(url: &str) -> io::Result<&str> {
    if url.starts_with("https://") && !url.chars().any(char::is_control) {
        Ok(url)
    } else {
        Err(io::Error::other(
            "GitLab returned an unsafe artifact redirect.",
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

struct Response<'a> {
    body: &'a [u8],
    next: bool,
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
        let next = lines
            .filter_map(|line| line.split_once(':'))
            .any(|(key, value)| {
                (key.eq_ignore_ascii_case("x-next-page") && !value.trim().is_empty())
                    || (key.eq_ignore_ascii_case("link")
                        && value.split(',').any(|link| {
                            link.split(';')
                                .skip(1)
                                .any(|part| matches!(part.trim(), "rel=\"next\"" | "rel=next"))
                        }))
            });
        return Ok(Response { body: raw, next });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_never_uses_an_absolute_link_as_a_destination() {
        let reply = response(b"HTTP/2 200 OK\r\nLink: <https://different.example/api?page=2>; rel=\"next\"\r\n\r\n[]").unwrap();
        assert!(reply.next);
        assert_eq!(reply.body, b"[]");
        let reply = response(b"HTTP/1.1 200 OK\nX-Next-Page: \n\n[]").unwrap();
        assert!(!reply.next);
    }

    #[test]
    fn cloud_and_server_github_use_different_api_origins() {
        let server = |host: &str| Server {
            host: host.into(),
            forge: Forge::Github,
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
    fn artifact_redirects_reject_non_https_targets_without_exposing_signed_urls() {
        let target = "https://artifacts.example/build.zip?signature=secret";
        assert_eq!(artifact_redirect(target).unwrap(), target);
        for target in [
            "http://artifacts.example/build.zip?signature=secret",
            "file:///etc/secret",
            "//artifacts.example/build.zip?signature=secret",
            "https://artifacts.example/build.zip?signature=secret\n",
        ] {
            let error = artifact_redirect(target).unwrap_err();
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
