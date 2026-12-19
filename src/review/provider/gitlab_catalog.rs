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
    mergeRequests(state: $state, first: 100, after: $after) {
      nodes { iid }
      pageInfo { hasNextPage endCursor }
    }
  }
}
"#;

impl Server {
    pub(super) fn gitlab_catalog(
        &self,
        filter: Filter,
        mut publish: impl FnMut(Vec<Repository>) -> io::Result<bool>,
    ) -> io::Result<()> {
        let state = match filter {
            Filter::Open => "opened",
            Filter::Closed => "closed",
            Filter::Merged => "merged",
        };
        let mut cursor = Cursor::default();
        let mut pending_counts = Vec::new();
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
            let has_next = cursor.advance(next_cursor(projects)?)?;
            let mut repositories = Vec::new();
            for project in nodes(projects)? {
                let path = project["fullPath"]
                    .as_str()
                    .ok_or_else(|| invalid_catalog("missing project fullPath"))?;
                let mut scan = RequestScan::default();
                let mut more = scan.add_page(project)?;
                // A page can have no visible nodes and still have a next page.
                while more && scan.total == 0 {
                    more = self.gitlab_request_page(path, state, &mut scan)?;
                }
                if scan.total != 0 {
                    repositories.push(Repository {
                        path: path.to_owned(),
                        count: (!more).then_some(scan.total),
                    });
                    if more {
                        pending_counts.push((path.to_owned(), scan));
                    }
                }
            }
            if !publish(repositories)? {
                return Ok(());
            }
            if !has_next {
                break;
            }
        }

        // Finish counts after discovering repositories so large histories don't
        // delay showing the rest of the catalog.
        for (path, mut scan) in pending_counts {
            while self.gitlab_request_page(&path, state, &mut scan)? {
                if !publish(Vec::new())? {
                    return Ok(());
                }
            }
            if !publish(vec![Repository {
                path,
                count: Some(scan.total),
            }])? {
                break;
            }
        }
        Ok(())
    }

    fn gitlab_request_page(&self, path: &str, state: &str, scan: &mut RequestScan) -> io::Result<bool> {
        let reply = self.gitlab_catalog_query(
            REQUESTS,
            json!({"path": path, "after": scan.cursor.after, "state": state}),
        )?;
        let project = catalog_data(&reply)?
            .get("project")
            .ok_or_else(|| invalid_catalog("missing project"))?;
        scan.add_page(project)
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

#[derive(Default)]
struct RequestScan {
    total: u64,
    cursor: Cursor,
}

impl RequestScan {
    fn add_page(&mut self, project: &Value) -> io::Result<bool> {
        if project.is_null() || project.get("mergeRequests") == Some(&Value::Null) {
            return if self.cursor.after.is_some() {
                Err(invalid_catalog("lost access while counting merge requests"))
            } else {
                Ok(false)
            };
        }
        let requests = &project["mergeRequests"];
        let nodes = nodes(requests)?;
        if nodes.iter().any(|node| !node["iid"].is_string()) {
            return Err(invalid_catalog("missing merge request iid"));
        }
        let more = self.cursor.advance(next_cursor(requests)?)?;
        self.total += nodes.len() as u64;
        Ok(more)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_visible_requests_across_pages_including_a_redacted_page() {
        let mut scan = RequestScan::default();
        let project = |nodes, cursor: Option<&str>| {
            json!({"mergeRequests": {
                "nodes": nodes,
                "pageInfo": {"hasNextPage": cursor.is_some(), "endCursor": cursor}
            }})
        };
        assert!(
            scan.add_page(&project(json!([{"iid": "14"}]), Some("a")))
                .unwrap()
        );
        assert!(scan.add_page(&project(json!([]), Some("b"))).unwrap());
        assert!(
            !scan
                .add_page(&project(json!([{"iid": "2"}, {"iid": "3"}]), None))
                .unwrap()
        );
        assert_eq!(scan.total, 3);
    }

    #[test]
    fn does_not_report_a_partial_count_on_lost_access() {
        let mut scan = RequestScan::default();
        let project = json!({"mergeRequests": null});
        assert!(!scan.add_page(&project).unwrap());
        assert!(
            scan.add_page(&json!({"mergeRequests": {
                "nodes": [{"iid": "14"}],
                "pageInfo": {"hasNextPage": true, "endCursor": "next"}
            }}))
            .unwrap()
        );
        assert!(scan.add_page(&project).is_err());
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
