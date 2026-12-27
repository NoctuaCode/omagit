use super::{Client, Scope, Value, encoded, io, json, number};

#[derive(Clone)]
pub(crate) struct Variable {
    pub key: String,
    pub environment: String,
    pub kind: &'static str,
    pub protected: bool,
    pub masked: bool,
    pub hidden: bool,
    pub value: Option<String>,
}

impl Variable {
    fn parse(mut record: Value) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "GitLab returned invalid variable metadata.",
            )
        };
        let Value::String(key) = record["key"].take() else {
            return Err(invalid());
        };
        let Value::String(environment) = record["environment_scope"].take() else {
            return Err(invalid());
        };
        if key.is_empty()
            || key.len() > 255
            || !key
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
            || environment.is_empty()
        {
            return Err(invalid());
        }
        let kind = match record["variable_type"].as_str() {
            Some("file") => "File",
            Some("env_var") => "Environment variable",
            _ => return Err(invalid()),
        };
        let hidden = record["hidden"].as_bool() == Some(true);
        // GitLab returns null for hidden variables, even to users who can update them.
        let value = match (hidden, record["value"].take()) {
            (false, Value::String(value)) => Some(value),
            _ => None,
        };
        Ok(Self {
            key,
            environment,
            kind,
            protected: record["protected"].as_bool() == Some(true),
            masked: record["masked"].as_bool() == Some(true),
            hidden,
            value,
        })
    }

    fn endpoint(&self, scope: &Scope, id: u64) -> String {
        format!(
            "{}/variables/{}?filter%5Benvironment_scope%5D={}",
            scope.endpoint(id),
            self.key,
            encoded(&self.environment)
        )
    }

    fn same_target(&self, other: &Self) -> bool {
        self.key == other.key && self.environment == other.environment
    }
}

impl Client {
    pub(crate) fn variables(
        &self,
        scope: &Scope,
        id: Option<u64>,
    ) -> io::Result<(u64, Vec<Variable>)> {
        let id = match (id, scope) {
            (Some(id), _) => id,
            (None, Scope::Group(path)) => number(&self.group_record(path)?, "id")?,
            (None, Scope::Project) => return Err(io::Error::other("Project ID unavailable.")),
        };
        // https://docs.gitlab.com/api/project_level_variables/#list-project-variables
        // https://docs.gitlab.com/api/group_level_variables/#list-all-group-variables
        let mut variables = self.server.map_pages(
            &format!("{}/variables", scope.endpoint(id)),
            Variable::parse,
        )?;
        variables.sort_unstable_by(|a, b| (&a.key, &a.environment).cmp(&(&b.key, &b.environment)));
        Ok((id, variables))
    }

    pub(crate) fn update_variable(
        &self,
        scope: &Scope,
        id: u64,
        variable: &Variable,
        value: String,
    ) -> io::Result<Variable> {
        // GitLab can fall back to another environment on group updates. Verify the
        // scoped lookup returns the intended record before sending a replacement.
        // https://docs.gitlab.com/api/group_level_variables/#update-a-group-variable
        // https://docs.gitlab.com/api/project_level_variables/#update-a-variable
        let endpoint = variable.endpoint(scope, id);
        let current = self
            .server
            .api(&endpoint, "GET", None)
            .and_then(Variable::parse)?;
        if !variable.same_target(&current) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The selected variable scope no longer resolves. Reload before editing.",
            ));
        }
        if current.value != variable.value {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "The variable value changed on GitLab. Reload before editing.",
            ));
        }
        let saved = Variable::parse(self.server.api(
            &endpoint,
            "PUT",
            Some(json!({"value": value})),
        )?)?;
        if !variable.same_target(&saved) {
            return Err(io::Error::other(
                "GitLab did not confirm the selected variable scope. Reload before editing.",
            ));
        }
        Ok(saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_distinguish_empty_masked_and_hidden_values() {
        let parse = |hidden, value: Value| {
            Variable::parse(json!({
                "key": "TOKEN", "environment_scope": "*", "variable_type": "env_var",
                "masked": true, "hidden": hidden, "value": value,
            }))
            .unwrap()
            .value
        };
        assert_eq!(parse(false, json!("")), Some(String::new()));
        assert_eq!(
            parse(false, json!("masked-value")).as_deref(),
            Some("masked-value")
        );
        assert_eq!(parse(true, json!("ignored")), None);
        assert_eq!(parse(false, Value::Null), None);
    }

    #[test]
    fn variables_target_the_exact_environment_in_each_scope() {
        let staging = Variable::parse(
            json!({"key":"DEPLOY_KEY", "environment_scope":"review/a&b*", "variable_type":"file"}),
        )
        .unwrap();
        let production = Variable::parse(
            json!({"key":"DEPLOY_KEY", "environment_scope":"production", "variable_type":"file"}),
        )
        .unwrap();
        assert!(!staging.same_target(&production));
        assert_eq!(
            staging.endpoint(&Scope::Project, 3),
            "projects/3/variables/DEPLOY_KEY?filter%5Benvironment_scope%5D=review%2Fa%26b%2A"
        );
        assert_eq!(
            production.endpoint(&Scope::Group("team".into()), 4),
            "groups/4/variables/DEPLOY_KEY?filter%5Benvironment_scope%5D=production"
        );
        assert!(Variable::parse(json!({"key":"DEPLOY_KEY", "variable_type":"file"})).is_err());
    }
}
