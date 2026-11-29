use std::{collections::BTreeMap, fs, path::PathBuf, process::{Command, Stdio}};

use reqwest::Url;
use zeroize::Zeroizing;

use crate::config::ProviderProfile;

use super::{ProviderError, ProviderKind, Result};

pub(crate) fn cli_profiles() -> Vec<(String, ProviderProfile)> {
    #[derive(serde::Deserialize)]
    struct GitLab {
        #[serde(default)]
        hosts: BTreeMap<String, GitLabHost>,
    }

    #[derive(serde::Deserialize)]
    struct GitLabHost {
        subfolder: Option<String>,
    }

    let directory = |key| std::env::var_os(key).filter(|path| !path.is_empty()).map(PathBuf::from);
    let home_config = directory("HOME").map(|home| home.join(".config"));
    let config = directory("XDG_CONFIG_HOME").filter(|base| base.is_absolute()).or_else(|| home_config.clone());
    let github = directory("GH_CONFIG_DIR").or_else(|| config.as_ref().map(|base| base.join("gh")));
    let gitlab = directory("GLAB_CONFIG_DIR").map(|base| base.join("config.yml")).or_else(|| {
        let system = std::env::var_os("XDG_CONFIG_DIRS").filter(|dirs| !dirs.is_empty()).unwrap_or_else(|| "/etc/xdg".into());
        home_config.into_iter().chain(config).chain(std::env::split_paths(&system))
            .filter(|base| base.is_absolute()).map(|base| base.join("glab-cli/config.yml")).find(|path| path.is_file())
    });

    let mut profiles = Vec::new();
    let mut add = |cli: &str, kind: &str, host: String| {
        profiles.push((cli.to_owned(), ProviderProfile { kind: kind.to_owned(), host, token_env: String::new() }));
    };
    if let Some(text) = github.and_then(|base| fs::read_to_string(base.join("hosts.yml")).ok()).map(Zeroizing::new)
        && let Ok(hosts) = serde_yaml_ng::from_str::<BTreeMap<String, serde::de::IgnoredAny>>(&text)
    {
        for host in hosts.into_keys().filter(|host| hostname(host)) {
            add("gh", "github", host);
        }
    }
    if let Some(text) = gitlab.and_then(|path| fs::read_to_string(path).ok()).map(Zeroizing::new)
        && let Ok(config) = serde_yaml_ng::from_str::<GitLab>(&text)
    {
        for (mut host, options) in config.hosts.into_iter().filter(|(host, _)| hostname(host)) {
            if let Some(subfolder) = options.subfolder.as_deref().map(|path| path.trim_matches('/')).filter(|path| !path.is_empty()) {
                host.push('/');
                host.push_str(subfolder);
            }
            add("glab", "gitlab", host);
        }
    }
    profiles
}

fn hostname(host: &str) -> bool {
    !host.is_empty() && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':'))
}

