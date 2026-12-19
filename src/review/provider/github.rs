use super::*;
use serde_json::json;

const THREADS: &str = r#"
query($id: ID!, $cursor: String) {
  node(id: $id) {
    ... on PullRequest {
      headRefOid
      baseRefOid
      baseRef { target { oid } }
      statusCheckRollup { state }
      reviewThreads(first: 50, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id path diffSide line isOutdated isResolved viewerCanResolve
          comments(first: 50) {
            pageInfo { hasNextPage endCursor }
            nodes { author { login } body }
          }
        }
      }
    }
  }
}
"#;
const THREAD_COMMENTS: &str = r#"
query($id: ID!, $cursor: String!) {
  node(id: $id) {
    ... on PullRequestReviewThread {
      comments(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes { author { login } body }
      }
    }
  }
}
"#;
const BASE_TIP: &str = r#"
query($id: ID!) {
  node(id: $id) {
    ... on PullRequest { headRefOid baseRefOid baseRef { target { oid } } }
  }
}
"#;
const MERGE_SETTINGS: &str = r#"
query($id: ID!) {
  node(id: $id) {
    ... on PullRequest {
      headRefOid baseRefName isMergeQueueEnabled isInMergeQueue
      baseRef { refUpdateRule { requiresLinearHistory } }
      repository { mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed autoMergeAllowed }
    }
  }
}
"#;

impl Project {
    pub(super) fn github_list(&self, filter: Filter) -> io::Result<Vec<Summary>> {
        let state = match filter {
            Filter::Open => "open",
            Filter::Closed | Filter::Merged => "closed",
        };
        let repo = self.github_repo()?;
        self.pages(&format!(
            "{repo}/pulls?state={state}&sort=updated&direction=desc"
        ))?
        .iter()
        .filter(|pull| {
            let merged = pull["merged_at"].is_string();
            match filter {
                Filter::Open => true,
                Filter::Closed => !merged,
                Filter::Merged => merged,
            }
        })
        .map(|pull| {
            Ok(Summary {
                number: number(pull, "number")?,
                title: text(pull, "title"),
                draft: pull["draft"].as_bool() == Some(true),
            })
        })
        .collect()
    }

    pub(super) fn github_details(&self, id: u64) -> io::Result<Details> {
        let repo = self.github_repo()?;
        let pull = format!("{repo}/pulls/{id}");
        let data = self.api(&pull, "GET", None)?;
        let mut request = github_request(&data)?;
        let id = github_string(&data, "node_id")?;
        let base = github_string(&data["base"], "sha")?;
        request.diff_version = self.github_diff_version(id, &request.head, base)?;
        let expected_files = number(&data, "changed_files")?;
        let files = self.github_files(&pull)?;
        let (ci, mut threads) = self.github_threads(id, &request, &files)?;
        let issues = format!("{repo}/issues/{}", request.number);
        let mut conversation: Vec<_> = self
            .pages(&format!("{issues}/comments"))?
            .iter()
            .map(|comment| {
                let body = text(comment, "body");
                (
                    text(comment, "created_at"),
                    github_global_thread(comment, body),
                )
            })
            .collect();
        conversation.extend(
            self.pages(&format!("{pull}/reviews"))?
                .iter()
                .filter_map(|review| {
                    let body = github_review_summary(review)?;
                    Some((
                        text(review, "submitted_at"),
                        github_global_thread(review, body),
                    ))
                }),
        );
        conversation.sort_by(|(left, _), (right, _)| left.cmp(right));
        threads.extend(conversation.into_iter().map(|(_, thread)| thread));

        let warning = if expected_files > files.len() as u64 {
            format!(
                "GitHub returned {} of {expected_files} changed files.",
                files.len()
            )
        } else {
            String::new()
        };
        Ok(Details {
            request: request.into(),
            ci,
            threads,
            files,
            warning,
        })
    }

