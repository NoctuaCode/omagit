use serde_json::json;

use super::{Forge, Path, Project, Value, encoded, io, number, valid_path};
mod variables;
pub(crate) use variables::Variable;

#[derive(Clone)]
pub(crate) struct Client {
    source: Project,
    server: Project,
}

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum Scope {
    Project,
    Group(String),
}

impl Scope {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Group(_) => "Group",
        }
    }

    fn endpoint(&self, id: u64) -> String {
        match self {
            Self::Project => format!("projects/{id}"),
            Self::Group(_) => format!("groups/{id}"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Input {
    Text,
    Description,
    Toggle,
    Choice(&'static [&'static str]),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Category {
    General,
    Access,
    Repository,
    MergeRequests,
    CiCd,
}

impl Category {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Access => "Access & permissions",
            Self::Repository => "Repository",
            Self::MergeRequests => "Merge requests",
            Self::CiCd => "CI/CD",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Field {
    key: &'static str,
    pub label: &'static str,
    pub category: Category,
    pub input: Input,
}

impl Field {
    const fn new(category: Category, key: &'static str, label: &'static str, input: Input) -> Self {
        Self {
            key,
            label,
            category,
            input,
        }
    }

    fn value(self, record: &Value) -> Option<Value> {
        let value = record.get(self.key)?;
        match self.input {
            Input::Toggle if value.is_boolean() => Some(value.clone()),
            Input::Toggle => None,
            _ if value.is_string() => Some(value.clone()),
            Input::Description | Input::Text if value.is_null() => Some(json!("")),
            _ => None,
        }
    }

    pub(crate) fn parse(self, text: &str) -> io::Result<Value> {
        use Input::*;
        let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
        match self.input {
            Toggle => match text {
                "true" => Ok(json!(true)),
                "false" => Ok(json!(false)),
                _ => Err(invalid("Choose true or false.")),
            },
            Choice(choices) if choices.contains(&text) => Ok(json!(text)),
            Choice(_) => Err(invalid("Choose one of the listed values.")),
            Text if text.trim().is_empty() => Err(invalid("This setting cannot be empty.")),
            Text | Description
                if text.chars().all(|ch| {
                    !ch.is_control()
                        || (matches!(self.input, Description) && matches!(ch, '\n' | '\t'))
                }) =>
            {
                Ok(json!(text))
            }
            _ => Err(invalid("Remove control characters before saving.")),
        }
    }
}

use Category::{Access, CiCd, General, MergeRequests, Repository};

const COMMON: &[Field] = &[
    Field::new(General, "name", "Name", Input::Text),
    Field::new(General, "description", "Description", Input::Description),
    Field::new(
        Access,
        "visibility",
        "Visibility",
        Input::Choice(&["private", "internal", "public"]),
    ),
    Field::new(
        Access,
        "request_access_enabled",
        "Access requests",
        Input::Toggle,
    ),
    Field::new(Repository, "default_branch", "Default branch", Input::Text),
    Field::new(Repository, "lfs_enabled", "Git LFS", Input::Toggle),
    Field::new(CiCd, "auto_devops_enabled", "Auto DevOps", Input::Toggle),
];
const PROJECT: &[Field] = &[
    Field::new(
        MergeRequests,
        "merge_method",
        "Merge method",
        Input::Choice(&["merge", "rebase_merge", "ff"]),
    ),
    Field::new(
        MergeRequests,
        "only_allow_merge_if_pipeline_succeeds",
        "Require passing pipeline",
        Input::Toggle,
    ),
    Field::new(
        MergeRequests,
        "only_allow_merge_if_all_discussions_are_resolved",
        "Require resolved threads",
        Input::Toggle,
    ),
    Field::new(
        MergeRequests,
        "remove_source_branch_after_merge",
        "Delete source branch",
        Input::Toggle,
    ),
];
const GROUP: &[Field] = &[
    Field::new(
        Access,
        "project_creation_level",
        "Who can create projects",
        Input::Choice(&["noone", "maintainer", "developer"]),
    ),
    Field::new(
        Access,
        "subgroup_creation_level",
        "Who can create subgroups",
        Input::Choice(&["owner", "maintainer"]),
    ),
];

pub(crate) struct Snapshot {
    id: u64,
    pub editable: bool,
    pub fields: Vec<(Field, Value)>,
}

impl Snapshot {
    fn from_record(scope: &Scope, record: &Value, editable: bool) -> io::Result<Self> {
        let specific = match scope {
            Scope::Project => PROJECT,
            Scope::Group(_) => GROUP,
        };
        let mut fields: Vec<_> = COMMON
            .iter()
            .chain(specific)
            .filter_map(|&field| Some((field, field.value(record)?)))
            .collect();
        fields.sort_by_key(|(field, _)| field.category);
        Ok(Self {
            id: number(record, "id")?,
            editable,
            fields,
        })
    }
}

impl Client {
    pub(crate) fn open(root: Option<&Path>, project: Option<Project>) -> io::Result<Self> {
        let project = match (project, root) {
            (Some(project), _) => project,
            (None, Some(root)) => Project::discover(root)?,
            _ => return Err(io::Error::other("Select a GitLab project in Projects (0).")),
        };
        if project.forge != Forge::Gitlab {
            return Err(io::Error::other(
                "Project and group settings are available for GitLab projects.",
            ));
        }
        let server = project.pinned()?;
        Ok(Self {
            source: project,
            server,
        })
    }

    pub(crate) fn reauthenticate(self) -> io::Result<Self> {
        let server = self.source.pinned()?;
        Ok(Self {
            source: self.source,
            server,
        })
    }

    pub(crate) fn identity(&self) -> String {
        self.source.identity()
    }

    pub(crate) fn group_identity(&self, path: &str) -> String {
        format!("{}/{path}", self.source.host)
    }

    pub(crate) fn load(&self, scope: &Scope) -> io::Result<(Snapshot, Vec<Scope>)> {
        let server = &self.server;
        match scope {
            Scope::Project => {
                // https://docs.gitlab.com/api/projects/#retrieve-a-project
                let record =
                    server.api(&format!("projects/{}", encoded(&server.path)), "GET", None)?;
                let editable = ["project_access", "group_access"].iter().any(|role| {
                    record["permissions"][role]["access_level"]
                        .as_u64()
                        .is_some_and(|level| level >= 40)
                }) || server
                    .api("user", "GET", None)
                    .is_ok_and(|user| user["is_admin"].as_bool() == Some(true));
                Ok((
                    Snapshot::from_record(scope, &record, editable)?,
                    groups(&record["namespace"]),
                ))
            }
            Scope::Group(path) => {
                let record = self.group_record(path)?;
                let id = number(&record, "id")?;
                let editable = server.api("user", "GET", None).is_ok_and(|user| {
                    user["is_admin"].as_bool() == Some(true)
                        || number(&user, "id").is_ok_and(|user| {
                            // https://docs.gitlab.com/api/group_members/#get-a-member-of-a-group-including-inherited-and-invited-members
                            server
                                .api(&format!("groups/{id}/members/all/{user}"), "GET", None)
                                .is_ok_and(|member| member["access_level"].as_u64() == Some(50))
                        })
                });
                Ok((Snapshot::from_record(scope, &record, editable)?, Vec::new()))
            }
        }
    }

    fn group_record(&self, path: &str) -> io::Result<Value> {
        // https://docs.gitlab.com/api/groups/#retrieve-a-group
        self.server.api(
            &format!("groups/{}?with_projects=false", encoded(path)),
            "GET",
            None,
        )
    }

    pub(crate) fn save(
        &self,
        scope: &Scope,
        id: u64,
        field: Field,
        value: Value,
    ) -> io::Result<Value> {
        // https://docs.gitlab.com/api/projects/#edit-a-project
        // https://docs.gitlab.com/api/groups/#update-group-attributes
        let record = self.server.api(
            &scope.endpoint(id),
            "PUT",
            Some(json!({(field.key): value})),
        )?;
        field.value(&record).ok_or_else(|| {
            io::Error::other("GitLab did not return the saved value. Refresh before editing again.")
        })
    }
}

impl Snapshot {
    pub(crate) fn target(&self) -> u64 {
        self.id
    }
}

fn groups(namespace: &Value) -> Vec<Scope> {
    let mut scopes = vec![Scope::Project];
    if namespace["kind"].as_str() == Some("group")
        && let Some(mut path) = namespace["full_path"].as_str()
        && valid_path(&format!("{path}/project"))
    {
        loop {
            scopes.push(Scope::Group(path.into()));
            let Some((parent, _)) = path.rsplit_once('/') else {
                break;
            };
            path = parent;
        }
    }
    scopes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_namespace_distinguishes_subgroups_from_personal_projects() {
        let paths = groups(&json!({"kind": "group", "full_path": "team/area/core"}));
        assert_eq!(
            paths,
            [
                Scope::Project,
                Scope::Group("team/area/core".into()),
                Scope::Group("team/area".into()),
                Scope::Group("team".into()),
            ]
        );
        let personal = groups(&json!({"kind": "user", "full_path": "alice"}));
        assert!(matches!(personal.as_slice(), [Scope::Project]));
    }

    #[test]
    fn settings_allowlist_ignores_secrets_and_missing_fields() {
        let snapshot = Snapshot::from_record(&Scope::Group("team".into()), &json!({
            "id": 1, "name": "Team", "description": null, "runners_token": "secret", "merge_method": "ff"
        }), true).unwrap();
        assert_eq!(
            snapshot
                .fields
                .iter()
                .map(|(field, value)| (field.label, value.as_str()))
                .collect::<Vec<_>>(),
            [("Name", Some("Team")), ("Description", Some(""))]
        );
    }
}
