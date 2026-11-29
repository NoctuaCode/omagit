use super::*;
use serde_json::json;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BranchProtection {
    pub name: String,
    pub allow_force_push: Option<bool>,
    pub code_owner_approval: Option<bool>,
    pub required_signatures: Option<bool>,
    pub inherited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Variable {
    pub key: String,
    pub scope: Option<String>,
    pub value: Option<String>,
    pub secret: bool,
}

#[derive(Deserialize)]
pub(crate) struct GitHubSecretKey {
    pub key_id: String,
    pub key: String,
}

pub(crate) enum ProjectSetting<'a> {
    CreateVariable { key: &'a str, scope: Option<&'a str>, value: &'a str },
    CreateMaskedVariable { key: &'a str, scope: Option<&'a str>, value: &'a str },
    ReplaceVariable { key: &'a str, scope: Option<&'a str>, value: &'a str },
    DeleteVariable { key: &'a str, scope: Option<&'a str> },
    DeleteSecret { key: &'a str },
    PutEncryptedSecret { key: &'a str, key_id: &'a str, encrypted_value: &'a str },
    AllowForcePush { branch: &'a str, before: bool, after: bool },
    RequireSignatures { branch: &'a str, before: bool, after: bool },
}

#[derive(Default)]
pub(crate) struct SettingsPermissions {
    pub protections: bool,
    pub automation: bool,
}

#[derive(Deserialize)]
struct ProtectedGitLabBranch {
    name: String,
    allow_force_push: bool,
    code_owner_approval_required: Option<bool>,
    #[serde(default)]
    inherited: bool,
}

#[derive(Deserialize)]
struct Enabled { enabled: bool }

#[derive(Deserialize)]
struct GitHubProtection {
    allow_force_pushes: Option<Enabled>,
    required_pull_request_reviews: Option<GitHubReviewsRule>,
    required_signatures: Option<Enabled>,
}

#[derive(Deserialize)]
struct GitHubReviewsRule { require_code_owner_reviews: bool }

#[derive(Deserialize)]
struct GitHubVariables { variables: Vec<GitHubVariable> }

#[derive(Deserialize)]
struct GitHubVariable { name: String, value: String }

#[derive(Deserialize)]
struct GitHubSecrets { secrets: Vec<SecretMetadata> }

#[derive(Deserialize)]
struct SecretMetadata { name: String }

#[derive(Deserialize)]
struct GitLabVariable {
    key: String,
    environment_scope: String,
    value: Option<String>,
    protected: Option<bool>,
    masked: Option<bool>,
    hidden: Option<bool>,
    raw: Option<bool>,
}

impl From<ProtectedGitLabBranch> for BranchProtection {
    fn from(row: ProtectedGitLabBranch) -> Self {
        Self { name: row.name, allow_force_push: Some(row.allow_force_push), code_owner_approval: row.code_owner_approval_required,
            required_signatures: None, inherited: row.inherited }
    }
}

impl GitLabVariable {
    fn into_public(self) -> Variable {
        let secret = (self.protected, self.masked, self.hidden) != (Some(false), Some(false), Some(false));
        Variable { key: self.key, scope: Some(self.environment_scope), secret, value: if secret { None } else { self.value } }
    }
}

impl ProviderClient {
    // https://docs.github.com/en/rest/branches/branches#list-branches
    // https://docs.gitlab.com/api/protected_branches/#list-protected-branches
    pub(crate) fn protected_branches(&self, project: &Project) -> Result<Vec<BranchProtection>> {
        match self.kind() {
            ProviderKind::GitHub => {
                #[derive(Deserialize)]
                struct Name { name: String }
                let mut url = self.branch_url(project, &[])?;
                url.query_pairs_mut().append_pair("protected", "true");
                Ok(self.list::<Name>(url)?.into_iter().map(|row| BranchProtection {
                    name: row.name, allow_force_push: None, code_owner_approval: None, required_signatures: None, inherited: false,
                }).collect())
            }
            ProviderKind::GitLab => Ok(self.list::<ProtectedGitLabBranch>(self.project_url(project, &["protected_branches"])?)?
                .into_iter().map(BranchProtection::from).collect()),
        }
    }

    // GitHub lists protection by concrete branch, but detailed policy requires separate permission.
    pub(crate) fn branch_protection(&self, project: &Project, name: &str) -> Result<BranchProtection> {
        match self.kind() {
            ProviderKind::GitHub => {
                let row: GitHubProtection = self.get(self.branch_url(project, &[name, "protection"])?)?;
                Ok(BranchProtection { name: name.into(), allow_force_push: row.allow_force_pushes.map(|flag| flag.enabled),
                    code_owner_approval: row.required_pull_request_reviews.map(|rule| rule.require_code_owner_reviews),
                    required_signatures: row.required_signatures.map(|flag| flag.enabled), inherited: false })
            }
            ProviderKind::GitLab => {
                let row: ProtectedGitLabBranch = self.get(self.project_url(project, &["protected_branches", name])?)?;
                if row.name != name { return Err(ProviderError::Stale); }
                Ok(row.into())
            }
        }
    }

    // https://docs.github.com/en/rest/actions/variables#list-repository-variables
    // https://docs.gitlab.com/api/project_level_variables/#list-project-variables
    pub(crate) fn variables(&self, project: &Project) -> Result<Vec<Variable>> {
        match self.kind() {
            ProviderKind::GitHub => {
                let url = self.project_url(project, &["actions", "variables"])?;
                let mut rows = Vec::new();
                for page in 1..=LIST_PAGES {
                    let (batch, next): (GitHubVariables, _) = self.page(url.clone(), page)?;
                    rows.extend(batch.variables.into_iter().map(|row| Variable {
                        key: row.name, scope: None, value: Some(row.value), secret: false,
                    }));
                    if !next { break; }
                }
                Ok(rows)
            }
            ProviderKind::GitLab => Ok(self.list::<GitLabVariable>(self.project_url(project, &["variables"])?)?
                .into_iter().map(GitLabVariable::into_public).collect()),
        }
    }

    // https://docs.github.com/en/rest/actions/secrets#list-repository-secrets
    pub(crate) fn secrets(&self, project: &Project) -> Result<Vec<Variable>> {
        if self.kind() != ProviderKind::GitHub {
            return Err(ProviderError::Unsupported("GitLab project secrets are protected, masked or hidden variables"));
        }
        let url = self.project_url(project, &["actions", "secrets"])?;
        let mut rows = Vec::new();
        for page in 1..=LIST_PAGES {
            let (batch, next): (GitHubSecrets, _) = self.page(url.clone(), page)?;
            rows.extend(batch.secrets.into_iter().map(|row| Variable { key: row.name, scope: None, value: None, secret: true }));
            if !next { break; }
        }
        Ok(rows)
    }

    // https://docs.github.com/en/rest/actions/secrets#get-a-repository-public-key
    pub(crate) fn github_secret_public_key(&self, project: &Project) -> Result<GitHubSecretKey> {
        if self.kind() != ProviderKind::GitHub {
            return Err(ProviderError::Unsupported("this service has no GitHub repository secret encryption key"));
        }
        let response: GitHubSecretKey = self.get(self.project_url(project, &["actions", "secrets", "public-key"])?)?;
        if response.key_id.is_empty() || response.key.is_empty() { return Err(ProviderError::InvalidResponse); }
        Ok(response)
    }

    // https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets
    // https://docs.gitlab.com/user/permissions/
    pub(crate) fn settings_permissions(&self, project: &Project) -> Result<SettingsPermissions> {
        #[derive(Deserialize)]
        struct Access { access_level: u32 }
        #[derive(Deserialize)]
        struct Permissions {
            admin: Option<bool>,
            maintain: Option<bool>,
            push: Option<bool>,
            project_access: Option<Access>,
            group_access: Option<Access>,
        }
        #[derive(Deserialize)]
        struct ProjectAccess { id: u64, permissions: Option<Permissions> }
        let access: ProjectAccess = self.get(self.project_url(project, &[])?)?;
        if access.id != project.id { return Err(ProviderError::Stale); }
        let Some(access) = access.permissions else { return Ok(SettingsPermissions::default()); };
        Ok(match self.kind() {
            ProviderKind::GitHub => SettingsPermissions {
                protections: access.admin == Some(true),
                automation: [access.admin, access.maintain, access.push].contains(&Some(true)),
            },
            ProviderKind::GitLab => {
                let maintainer = [access.project_access, access.group_access]
                    .into_iter().flatten().any(|role| role.access_level >= 40);
                SettingsPermissions { protections: maintainer, automation: maintainer }
            }
        })
    }

    pub(crate) fn update_settings(&self, project: &Project, setting: ProjectSetting<'_>) -> Result<Mutation> {
        let permissions = self.settings_permissions(project)?;
        let allowed = match &setting {
            ProjectSetting::AllowForcePush { .. } | ProjectSetting::RequireSignatures { .. } => permissions.protections,
            _ => permissions.automation,
        };
        if !allowed { return Err(ProviderError::Forbidden); }
        match setting {
            ProjectSetting::CreateVariable { key, scope, value } => self.create_variable(project, key, scope, value, false),
            ProjectSetting::CreateMaskedVariable { key, scope, value } => self.create_variable(project, key, scope, value, true),
            ProjectSetting::ReplaceVariable { key, scope, value } => self.update_variable(project, key, scope, Some(value)),
            ProjectSetting::DeleteVariable { key, scope } => self.update_variable(project, key, scope, None),
            ProjectSetting::DeleteSecret { key } => self.delete_secret(project, key),
            ProjectSetting::PutEncryptedSecret { key, key_id, encrypted_value } => self.put_encrypted_secret(project, key, key_id, encrypted_value),
            ProjectSetting::AllowForcePush { branch, before, after } => self.set_allow_force_push(project, branch, before, after),
            ProjectSetting::RequireSignatures { branch, before, after } => self.require_signatures(project, branch, before, after),
        }
    }

    fn create_variable(&self, project: &Project, key: &str, scope: Option<&str>, value: &str, masked: bool) -> Result<Mutation> {
        variable_key(key)?;
        match self.kind() {
            ProviderKind::GitHub => {
                github_scope(scope)?;
                if masked { return Err(ProviderError::Unsupported("GitHub secret creation or replacement requires sealed-box encryption")); }
                let url = self.project_url(project, &["actions", "variables"])?;
                self.setting_status(Method::POST, url, Some(&json!({"name": key, "value": value})), StatusCode::CREATED)?;
            }
            ProviderKind::GitLab => {
                let scope = scope.unwrap_or("*");
                super::collaboration::nonblank(scope, "a GitLab variable environment scope is required")?;
                let url = self.project_url(project, &["variables"])?;
                let response: GitLabVariable = self.write(Method::POST, url, Some(&json!({
                    "key": key, "value": value, "environment_scope": scope, "masked": masked, "protected": false, "raw": true,
                })))?;
                if response.key != key || response.environment_scope != scope || response.masked != Some(masked)
                    || response.value.as_deref() != Some(value) {
                    return Err(ProviderError::OutcomeUnknown);
                }
            }
        }
        Ok(Mutation::Applied)
    }

    fn update_variable(&self, project: &Project, key: &str, scope: Option<&str>, value: Option<&str>) -> Result<Mutation> {
        variable_key(key)?;
        match self.kind() {
            ProviderKind::GitHub => {
                github_scope(scope)?;
                let url = self.project_url(project, &["actions", "variables", key])?;
                let current: GitHubVariable = self.get(url.clone())?;
                if !current.name.eq_ignore_ascii_case(key) { return Err(ProviderError::Stale); }
                match value {
                    Some(value) => self.setting_status(Method::PATCH, url, Some(&json!({"value": value})), StatusCode::NO_CONTENT)?,
                    None => self.setting_status(Method::DELETE, url, None, StatusCode::NO_CONTENT)?,
                }
            }
            ProviderKind::GitLab => {
                let scope = scope.unwrap_or("*");
                super::collaboration::nonblank(scope, "a GitLab variable environment scope is required")?;
                let mut url = self.project_url(project, &["variables", key])?;
                url.query_pairs_mut().append_pair("filter[environment_scope]", scope);
                let current: GitLabVariable = self.get(url.clone())?;
                if current.key != key || current.environment_scope != scope { return Err(ProviderError::Stale); }
                if let Some(value) = value {
                    // Preserve expansion explicitly; some GitLab versions default raw to true on update.
                    let raw = current.raw.ok_or(ProviderError::Unavailable("GitLab did not expose this variable's expansion policy"))?;
                    let updated: GitLabVariable = self.write(Method::PUT, url, Some(&json!({"value": value, "raw": raw})))?;
                    if updated.key != key || updated.environment_scope != scope || updated.raw != Some(raw)
                        || updated.value.as_deref() != Some(value) {
                        return Err(ProviderError::OutcomeUnknown);
                    }
                } else {
                    self.setting_status(Method::DELETE, url, None, StatusCode::NO_CONTENT)?;
                }
            }
        }
        Ok(Mutation::Applied)
    }

    // https://docs.github.com/en/rest/actions/secrets#create-or-update-a-repository-secret
    fn put_encrypted_secret(&self, project: &Project, key: &str, key_id: &str, encrypted_value: &str) -> Result<Mutation> {
        if self.kind() != ProviderKind::GitHub {
            return Err(ProviderError::Unsupported("GitLab uses masked or protected variables, not encrypted GitHub secrets"));
        }
        variable_key(key)?;
        if encrypted_value.len() < 64 || !encrypted_value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')) {
            return Err(ProviderError::InvalidInput("the secret must be sealed and encoded as standard base64"));
        }
        if self.github_secret_public_key(project)?.key_id != key_id { return Err(ProviderError::Stale); }
        let url = self.project_url(project, &["actions", "secrets", key])?;
        let response = self.send(Method::PUT, url, Some(&json!({"key_id": key_id, "encrypted_value": encrypted_value})))?;
        if !matches!(response.status(), StatusCode::CREATED | StatusCode::NO_CONTENT) {
            return Err(ProviderError::OutcomeUnknown);
        }
        Ok(Mutation::Applied)
    }

    fn delete_secret(&self, project: &Project, key: &str) -> Result<Mutation> {
        if self.kind() != ProviderKind::GitHub {
            return Err(ProviderError::Unsupported("delete the exact GitLab variable key and environment scope instead"));
        }
        variable_key(key)?;
        let url = self.project_url(project, &["actions", "secrets", key])?;
        let metadata: SecretMetadata = self.get(url.clone())?;
        if !metadata.name.eq_ignore_ascii_case(key) { return Err(ProviderError::Stale); }
        self.setting_status(Method::DELETE, url, None, StatusCode::NO_CONTENT)?;
        Ok(Mutation::Applied)
    }

    fn set_allow_force_push(&self, project: &Project, branch: &str, before: bool, after: bool) -> Result<Mutation> {
        if self.kind() != ProviderKind::GitLab {
            return Err(ProviderError::Unsupported("GitHub force-push rule changes require replacing unrelated protection settings"));
        }
        let current = self.branch_protection(project, branch)?;
        if current.inherited { return Err(ProviderError::Unsupported("GitLab group-inherited protections are read-only here")); }
        if current.allow_force_push != Some(before) { return Err(ProviderError::Stale); }
        if before != after {
            let url = self.project_url(project, &["protected_branches", branch])?;
            let updated: ProtectedGitLabBranch = self.write(Method::PATCH, url, Some(&json!({"allow_force_push": after})))?;
            if updated.name != branch || updated.allow_force_push != after { return Err(ProviderError::OutcomeUnknown); }
        }
        Ok(Mutation::Applied)
    }

    // https://docs.github.com/en/rest/branches/branch-protection#create-commit-signature-protection
    fn require_signatures(&self, project: &Project, branch: &str, before: bool, after: bool) -> Result<Mutation> {
        if self.kind() != ProviderKind::GitHub {
            return Err(ProviderError::Unsupported("GitLab does not expose this as a protected-branch setting"));
        }
        let current = self.branch_protection(project, branch)?;
        if current.required_signatures.unwrap_or(false) != before { return Err(ProviderError::Stale); }
        if before != after {
            let url = self.branch_url(project, &[branch, "protection", "required_signatures"])?;
            if after {
                let response: Enabled = self.write(Method::POST, url, None)?;
                if !response.enabled { return Err(ProviderError::OutcomeUnknown); }
            } else {
                self.setting_status(Method::DELETE, url, None, StatusCode::NO_CONTENT)?;
            }
        }
        Ok(Mutation::Applied)
    }

    fn setting_status(&self, method: Method, url: Url, body: Option<&Value>, expected: StatusCode) -> Result<()> {
        if self.send(method, url, body)?.status() != expected { return Err(ProviderError::OutcomeUnknown); }
        Ok(())
    }
}

fn variable_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > 255 || !key.bytes().all(|ch| ch.is_ascii_alphanumeric() || ch == b'_') {
        return Err(ProviderError::InvalidInput("a variable key may only contain letters, digits and underscores"));
    }
    Ok(())
}

fn github_scope(scope: Option<&str>) -> Result<()> {
    if scope.is_some() { return Err(ProviderError::Unsupported("GitHub environment and organization settings are not repository variables")); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_secrets_have_no_value_field_in_the_metadata_projection() {
        let row: SecretMetadata = serde_json::from_value(json!({"name":"TOKEN", "value":"secret content"})).unwrap();
        assert_eq!(row.name, "TOKEN");
    }

    #[test]
    fn gitlab_redacts_if_any_secret_flag_is_set_or_unknown() {
        for (protected, masked, hidden) in [(true, false, Some(false)), (false, true, Some(false)),
            (false, false, Some(true)), (false, false, None)] {
            let row = GitLabVariable { key: "KEY".into(), environment_scope: "*".into(), value: Some("secret content".into()),
                protected: Some(protected), masked: Some(masked), hidden, raw: None }.into_public();
            assert!(row.secret);
            assert!(row.value.is_none());
        }
        let row = GitLabVariable { key: "KEY".into(), environment_scope: "*".into(), value: Some("public value".into()),
            protected: Some(false), masked: Some(false), hidden: Some(false), raw: None }.into_public();
        assert_eq!(row.value.as_deref(), Some("public value"));
    }
}