    pub(super) fn github_apply(&self, request: &Request, action: &Mutation) -> io::Result<()> {
        let repo = self.github_repo()?;
        let pull = format!("{repo}/pulls/{}", request.number);
        let issues = format!("{repo}/issues/{}", request.number);
        match action {
            Mutation::Approve => {
                let head = github_reviewed_head(request)?;
                self.github_current_pull(&pull, request, false)?;
                self.api(
                    &format!("{pull}/reviews"),
                    "POST",
                    Some(json!({
                        "event": "APPROVE", "commit_id": head,
                    })),
                )?;
            }
            Mutation::Merge | Mutation::AutoMerge => {
                self.github_merge(&pull, request, matches!(action, Mutation::AutoMerge))?;
            }
            Mutation::Draft(draft) => {
                let data = self.api(&pull, "GET", None)?;
                if data["draft"].as_bool() != Some(*draft) {
                    let (field, input_type) = if *draft {
                        (
                            "convertPullRequestToDraft",
                            "ConvertPullRequestToDraftInput",
                        )
                    } else {
                        (
                            "markPullRequestReadyForReview",
                            "MarkPullRequestReadyForReviewInput",
                        )
                    };
                    let value = self.github_mutate(
                        field,
                        input_type,
                        "pullRequest { isDraft }",
                        json!({
                            "pullRequestId": github_string(&data, "node_id")?,
                        }),
                    )?;
                    if value["pullRequest"]["isDraft"].as_bool() != Some(*draft) {
                        return Err(io::Error::other(
                            "GitHub did not confirm the new draft status.",
                        ));
                    }
                }
            }
            Mutation::Close => {
                self.api(&pull, "PATCH", Some(json!({ "state": "closed" })))?;
            }
            Mutation::Assign(login) => {
                let result = self.api(
                    &format!("{issues}/assignees"),
                    "POST",
                    Some(json!({ "assignees": [login] })),
                )?;
                let assigned = github_array(&result, "assignees")?.iter().any(|user| {
                    user["login"]
                        .as_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case(login))
                });
                if !assigned {
                    return Err(io::Error::other(
                        "GitHub did not assign that user; check the login and repository access.",
                    ));
                }
            }
            Mutation::Description(body) => {
                let current = self.api(&pull, "GET", None)?;
                unchanged_description(current["body"].as_str(), request)?;
                self.api(&pull, "PATCH", Some(json!({ "body": body })))?;
            }
            Mutation::Resolve(id) => {
                let result = self.github_mutate(
                    "resolveReviewThread",
                    "ResolveReviewThreadInput",
                    "thread { isResolved }",
                    json!({
                        "threadId": id,
                    }),
                )?;
                if result["thread"]["isResolved"].as_bool() != Some(true) {
                    return Err(io::Error::other(
                        "GitHub did not confirm that the review thread was resolved.",
                    ));
                }
            }
            Mutation::Comment(comment) => {
                if let Some(anchor) = &comment.anchor {
                    let head = github_reviewed_head(request)?;
                    self.github_current_pull(&pull, request, true)?;
                    let (side, line) = github_comment_position(anchor);
                    self.api(
                        &format!("{pull}/comments"),
                        "POST",
                        Some(json!({
                            "body": comment.body, "commit_id": head,
                            "path": anchor.new_path, "side": side, "line": line,
                        })),
                    )?;
                } else {
                    self.api(
                        &format!("{issues}/comments"),
                        "POST",
                        Some(json!({ "body": comment.body })),
                    )?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn github_check_inline_revision(&self, request: &Request) -> io::Result<()> {
        let repo = self.github_repo()?;
        self.github_current_pull(&format!("{repo}/pulls/{}", request.number), request, true)?;
        Ok(())
    }

    pub(super) fn github_identity(&self, number: u64) -> io::Result<String> {
        let repo = self.github_repo()?;
        let request = self.api(&format!("{repo}/pulls/{number}"), "GET", None)?;
        Ok(github_string(&request, "node_id")?.to_owned())
    }

    pub(super) fn github_repo(&self) -> io::Result<String> {
        let (owner, repo) = self
            .path
            .split_once('/')
            .filter(|(owner, repo)| !owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "A GitHub repository must have an owner and name.",
                )
            })?;
        Ok(format!("repos/{}/{}", encoded(owner), encoded(repo)))
    }

    fn github_graphql(&self, query: &str, variables: Value) -> io::Result<Value> {
        let response = self.api(
            "graphql",
            "POST",
            Some(json!({ "query": query, "variables": variables })),
        )?;
        github_graphql_data(response)
    }

    fn github_mutate(
        &self,
        field: &str,
        input_type: &str,
        selection: &str,
        input: Value,
    ) -> io::Result<Value> {
        // The query fragments are fixed application strings; user text and IDs are variables.
        let query = format!(
            "mutation($input: {input_type}!) {{ {field}(input: $input) {{ {selection} }} }}"
        );
        let mut data = self.github_graphql(&query, json!({ "input": input }))?;
        Ok(data[field].take())
    }

    fn github_files(&self, pull: &str) -> io::Result<Vec<DiffFile>> {
        let mut files = Vec::new();
        // GitHub caps this endpoint at 3,000 entries, even when the PR has more.
        for page in 1..=30 {
            let data = self.api(
                &format!("{pull}/files?per_page=100&page={page}"),
                "GET",
                None,
            )?;
            let rows = data.as_array().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "GitHub did not return a list of changed files.",
                )
            })?;
            files.extend(rows.iter().map(github_file));
            if rows.len() < 100 {
                break;
            }
        }
        Ok(files)
    }

    fn github_diff_version(&self, id: &str, head: &str, base: &str) -> io::Result<Vec<String>> {
        let data = self.github_graphql(BASE_TIP, json!({ "id": id }))?;
        let pull = &data["node"];
        if github_string(pull, "headRefOid")? != head || github_string(pull, "baseRefOid")? != base
        {
            return Err(github_diff_changed());
        }
        // GitHub can retain a PR's base metadata after the actual branch tip moves.
        Ok(vec![base.to_owned(), github_base_tip(pull)?.to_owned()])
    }

    fn github_threads(
        &self,
        id: &str,
        request: &Request,
        files: &[DiffFile],
    ) -> io::Result<(String, Vec<Thread>)> {
        let mut threads = Vec::new();
        let mut cursor = None;
        loop {
            let data = self.github_graphql(THREADS, json!({ "id": id, "cursor": cursor }))?;
            let pull = &data["node"];
            if github_string(pull, "headRefOid")? != request.head
                || Some(github_string(pull, "baseRefOid")?)
                    != request.diff_version.first().map(String::as_str)
                || Some(github_base_tip(pull)?) != request.diff_version.get(1).map(String::as_str)
            {
                return Err(github_diff_changed());
            }
            let page = &pull["reviewThreads"];
            for value in github_array(page, "nodes")? {
                let id = github_string(value, "id")?;
                let comments = &value["comments"];
                let mut notes = Vec::new();
                github_append_notes(&mut notes, comments)?;
                let mut next = github_next_cursor(comments, None)?;
                while let Some(cursor) = next {
                    let data = self
                        .github_graphql(THREAD_COMMENTS, json!({ "id": id, "cursor": cursor }))?;
                    let comments = &data["node"]["comments"];
                    github_append_notes(&mut notes, comments)?;
                    next = github_next_cursor(comments, Some(&cursor))?;
                }
                threads.push(Thread {
                    id: id.to_owned(),
                    anchor: github_anchor(value, files),
                    inline: true,
                    resolvable: value["viewerCanResolve"].as_bool() == Some(true),
                    resolved: value["isResolved"].as_bool() == Some(true),
                    outdated: value["isOutdated"].as_bool() == Some(true),
                    notes,
                });
            }
            cursor = github_next_cursor(page, cursor.as_deref())?;
            if cursor.is_none() {
                return Ok((github_ci(&pull["statusCheckRollup"]["state"]), threads));
            }
        }
    }

    fn github_current_pull(
        &self,
        endpoint: &str,
        request: &Request,
        require_diff: bool,
    ) -> io::Result<Value> {
        let data = self.api(endpoint, "GET", None)?;
        if github_string(&data["head"], "sha")? != github_reviewed_head(request)? {
            return Err(io::Error::other(
                "The GitHub pull request head changed. Refresh and review the new commit.",
            ));
        }
        github_check_target(github_string(&data["base"], "ref")?, request)?;
        if require_diff {
            let id = github_string(&data, "node_id")?;
            let base = github_string(&data["base"], "sha")?;
            if self.github_diff_version(id, &request.head, base)? != request.diff_version {
                return Err(github_diff_changed());
            }
        }
        Ok(data)
    }

    fn github_merge(&self, endpoint: &str, request: &Request, auto: bool) -> io::Result<()> {
        let head = github_reviewed_head(request)?;
        let data = self.github_current_pull(endpoint, request, false)?;
        let id = github_string(&data, "node_id")?;
        let settings = self.github_graphql(MERGE_SETTINGS, json!({ "id": id }))?;
        let pull = &settings["node"];
        if github_string(pull, "headRefOid")? != head {
            return Err(io::Error::other(
                "The GitHub pull request head changed. Refresh and review the new commit.",
            ));
        }
        github_check_target(github_string(pull, "baseRefName")?, request)?;
        let repo = &pull["repository"];
        let linear =
            pull["baseRef"]["refUpdateRule"]["requiresLinearHistory"].as_bool() == Some(true);
        let queued = pull["isMergeQueueEnabled"].as_bool() == Some(true);
        if queued && !auto {
            if pull["isInMergeQueue"].as_bool() != Some(true) {
                let value = self.github_mutate(
                    "enqueuePullRequest",
                    "EnqueuePullRequestInput",
                    "mergeQueueEntry { id }",
                    json!({
                        "pullRequestId": id, "expectedHeadOid": head,
                    }),
                )?;
                github_string(&value["mergeQueueEntry"], "id")?;
            }
            return Ok(());
        }
        if auto {
            if !queued && repo["autoMergeAllowed"].as_bool() != Some(true) {
                return Err(io::Error::other(
                    "GitHub auto-merge is disabled for this repository.",
                ));
            }
            let mut input = json!({ "pullRequestId": id, "expectedHeadOid": head });
            if !queued {
                input["mergeMethod"] = json!(github_merge_method(repo, linear)?.1);
            }
            let value = self.github_mutate(
                "enablePullRequestAutoMerge",
                "EnablePullRequestAutoMergeInput",
                "pullRequest { id }",
                input,
            )?;
            github_string(&value["pullRequest"], "id")?;
        } else {
            let method = github_merge_method(repo, linear)?.0;
            let value = self.api(
                &format!("{endpoint}/merge"),
                "PUT",
                Some(json!({
                    "sha": head, "merge_method": method,
                })),
            )?;
            if value["merged"].as_bool() != Some(true) {
                return Err(io::Error::other(
                    value["message"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("GitHub did not merge the pull request."),
                ));
            }
        }
        Ok(())
    }
}

