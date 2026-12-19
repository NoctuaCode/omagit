use std::collections::HashSet;

use serde_json::json;

use super::github::{github_array, github_graphql_data, github_string};
use super::*;

// The owner-affiliation default excludes organization membership.
// https://docs.github.com/en/graphql/reference/users#object-user
const REPOSITORIES: &str = r#"
query ReviewRepositories($cursor: String, $states: [PullRequestState!]!) {
  viewer {
    repositories(first: 100, after: $cursor,
      affiliations: [OWNER, COLLABORATOR, ORGANIZATION_MEMBER],
      ownerAffiliations: [OWNER, COLLABORATOR, ORGANIZATION_MEMBER],
      orderBy: {field: CREATED_AT, direction: ASC}) {
      nodes {
        nameWithOwner
        pullRequests(first: 1, states: $states) { totalCount }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}
"#;

impl Server {
    pub(super) fn github_catalog(
        &self,
        filter: Filter,
        publish: impl FnMut(Vec<Repository>) -> io::Result<bool>,
    ) -> io::Result<()> {
        let state = match filter {
            Filter::Open => "OPEN",
            Filter::Closed => "CLOSED",
            Filter::Merged => "MERGED",
        };
        scan_repositories(
            |cursor| {
                self.api(
                    "graphql",
                    "POST",
                    Some(json!({
                        "query": REPOSITORIES,
                        "variables": { "cursor": cursor, "states": [state] },
                    })),
                )
            },
            publish,
        )
    }
}

fn scan_repositories(
    mut fetch: impl FnMut(Option<&str>) -> io::Result<Value>,
    mut publish: impl FnMut(Vec<Repository>) -> io::Result<bool>,
) -> io::Result<()> {
    let mut cursor: Option<String> = None;
    let mut previous = HashSet::new();
    loop {
        let data = github_graphql_data(fetch(cursor.as_deref())?)?;
        let connection = &data["viewer"]["repositories"];
        let mut repositories = Vec::new();
        for node in github_array(connection, "nodes")? {
            let path = github_string(node, "nameWithOwner")?;
            let count = node["pullRequests"]["totalCount"].as_u64().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "GitHub response has an invalid pull request count.",
                )
            })?;
            if count > 0 {
                repositories.push(Repository {
                    path: path.to_owned(),
                    count: Some(count),
                });
            }
        }

        let page_info = &connection["pageInfo"];
        let has_next = match page_info["hasNextPage"].as_bool() {
            Some(false) => false,
            Some(true) => {
                let next = github_string(page_info, "endCursor")?;
                if let Some(current) = cursor.take() {
                    previous.insert(current);
                }
                if previous.contains(next) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "GitHub repository pagination repeated a cursor.",
                    ));
                }
                cursor = Some(next.to_owned());
                true
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "GitHub response did not contain repository pagination data.",
                ));
            }
        };
        if !publish(repositories)? || !has_next {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(nodes: Value, cursor: Option<&str>) -> Value {
        json!({ "data": { "viewer": { "repositories": {
            "nodes": nodes,
            "pageInfo": { "hasNextPage": cursor.is_some(), "endCursor": cursor },
        } } } })
    }

    #[test]
    fn github_catalog_keeps_exact_counts_after_a_page_without_matches() {
        let mut repositories = Vec::new();
        scan_repositories(
            |cursor| {
                Ok(match cursor {
                    None => page(
                        json!([{ "nameWithOwner": "account/empty", "pullRequests": { "totalCount": 0 } }]),
                        Some("page-2"),
                    ),
                    Some("page-2") => page(
                        json!([
                            { "nameWithOwner": "team/project", "pullRequests": { "totalCount": 1200 } },
                            { "nameWithOwner": "other/project", "pullRequests": { "totalCount": 1 } },
                        ]),
                        None,
                    ),
                    Some(_) => panic!("unexpected cursor"),
                })
            },
            |page| {
                repositories.extend(page);
                Ok(true)
            },
        )
        .unwrap();
        let rows: Vec<_> = repositories
            .iter()
            .map(|repo| (repo.path.as_str(), repo.count))
            .collect();
        assert_eq!(
            rows,
            [("team/project", Some(1200)), ("other/project", Some(1))]
        );
    }

    #[test]
    fn github_catalog_rejects_a_cursor_cycle() {
        let mut pages = ["a", "b", "a"].into_iter();
        let result = scan_repositories(
            |_| Ok(page(json!([]), Some(pages.next().unwrap()))),
            |_| Ok(true),
        );
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::InvalidData));
    }

    #[test]
    fn github_catalog_does_not_treat_an_unknown_count_as_zero() {
        let result = scan_repositories(
            |_| {
                Ok(page(
                    json!([{ "nameWithOwner": "team/project", "pullRequests": null }]),
                    None,
                ))
            },
            |_| Ok(true),
        );
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::InvalidData));
    }

    #[test]
    fn first_catalog_page_is_usable_without_fetching_the_next_page() {
        scan_repositories(
            |cursor| {
                assert_eq!(cursor, None, "the consumer stopped after the first page");
                Ok(page(
                    json!([{ "nameWithOwner": "team/project", "pullRequests": { "totalCount": 2 } }]),
                    Some("page-2"),
                ))
            },
            |repositories| {
                assert_eq!(repositories[0].path, "team/project");
                Ok(false)
            },
        )
        .unwrap();
    }
}
