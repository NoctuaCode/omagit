use std::{env, fs, os::unix::fs::PermissionsExt};

use super::*;

const PROFILE_FILE: &str = "omagit/review-servers.toml";

pub(in crate::review) fn discover_servers() -> (Vec<Server>, String) {
    let config = crate::desktop::config_home();
    let github = env_path("GH_CONFIG_DIR").or_else(|| config.as_ref().map(|base| base.join("gh")));
    let mut sources = Vec::new();
    if let Some(github) = github {
        sources.push((Forge::Github, github.join("hosts.yml")));
    }
    if let Some(gitlab) = crate::desktop::glab_config() {
        sources.push((Forge::Gitlab, gitlab));
    }
    let mut servers = Vec::new();
    let mut warnings = Vec::new();
    for (forge, path) in sources {
        match fs::read_to_string(path) {
            Ok(text) => match cli_config(forge, &text) {
                Ok(entries) => servers.extend(entries),
                Err(error) => warnings.push(error.to_string()),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(_) => warnings.push(format!(
                "Could not read {} server configuration.",
                forge.cli()
            )),
        }
    }
    if let Some(host) = env_host(&["GH_HOST"]) {
        add_cli(&mut servers, Forge::Github, &host);
    }
    if env_present(&["GH_TOKEN", "GITHUB_TOKEN"]) {
        add_cli(&mut servers, Forge::Github, "github.com");
    }
    if let Some(host) = env_host(&["GITLAB_HOST", "GITLAB_URI", "GL_HOST"]) {
        add_cli(&mut servers, Forge::Gitlab, &host);
    } else if env_present(&["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"]) {
        add_cli(&mut servers, Forge::Gitlab, &gitlab_token_host());
    }
    servers.sort_unstable_by(|a, b| (&a.host, a.forge).cmp(&(&b.host, b.forge)));
    servers.dedup();
    if let Some(config) = config {
        match custom_file(&config.join(PROFILE_FILE)) {
            Ok(custom) => merge_profiles(&mut servers, custom),
            Err(error) => warnings.push(error.to_string()),
        }
    }
    (servers, warnings.join(" "))
}

fn merge_profiles(discovered: &mut Vec<Server>, custom: Vec<Server>) {
    // A named login is the same CLI account for this provider and host, not a second login.
    discovered.retain(|server| {
        !custom.iter().any(|entry| {
            matches!(entry.auth, Auth::Cli)
                && server.host == entry.host
                && server.forge == entry.forge
        })
    });
    discovered.extend(custom);
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(super) fn env_host(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| env::var(key).ok().filter(|value| !value.is_empty()))
        .map(|host| {
            let host = host.trim_end_matches('/');
            host.strip_prefix("https://")
                .or_else(|| host.strip_prefix("http://"))
                .unwrap_or(host)
                .to_owned()
        })
}

fn gitlab_config() -> Option<serde_yaml_ng::Value> {
    let path = crate::desktop::glab_config()?;
    let data = fs::read(path).ok()?;
    serde_yaml_ng::from_slice(&data).ok()
}

pub(super) fn gitlab_token_host() -> String {
    env_host(&["GITLAB_HOST", "GITLAB_URI", "GL_HOST"])
        .or_else(|| gitlab_config()?.get("host")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "gitlab.com".into())
}

pub(super) fn gitlab_subfolder(host: &str) -> Option<String> {
    let config = gitlab_config();
    let entry = config.as_ref().map(|config| &config["hosts"][host]);
    let configured = (gitlab_token_host() == host)
        .then(|| env::var("GITLAB_SUBFOLDER").ok())
        .flatten()
        .or_else(|| entry?.get("subfolder")?.as_str().map(str::to_owned))
        .or_else(|| {
            let (_, path) = entry?.get("api_host")?.as_str()?.split_once('/')?;
            Some(path.to_owned())
        })?;
    let path = configured.trim_matches('/');
    (!path.is_empty() && valid_path(&format!("{path}/project"))).then(|| path.to_owned())
}

fn env_present(keys: &[&str]) -> bool {
    keys.iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()))
}

fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|part| {
            (1..=63).contains(&part.len())
                && part.as_bytes()[0].is_ascii_alphanumeric()
                && part.as_bytes()[part.len() - 1].is_ascii_alphanumeric()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn add_cli(servers: &mut Vec<Server>, forge: Forge, host: &str) {
    if valid_host(host) {
        servers.push(Server {
            host: host.to_ascii_lowercase(),
            forge,
            name: None,
            auth: Auth::Cli,
        });
    }
}

fn cli_config(forge: Forge, text: &str) -> io::Result<Vec<Server>> {
    let data: serde_yaml_ng::Value = serde_yaml_ng::from_str(text)
        .map_err(|_| io::Error::other(format!("Invalid {} server configuration.", forge.cli())))?;
    let entries = match forge {
        Forge::Github => &data,
        Forge::Gitlab => &data["hosts"],
    };
    let mut servers = Vec::new();
    if let Some(hosts) = entries.as_mapping() {
        for host in hosts.keys().filter_map(serde_yaml_ng::Value::as_str) {
            add_cli(&mut servers, forge, host);
        }
    }
    Ok(servers)
}

fn custom_file(path: &Path) -> io::Result<Vec<Server>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.permissions().mode() & 0o077 == 0 => (),
        Ok(_) => {
            return Err(io::Error::other(
                "review-servers.toml must be a private regular file (chmod 600).",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(io::Error::other("Could not read review-servers.toml.")),
    }
    let contents = fs::read_to_string(path)
        .map_err(|_| io::Error::other("Could not read review-servers.toml."))?;
    custom_profiles(&contents)
}

fn custom_profiles(text: &str) -> io::Result<Vec<Server>> {
    let config: toml_edit::DocumentMut = text
        .parse()
        .map_err(|_| io::Error::other("Invalid TOML in review-servers.toml."))?;
    let Some(entries) = config.get("server") else {
        return Ok(Vec::new());
    };
    let entries = entries
        .as_array_of_tables()
        .ok_or_else(|| io::Error::other("Use [[server]] entries in review-servers.toml."))?;
    let mut servers: Vec<Server> = Vec::with_capacity(entries.len());
    let mut names = std::collections::HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let error = || {
            io::Error::other(format!(
                "Invalid fields for server {} in review-servers.toml. Use name, provider, host, and optional token.",
                index + 1
            ))
        };
        let get = |name| {
            entry
                .get(name)
                .and_then(toml_edit::Item::as_str)
                .ok_or_else(error)
        };
        let name = get("name")?;
        let host = get("host")?;
        let forge = match get("provider")? {
            "github" => Forge::Github,
            "gitlab" => Forge::Gitlab,
            _ => return Err(error()),
        };
        if name.trim().is_empty()
            || name.chars().any(char::is_control)
            || !valid_host(host)
            || !names.insert(name)
            || entry
                .iter()
                .any(|(key, _)| !matches!(key, "name" | "provider" | "host" | "token"))
        {
            return Err(error());
        }
        let auth = match entry.get("token") {
            Some(token) => {
                let secret = token
                    .as_str()
                    .filter(|secret| {
                        !secret.is_empty() && secret.bytes().all(|byte| byte.is_ascii_graphic())
                    })
                    .ok_or_else(error)?;
                Auth::Token(secret.into())
            }
            None => {
                if servers.iter().any(|server| {
                    matches!(server.auth, Auth::Cli)
                        && server.forge == forge
                        && server.host.eq_ignore_ascii_case(host)
                }) {
                    return Err(io::Error::other(format!(
                        "Duplicate CLI profile for server {} in review-servers.toml.",
                        index + 1
                    )));
                }
                Auth::Cli
            }
        };
        servers.push(Server {
            host: host.to_ascii_lowercase(),
            forge,
            name: Some(name.into()),
            auth,
        });
    }
    Ok(servers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_configs_extract_host_keys_without_exposing_credentials() {
        let github = cli_config(
            Forge::Github,
            "github.com:\n  oauth_token: opaque\ngithub.example:\n  user: reviewer\n",
        )
        .unwrap();
        let gitlab = cli_config(
            Forge::Gitlab,
            "hosts:\n  gitlab.example:\n    token: opaque\n",
        )
        .unwrap();
        assert_eq!(
            github
                .iter()
                .chain(&gitlab)
                .map(Server::label)
                .collect::<Vec<_>>(),
            [
                "github.com · gh",
                "github.example · gh",
                "gitlab.example · glab"
            ]
        );
    }

    #[test]
    fn custom_profiles_keep_distinct_accounts_on_one_host_and_reject_url_input() {
        let config = "[[server]]\nname='Personal'\nprovider='gitlab'\nhost='gitlab.example'\ntoken='opaque-1'\n[[server]]\nname='Work'\nprovider='gitlab'\nhost='gitlab.example'\ntoken='opaque-2'";
        let profiles = custom_profiles(config).unwrap();
        assert!(profiles[0] != profiles[1]);
        assert_eq!(profiles[1].label(), "Work · gitlab.example · glab");
        let error = custom_profiles(&config.replace("gitlab.example", "https://gitlab.example/a"))
            .err()
            .unwrap();
        assert!(!error.to_string().contains("opaque"));
    }

    #[test]
    fn named_cli_profile_replaces_only_the_matching_discovered_login() {
        let mut discovered = cli_config(
            Forge::Github,
            "code.example:\n  user: dev\nother.example:\n  user: dev\n",
        )
        .unwrap();
        add_cli(&mut discovered, Forge::Gitlab, "code.example");
        let custom = custom_profiles(
            r#"
[[server]]
name = "Work login"
provider = "github"
host = "Code.Example"

[[server]]
name = "Bot"
provider = "github"
host = "code.example"
token = "opaque"
"#,
        )
        .unwrap();
        assert!(matches!(custom[0].auth, Auth::Cli));
        assert!(matches!(&custom[1].auth, Auth::Token(secret) if &**secret == "opaque"));

        merge_profiles(&mut discovered, custom);
        assert_eq!(
            discovered.iter().map(Server::label).collect::<Vec<_>>(),
            [
                "other.example · gh",
                "code.example · glab",
                "Work login · code.example · gh",
                "Bot · code.example · gh",
            ]
        );
    }

    #[test]
    fn malformed_tokens_do_not_fall_back_to_cli_auth() {
        let profile = "[[server]]\nname='Work'\nprovider='gitlab'\nhost='code.example'\n";
        for field in [
            "token=''",
            "token=1",
            "token='not a token'",
            "tokn='opaque'",
        ] {
            let error = custom_profiles(&format!("{profile}{field}")).err().unwrap();
            assert!(!error.to_string().contains("opaque"));
        }
    }

    #[test]
    fn duplicate_cli_profiles_are_rejected_after_host_normalization() {
        let config = "[[server]]\nname='Work'\nprovider='github'\nhost='code.example'\n[[server]]\nname='Other'\nprovider='github'\nhost='CODE.EXAMPLE'";
        let error = custom_profiles(config).err().unwrap();
        assert!(error.to_string().contains("Duplicate CLI profile"));
    }
}