fn github_request(value: &Value) -> io::Result<Request> {
    Ok(Request {
        number: number(value, "number")?,
        identity: text(value, "node_id"),
        title: text(value, "title"),
        author: text(&value["user"], "login"),
        created_at: text(value, "created_at"),
        updated_at: text(value, "updated_at"),
        status: match value["state"].as_str() {
            Some("open") => RequestStatus::Open,
            Some("closed") if value["merged_at"].is_string() => RequestStatus::Merged,
            Some("closed") => RequestStatus::Closed,
            _ => RequestStatus::Unknown,
        },
        source: text(&value["head"], "ref"),
        target: text(&value["base"], "ref"),
        draft: value["draft"].as_bool() == Some(true),
        head: text(&value["head"], "sha"),
        description: text(value, "body"),
        diff_version: Vec::new(),
    })
}

fn github_file(value: &Value) -> DiffFile {
    let new_path = text(value, "filename");
    let old_path = value["previous_filename"]
        .as_str()
        .unwrap_or(&new_path)
        .to_owned();
    DiffFile {
        old_path,
        new_path,
        patch: text(value, "patch"),
    }
}

fn github_base_tip(pull: &Value) -> io::Result<&str> {
    match pull.get("baseRef") {
        Some(Value::Null) => Ok(""), // The PR retains its base OID after branch deletion.
        Some(base) => github_string(&base["target"], "oid"),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "GitHub response did not contain the base ref.",
        )),
    }
}