pub(super) fn resolve(kind: ProviderKind, api: &Url, env: &str) -> Result<Zeroizing<String>> {
    if !env.is_empty() {
        match std::env::var(env) {
            Ok(token) if !token.is_empty() => return Ok(Zeroizing::new(token)),
            Err(std::env::VarError::NotUnicode(_)) => return Err(ProviderError::NotSignedIn),
            _ => {}
        }
    }

    let host = cli_host(kind, api)?;
    let program = match kind { ProviderKind::GitHub => "gh", ProviderKind::GitLab => "glab" };
    let mut command = Command::new(program);
    command.env("NO_COLOR", "1").env("CLICOLOR", "0").env("CLICOLOR_FORCE", "0")
        .env("LC_ALL", "C").env("GH_PROMPT_DISABLED", "1").env("GLAB_PROMPT_DISABLED", "1")
        .current_dir("/")
        .stdin(Stdio::null());
    for key in ["GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN",
        "GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN", "GLAB_TOKEN", "GLAB_IS_OAUTH2",
        "GH_DEBUG", "GLAB_DEBUG", "DEBUG", "SSLKEYLOGFILE"] {
        command.env_remove(key);
    }
    match kind {
        ProviderKind::GitHub => command.args(["auth", "token", "--hostname", host]),
        ProviderKind::GitLab => command.args(["auth", "status", "--hostname", host, "--show-token"]),
    };
    let output = command.output().map_err(|_| ProviderError::NotSignedIn)?;
    let stdout = Zeroizing::new(output.stdout);
    let stderr = Zeroizing::new(output.stderr);
    if !output.status.success() { return Err(ProviderError::NotSignedIn); }
    let stdout = std::str::from_utf8(&stdout).map_err(|_| ProviderError::NotSignedIn)?;
    let stderr = std::str::from_utf8(&stderr).map_err(|_| ProviderError::NotSignedIn)?;
    let token = match kind {
        ProviderKind::GitHub => stdout.trim(),
        ProviderKind::GitLab => glab_token(stdout, stderr, api)?,
    };
    Ok(Zeroizing::new(token.to_owned()))
}

fn cli_host(kind: ProviderKind, api: &Url) -> Result<&str> {
    let host = api.host_str().ok_or(ProviderError::InvalidHost)?;
    if api.port().is_some() {
        return Err(ProviderError::Unsupported("Set token_env for a provider on a custom port"));
    }
    Ok(if kind == ProviderKind::GitHub && host == "api.github.com" { "github.com" } else { host })
}

// glab cannot combine --show-token with JSON output. Require the reported REST
// endpoint to match before using the captured credential outside of glab.
fn glab_token<'a>(stdout: &'a str, stderr: &'a str, api: &Url) -> Result<&'a str> {
    let lines = || stdout.lines().chain(stderr.lines());
    let mut endpoints = lines().filter_map(|line| line.split_once("REST API Endpoint: ").map(|(_, value)| value.trim()));
    let endpoint = endpoints.next().and_then(|value| Url::parse(value).ok());
    if endpoint.as_ref() != Some(api) || endpoints.next().is_some() { return Err(ProviderError::NotSignedIn); }
    let mut tokens = lines().filter_map(|line| {
        let (_, source) = line.split_once("Token found in ")?;
        let (_, token) = source.split_once(": ")?;
        Some(token.trim())
    });
    let token = tokens.next().filter(|token| !token.is_empty() && !token.contains('*')).ok_or(ProviderError::NotSignedIn)?;
    if tokens.next().is_some() { return Err(ProviderError::NotSignedIn); }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_one_exact_endpoint_and_unmasked_value() {
        let api = Url::parse("https://git.example/api/v4/").unwrap();
        let endpoint = "✓ REST API Endpoint: https://git.example/api/v4/";
        let secret = "✓ Token found in keyring: example-token";
        assert_eq!(glab_token(endpoint, secret, &api).unwrap(), "example-token");
        assert!(glab_token(endpoint, "✓ Token found in keyring: ****", &api).is_err());
        assert!(glab_token(endpoint, &format!("{endpoint}\n{secret}"), &api).is_err());
        assert!(glab_token("REST API Endpoint: https://git.example/other/api/v4/", secret, &api).is_err());
    }

    #[test]
    fn maps_github_cloud_without_substituting_enterprise_hosts() {
        let cloud = Url::parse("https://api.github.com/").unwrap();
        assert_eq!(cli_host(ProviderKind::GitHub, &cloud).unwrap(), "github.com");
        let enterprise = Url::parse("https://git.example/team/api/v4/").unwrap();
        assert_eq!(cli_host(ProviderKind::GitLab, &enterprise).unwrap(), "git.example");
        let custom_port = Url::parse("https://git.example:8443/api/v4/").unwrap();
        assert!(cli_host(ProviderKind::GitLab, &custom_port).is_err());
    }
}
