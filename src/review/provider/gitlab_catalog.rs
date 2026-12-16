use super::*;
use serde_json::json;
use std::collections::HashSet;

// Query memberships, not the host's public projects. Use visible nodes rather
// than `count`, which GitLab computes on the relation before node redaction.
// https://docs.gitlab.com/api/graphql/reference/queries/#projects
// https://docs.gitlab.com/api/graphql/#query-fields
const PROJECTS: &str = r#"
query ReviewProjects($after: String, $state: MergeRequestState!) {
  currentUser { id }
  projects(membership: true, sort: "id_desc", first: 25, after: $after) {
    nodes {
      fullPath
      mergeRequests(state: $state, first: 1) {
        nodes { iid }
        pageInfo { hasNextPage endCursor }
      }
    }
    pageInfo { hasNextPage endCursor }
  }
}
"#;

const REQUESTS: &str = r#"
query ReviewRequests($path: ID!, $after: String!, $state: MergeRequestState!) {
  project(fullPath: $path) {
    mergeRequests(state: $state, first: 25, after: $after) {
      nodes { iid }
      pageInfo { hasNextPage endCursor }
    }
  }
}
"#;

impl Server {
    pub(super) fn gitlab_catalog(&self, filter: Filter) -> io::Result<Vec<Repository>> {
        let state = match filter {
            Filter::Open => "opened",
            Filter::Closed => "closed",
            Filter::Merged => "merged",
        };
        let mut repositories = Vec::new();
        let mut cursor = Cursor::default();
        loop {
            let reply = self
                .gitlab_catalog_query(PROJECTS, json!({"after": cursor.after, "state": state}))?;
            let data = catalog_data(&reply)?;
            if !data["currentUser"]["id"].is_string() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "GitLab did not identify an authenticated account for the repository catalog.",
                ));
            }
            let projects = &data["projects"];
            for project in nodes(projects)? {
                let path = project["fullPath"]
                    .as_str()
                    .ok_or_else(|| invalid_catalog("missing project fullPath"))?;
                if let Some(repository) = self.gitlab_catalog_match(project, path, state)? {
                    repositories.push(repository);
                }
            }
            if !cursor.advance(next_cursor(projects)?)? {
                return Ok(repositories);
            }
        }
    }

    fn gitlab_catalog_match(
        &self,
        project: &Value,
        path: &str,
        state: &str,
    ) -> io::Result<Option<Repository>> {
        let mut cursor = Cursor::default();
        let mut reply = None;
        loop {
            let project = match &reply {
                Some(reply) => catalog_data(reply)?
                    .get("project")
                    .ok_or_else(|| invalid_catalog("missing project"))?,
                None => project,
            };
            match request_page(project)? {
                RequestPage::Match(count) => {
                    return Ok(Some(Repository {
                        path: path.to_owned(),
                        count,
                    }));
                }
                RequestPage::Empty => return Ok(None),
                // A page can have no visible nodes and still have a next page.
                RequestPage::Next(next) => cursor.advance(Some(next))?,
            };
            reply = Some(self.gitlab_catalog_query(
                REQUESTS,
                json!({"path": path, "after": cursor.after, "state": state}),
            )?);
        }
    }

    fn gitlab_catalog_query(&self, query: &str, variables: Value) -> io::Result<Value> {
        self.api(
            "graphql",
            "POST",
            Some(json!({"query": query, "variables": variables})),
        )
    }
}

fn invalid_catalog(detail: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Invalid GitLab repository catalog: {detail}."),
    )
}

fn catalog_data(reply: &Value) -> io::Result<&Value> {
    match reply.get("errors") {
        Some(Value::Array(errors)) if !errors.is_empty() => {
            return Err(io::Error::other(
                "GitLab rejected the repository catalog query. Check GraphQL support and the token's read_api scope.",
            ));
        }
        Some(Value::Array(_)) | None => {}
        _ => return Err(invalid_catalog("invalid GraphQL errors")),
    }
    reply
        .get("data")
        .filter(|value| value.is_object())
        .ok_or_else(|| invalid_catalog("missing GraphQL data"))
}

fn nodes(connection: &Value) -> io::Result<&[Value]> {
    connection["nodes"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid_catalog("missing connection nodes"))
}

fn next_cursor(connection: &Value) -> io::Result<Option<&str>> {
    let page = &connection["pageInfo"];
    match page["hasNextPage"].as_bool() {
        Some(false) => Ok(None),
        Some(true) => page["endCursor"]
            .as_str()
            .filter(|cursor| !cursor.is_empty())
            .map(Some)
            .ok_or_else(|| invalid_catalog("next page has no cursor")),
        None => Err(invalid_catalog("missing pagination metadata")),
    }
}

#[derive(Default)]
struct Cursor {
    after: Option<String>,
    previous: HashSet<String>,
}

impl Cursor {
    fn advance(&mut self, next: Option<&str>) -> io::Result<bool> {
        let Some(next) = next else {
            return Ok(false);
        };
        if self.after.as_deref() == Some(next) || self.previous.contains(next) {
            return Err(invalid_catalog("repeated pagination cursor"));
        }
        if let Some(previous) = self.after.replace(next.to_owned()) {
            self.previous.insert(previous);
        }
        Ok(true)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RequestPage<'a> {
    Empty,
    Next(&'a str),
    Match(Option<u64>),
}

fn request_page(project: &Value) -> io::Result<RequestPage<'_>> {
    if project.is_null() || project.get("mergeRequests") == Some(&Value::Null) {
        return Ok(RequestPage::Empty);
    }
    let requests = &project["mergeRequests"];
    let nodes = nodes(requests)?;
    let next = next_cursor(requests)?;
    if nodes.is_empty() {
        return Ok(next.map_or(RequestPage::Empty, RequestPage::Next));
    }
    if nodes.iter().any(|node| !node["iid"].is_string()) {
        return Err(invalid_catalog("missing merge request iid"));
    }
    Ok(RequestPage::Match(
        next.is_none().then_some(nodes.len() as u64),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reports_counts_when_all_visible_requests_were_seen() {
        let mut project = json!({"mergeRequests": {
            "nodes": [{"iid": "14"}],
            "pageInfo": {"hasNextPage": true, "endCursor": "next"}
        }});
        assert_eq!(request_page(&project).unwrap(), RequestPage::Match(None));
        project["mergeRequests"]["pageInfo"] = json!({"hasNextPage": false});
        assert_eq!(request_page(&project).unwrap(), RequestPage::Match(Some(1)));
    }

    #[test]
    fn follows_redacted_pages_without_inventing_a_match() {
        let mut project = json!({"mergeRequests": {
            "nodes": [],
            "pageInfo": {"hasNextPage": true, "endCursor": "next"}
        }});
        assert_eq!(request_page(&project).unwrap(), RequestPage::Next("next"));
        project["mergeRequests"]["pageInfo"] = json!({"hasNextPage": true, "endCursor": null});
        assert!(request_page(&project).is_err());
        project["mergeRequests"] = Value::Null;
        assert_eq!(request_page(&project).unwrap(), RequestPage::Empty);
    }

    #[test]
    fn refuses_partial_results_and_cyclic_pagination() {
        let reply = json!({
            "data": {"projects": {}},
            "errors": [{"message": "timeout"}]
        });
        assert!(catalog_data(&reply).is_err());

        let mut cursor = Cursor::default();
        cursor.advance(Some("a")).unwrap();
        cursor.advance(Some("b")).unwrap();
        assert!(cursor.advance(Some("a")).is_err());
    }
}