fn github_reviewed_head(request: &Request) -> io::Result<&str> {
    if request.head.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refresh the pull request before acting on its head commit.",
        ));
    }
    Ok(&request.head)
}

fn github_check_target(target: &str, request: &Request) -> io::Result<()> {
    if target != request.target {
        return Err(io::Error::other(
            "The GitHub pull request target changed. Refresh and review the new target.",
        ));
    }
    Ok(())
}

fn github_diff_changed() -> io::Error {
    io::Error::other(
        "The GitHub pull request diff changed. Refresh and review the updated diff before using its line anchors.",
    )
}

pub(super) fn github_string<'a>(value: &'a Value, key: &str) -> io::Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("GitHub response is missing {key}."),
            )
        })
}

pub(super) fn github_array<'a>(value: &'a Value, key: &str) -> io::Result<&'a [Value]> {
    value[key].as_array().map(Vec::as_slice).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("GitHub response does not contain a {key} list."),
        )
    })
}

pub(super) fn github_graphql_data(mut response: Value) -> io::Result<Value> {
    // gh reports GraphQL errors through stderr; also reject errors in successful JSON replies.
    if let Some(errors) = response["errors"].as_array().filter(|v| !v.is_empty()) {
        let messages = errors
            .iter()
            .filter_map(|error| error["message"].as_str())
            .collect::<Vec<_>>()
            .join("; ");
        let message = if messages.is_empty() {
            "the request failed"
        } else {
            &messages
        };
        return Err(io::Error::other(format!("GitHub GraphQL: {message}")));
    }
    response
        .get_mut("data")
        .filter(|data| data.is_object())
        .map(Value::take)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "GitHub GraphQL response did not contain data.",
            )
        })
}

