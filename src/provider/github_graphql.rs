use std::collections::HashMap;

use serde_json::json;

use super::*;

#[derive(Deserialize)]
struct Envelope<T> { data: Option<T>, errors: Option<Vec<GraphError>> }

#[derive(Deserialize)]
struct GraphError { #[serde(rename = "type")] kind: Option<String> }

#[derive(Deserialize)]
struct Node<T> { node: Option<T> }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    id: String,
    number: u64,
    head_ref_oid: String,
    base_ref_oid: String,
    review_decision: Option<String>,
    review_threads: Option<Threads>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Threads { nodes: Vec<Option<Thread>>, page_info: PageInfo }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo { has_next_page: bool, end_cursor: Option<String> }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread { id: String, is_resolved: bool, comments: Roots }

#[derive(Deserialize)]
struct Roots { nodes: Vec<Option<Id>> }

#[derive(Deserialize)]
struct Id { id: String }

pub(super) struct ThreadSummary { pub(super) id: String, pub(super) is_resolved: bool }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadState {
    id: String,
    is_resolved: bool,
    viewer_can_resolve: bool,
    viewer_can_unresolve: bool,
    pull_request: Id,
}

// https://docs.github.com/en/graphql/reference/pulls#pullrequestreviewthread
const THREADS: &str = "query($id: ID!, $cursor: String) { node(id: $id) { ... on PullRequest {
    id number headRefOid baseRefOid
    reviewThreads(first: 30, after: $cursor) {
        nodes { id isResolved comments(first: 1) { nodes { id } } }
        pageInfo { hasNextPage endCursor }
    }
} } }";

const REVIEW_DECISION: &str = "query($id: ID!) { node(id: $id) { ... on PullRequest {
    id number headRefOid baseRefOid reviewDecision
} } }";

const THREAD_STATE: &str = "query($id: ID!) { node(id: $id) { ... on PullRequestReviewThread {
    id isResolved viewerCanResolve viewerCanUnresolve pullRequest { id }
} } }";

const RESOLVE: &str = "mutation($id: ID!) { change: resolveReviewThread(input: {threadId: $id}) { thread { id isResolved } } }";
const UNRESOLVE: &str = "mutation($id: ID!) { change: unresolveReviewThread(input: {threadId: $id}) { thread { id isResolved } } }";

impl ProviderClient {
    fn github_graphql<T: DeserializeOwned>(&self, query: &'static str, variables: Value, mutation: bool) -> Result<T> {
        let url = self.service.graphql.clone().ok_or(ProviderError::Unsupported("GitHub GraphQL is not available for this provider"))?;
        let response = self.send_with_intent(Method::POST, url, Some(&json!({"query": query, "variables": variables})), mutation)?;
        let unavailable = if mutation { ProviderError::OutcomeUnknown } else { ProviderError::InvalidResponse };
        let data: Envelope<T> = decode(response).map_err(|error| if mutation { ProviderError::OutcomeUnknown } else { error })?;
        if let Some(error) = data.errors.as_deref().and_then(|errors| errors.first()) {
            return Err(match error.kind.as_deref() {
                Some("FORBIDDEN") => ProviderError::Forbidden,
                Some("NOT_FOUND") => ProviderError::NotFound,
                Some("RATE_LIMITED") => ProviderError::RateLimited,
                _ => unavailable,
            });
        }
        data.data.ok_or(unavailable)
    }

    pub(super) fn github_threads(&self, review: &Review) -> Result<HashMap<String, ThreadSummary>> {
        let id = review_node(review)?;
        let mut result = HashMap::new();
        let mut cursor = None;
        for _ in 0..LIST_PAGES {
            let envelope: Node<Pull> = self.github_graphql(THREADS, json!({"id": id, "cursor": cursor}), false)?;
            let pull = validated_pull(envelope, review, id)?;
            let threads = pull.review_threads.ok_or(ProviderError::InvalidResponse)?;
            for row in threads.nodes.into_iter().flatten() {
                if let Some(root) = row.comments.nodes.into_iter().flatten().next() {
                    result.insert(root.id, ThreadSummary { id: row.id, is_resolved: row.is_resolved });
                }
            }
            if !threads.page_info.has_next_page { break; }
            let next = threads.page_info.end_cursor.ok_or(ProviderError::InvalidResponse)?;
            if cursor.as_ref() == Some(&next) { return Err(ProviderError::InvalidResponse); }
            cursor = Some(next);
        }
        Ok(result)
    }

    pub(super) fn github_review_decision(&self, review: &Review) -> Result<Option<bool>> {
        let id = review_node(review)?;
        let data = self.github_graphql(REVIEW_DECISION, json!({"id": id}), false)?;
        Ok(match validated_pull(data, review, id)?.review_decision.as_deref() {
            Some("APPROVED") => Some(true),
            Some("CHANGES_REQUESTED" | "REVIEW_REQUIRED") => Some(false),
            _ => None,
        })
    }

    pub(super) fn github_resolve_thread(&self, review: &Review, thread: &str, resolved: bool) -> Result<Mutation> {
        #[derive(Deserialize)]
        struct Changed { change: Option<Payload> }
        #[derive(Deserialize)]
        struct Payload { thread: Option<Updated> }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Updated { id: String, is_resolved: bool }

        let id = review_node(review)?;
        let current: Node<ThreadState> = self.github_graphql(THREAD_STATE, json!({"id": thread}), false)?;
        let current = current.node.ok_or(ProviderError::NotFound)?;
        if current.id != thread || current.pull_request.id != id { return Err(ProviderError::Stale); }
        if current.is_resolved == resolved { return Ok(Mutation::Applied); }
        if !(if resolved { current.viewer_can_resolve } else { current.viewer_can_unresolve }) {
            return Err(ProviderError::Forbidden);
        }
        let query = if resolved { RESOLVE } else { UNRESOLVE };
        let response: Changed = self.github_graphql(query, json!({"id": thread}), true)?;
        if response.change.and_then(|payload| payload.thread).is_some_and(|row| row.id == thread && row.is_resolved == resolved) {
            Ok(Mutation::Applied)
        } else { Err(ProviderError::OutcomeUnknown) }
    }
}

fn review_node(review: &Review) -> Result<&str> {
    review.node_id.as_deref().filter(|id| !id.is_empty())
        .ok_or(ProviderError::Unavailable("GitHub did not expose this pull request's GraphQL identity"))
}

fn validated_pull(result: Node<Pull>, review: &Review, id: &str) -> Result<Pull> {
    let pull = result.node.ok_or(ProviderError::NotFound)?;
    let base = review.diff_refs.as_ref().map(|refs| refs.base_sha.as_str()).unwrap_or(&review.base_sha);
    if pull.id != id || pull.number != review.number || pull.head_ref_oid != review.head_sha || pull.base_ref_oid != base {
        return Err(ProviderError::Stale);
    }
    Ok(pull)
}