fn github_next_cursor(connection: &Value, previous: Option<&str>) -> io::Result<Option<String>> {
    let page_info = &connection["pageInfo"];
    match page_info["hasNextPage"].as_bool() {
        Some(false) => Ok(None),
        Some(true) => {
            let cursor = github_string(page_info, "endCursor")?;
            if Some(cursor) == previous {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "GitHub returned the same pagination cursor twice.",
                ));
            }
            Ok(Some(cursor.to_owned()))
        }
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "GitHub response did not contain pagination data.",
        )),
    }
}

fn github_append_notes(notes: &mut Vec<Note>, comments: &Value) -> io::Result<()> {
    notes.extend(github_array(comments, "nodes")?.iter().map(|comment| Note {
        author: text(&comment["author"], "login"),
        body: text(comment, "body"),
    }));
    Ok(())
}

fn github_global_thread(value: &Value, body: String) -> Thread {
    Thread {
        id: text(value, "node_id"),
        anchor: None,
        inline: false,
        resolvable: false,
        resolved: false,
        outdated: false,
        notes: vec![Note {
            author: text(&value["user"], "login"),
            body,
        }],
    }
}

fn github_review_summary(review: &Value) -> Option<String> {
    let body = review["body"].as_str().unwrap_or_default();
    let label = match review["state"].as_str()? {
        "APPROVED" => "Approved",
        "CHANGES_REQUESTED" => "Changes requested",
        "DISMISSED" => "Review dismissed",
        "COMMENTED" if !body.trim().is_empty() => return Some(body.to_owned()),
        _ => return None, // Pending reviews and submitted inline-only comments aren't summaries.
    };
    Some(if body.trim().is_empty() {
        label.to_owned()
    } else {
        format!("{label}\n\n{body}")
    })
}

fn github_ci(state: &Value) -> String {
    match state.as_str() {
        Some("SUCCESS") => "passed".to_owned(),
        Some("ERROR" | "FAILURE") => "failed".to_owned(),
        Some("EXPECTED" | "PENDING") => "pending".to_owned(),
        Some(other) => other.to_ascii_lowercase(),
        None => "no checks".to_owned(),
    }
}

fn github_merge_method(
    repository: &Value,
    linear: bool,
) -> io::Result<(&'static str, &'static str)> {
    for (flag, rest, graphql) in [
        ("mergeCommitAllowed", "merge", "MERGE"),
        ("squashMergeAllowed", "squash", "SQUASH"),
        ("rebaseMergeAllowed", "rebase", "REBASE"),
    ] {
        if !(linear && rest == "merge") && repository[flag].as_bool() == Some(true) {
            return Ok((rest, graphql));
        }
    }
    Err(io::Error::other(
        "No GitHub pull request merge method is enabled for this branch.",
    ))
}

fn github_anchor(thread: &Value, files: &[DiffFile]) -> Option<Anchor> {
    if thread["isOutdated"].as_bool() != Some(false) {
        return None;
    }
    let path = thread["path"].as_str()?;
    let line = usize::try_from(thread["line"].as_u64()?)
        .ok()
        .filter(|&n| n > 0)?;
    let side = match thread["diffSide"].as_str()? {
        "LEFT" => Side::Old,
        "RIGHT" => Side::New,
        _ => return None,
    };
    // GitHub identifies files by their current filename, even for the left side of a rename.
    let file = files.iter().find(|file| file.new_path == path)?;
    let other = github_patch_line(&file.patch, &side, line)?;
    Some(Anchor {
        old_path: file.old_path.clone(),
        new_path: file.new_path.clone(),
        side,
        line,
        other,
    })
}

// The outer Option means the row is in the diff; only a context row has a counterpart.
fn github_patch_line(patch: &str, side: &Side, line: usize) -> Option<Option<usize>> {
    let mut position = None;
    for row in patch.lines() {
        if let Some(header) = row.strip_prefix("@@ -") {
            let (old, header) = header.split_once(" +")?;
            let (new, _) = header.split_once(" @@")?;
            let start = |range: &str| range.split(',').next()?.parse::<usize>().ok();
            position = Some((start(old)?, start(new)?));
        } else if let Some((old, new)) = &mut position {
            match row.as_bytes().first() {
                Some(b' ') => {
                    let (here, there) = match side {
                        Side::Old => (*old, *new),
                        Side::New => (*new, *old),
                    };
                    if here == line {
                        return Some(Some(there));
                    }
                    *old += 1;
                    *new += 1;
                }
                Some(b'-') => {
                    if matches!(side, Side::Old) && *old == line {
                        return Some(None);
                    }
                    *old += 1;
                }
                Some(b'+') => {
                    if matches!(side, Side::New) && *new == line {
                        return Some(None);
                    }
                    *new += 1;
                }
                _ => {} // Includes the no-newline marker, which consumes neither side.
            }
        }
    }
    None
}

fn github_comment_position(anchor: &Anchor) -> (&'static str, usize) {
    // GitHub's REST API uses RIGHT for added and context lines and LEFT only for deletions.
    match (&anchor.side, anchor.other) {
        (Side::Old, None) => ("LEFT", anchor.line),
        (Side::Old, Some(right)) => ("RIGHT", right),
        (Side::New, _) => ("RIGHT", anchor.line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_request_distinguishes_merged_from_closed() {
        let mut value = json!({
            "number": 7, "state": "closed", "merged_at": "2026-10-02T08:40:00Z",
            "created_at": "2026-10-01T07:30:00Z", "updated_at": "2026-10-02T09:00:00Z"
        });
        let request = github_request(&value).unwrap();
        assert_eq!(request.status, RequestStatus::Merged);
        assert_eq!(request.created_at, "2026-10-01T07:30:00Z");
        assert_eq!(request.updated_at, "2026-10-02T09:00:00Z");
        value["merged_at"] = Value::Null;
        assert_eq!(github_request(&value).unwrap().status, RequestStatus::Closed);
    }

    #[test]
    fn github_keeps_renamed_context_coordinates_and_does_not_reattach_outdated_threads() {
        let files = [DiffFile {
            old_path: "old.rs".into(),
            new_path: "new.rs".into(),
            patch: "@@ -4,4 +8,4 @@\n before\n-old\n+new\n after\n last".into(),
        }];
        let mut thread =
            json!({ "path": "new.rs", "line": 6, "diffSide": "LEFT", "isOutdated": false });
        let anchor = github_anchor(&thread, &files).unwrap();
        assert_eq!((&*anchor.old_path, &*anchor.new_path), ("old.rs", "new.rs"));
        assert_eq!(github_comment_position(&anchor), ("RIGHT", 10));
        thread["line"] = json!(5);
        assert_eq!(
            github_comment_position(&github_anchor(&thread, &files).unwrap()),
            ("LEFT", 5)
        );
        thread["isOutdated"] = json!(true);
        assert!(github_anchor(&thread, &files).is_none());
    }

    #[test]
    fn github_does_not_attach_threads_to_lines_outside_the_patch() {
        let files = [DiffFile {
            old_path: "file".into(),
            new_path: "file".into(),
            patch: "@@ -20,2 +40,2 @@\n same\n-old\n+new".into(),
        }];
        let thread =
            json!({ "path": "file", "line": 21, "diffSide": "RIGHT", "isOutdated": false });
        assert!(github_anchor(&thread, &files).is_none());
    }

    #[test]
    fn github_rejects_partial_graphql_data_with_actionable_errors() {
        let error = github_graphql_data(json!({
            "data": { "node": null },
            "errors": [{ "message": "Repository access denied" }, { "message": "Check token scopes" }],
        })).unwrap_err();
        assert_eq!(
            error.to_string(),
            "GitHub GraphQL: Repository access denied; Check token scopes"
        );
    }

    #[test]
    fn github_only_selects_a_repository_enabled_merge_method() {
        let options = json!({ "mergeCommitAllowed": false, "squashMergeAllowed": false, "rebaseMergeAllowed": true });
        assert_eq!(
            github_merge_method(&options, false).unwrap(),
            ("rebase", "REBASE")
        );
        let options = json!({ "mergeCommitAllowed": true, "squashMergeAllowed": true });
        assert_eq!(
            github_merge_method(&options, true).unwrap(),
            ("squash", "SQUASH")
        );
        assert!(github_merge_method(&json!({ "mergeCommitAllowed": true }), true).is_err());
    }

    #[test]
    fn github_distinguishes_pending_checks_from_absent_checks() {
        assert_eq!(github_ci(&json!("EXPECTED")), "pending");
        assert_eq!(github_ci(&json!("ERROR")), "failed");
        assert_eq!(github_ci(&Value::Null), "no checks");
    }
}
