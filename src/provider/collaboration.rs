use super::*;
use serde_json::{Map, json};

pub(crate) enum ReviewAction<'a> {
    Create { source_branch: &'a str, target_branch: &'a str, head_sha: &'a str, title: &'a str, description: &'a str },
    Comment { number: u64, body: &'a str },
    InlineComment { review: &'a Review, anchor: InlineAnchor<'a>, body: &'a str },
    Reply { number: u64, thread: &'a str, body: &'a str },
    ResolveThread { number: u64, thread: &'a str, resolved: bool },
    Approve { review: &'a Review },
    Merge { review: &'a Review, method: MergeMethod },
    AddAssignee { number: u64, actor: &'a Actor },
    RemoveAssignee { number: u64, actor: &'a Actor },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MergeMethod {
    Default,
    MergeCommit,
    Squash,
    Rebase,
    NoSquash,
}

impl MergeMethod {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Default => "Existing merge method",
            Self::MergeCommit => "Merge commit",
            Self::Squash => "Squash",
            Self::Rebase => "Rebase",
            Self::NoSquash => "Do not squash (project merge policy)",
        }
    }
}

pub(crate) struct InlineAnchor<'a> {
    pub old_path: &'a str,
    pub new_path: &'a str,
    pub old_side: bool,
    pub line: u64,
}

pub(crate) enum IssueAction<'a> {
    Create { title: &'a str, description: &'a str },
    Comment { number: u64, body: &'a str },
    State { number: u64, open: bool },
    Assign { number: u64, assignee: &'a str },
    AddLabel { number: u64, label: &'a str },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Mutation {
    Applied,
    Created(u64),
    Scheduled,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ApprovalStatus {
    pub actor_approved: bool,
    pub reviewed_head: Option<String>,
    pub rules_satisfied: Option<bool>,
}

#[derive(Deserialize)]
struct Created { id: u64 }

#[derive(Deserialize)]
struct ResourceState {
    #[serde(alias = "iid")]
    number: u64,
    state: String,
}

#[derive(Deserialize)]
struct IssueMetadata {
    #[serde(flatten)]
    resource: ResourceState,
    pull_request: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    assignees: Vec<Actor>,
}

#[derive(Deserialize)]
struct Label { name: String }

#[derive(Deserialize)]
struct GitHubApproval {
    id: u64,
    user: Option<Actor>,
    state: String,
    commit_id: Option<String>,
}

#[derive(Deserialize)]
struct GitLabApproval {
    user_has_approved: Option<bool>,
    #[serde(default)]
    approved_by: Vec<Approver>,
    approved: Option<bool>,
    has_approval_rules: Option<bool>,
}

#[derive(Deserialize)]
struct Approver { user: Actor }

impl GitLabApproval {
    fn includes(&self, actor: &Actor) -> bool {
        self.user_has_approved.unwrap_or_else(|| self.approved_by.iter().any(|item| item.user.id == actor.id))
    }
}

impl ProviderClient {
    // https://docs.github.com/en/rest/issues/issues
    // https://docs.gitlab.com/api/issues/ and https://docs.gitlab.com/api/notes/
    pub(crate) fn mutate_issue(&self, project: &Project, action: IssueAction<'_>) -> Result<Mutation> {
        self.verify_write_project(project)?;
        match action {
            IssueAction::Create { title, description } => {
                nonblank(title, "an issue title is required")?;
                let url = self.project_url(project, &["issues"])?;
                let body = match self.kind() {
                    ProviderKind::GitHub => json!({"title": title, "body": description}),
                    ProviderKind::GitLab => json!({"title": title, "description": description}),
                };
                let created: ResourceState = self.write(Method::POST, url, Some(&body))?;
                confirmed_id(created.number)
            }
            IssueAction::Comment { number, body } => {
                self.check_issue(project, number)?;
                self.post_comment(project, "issues", number, body)
            }
            IssueAction::State { number, open } => {
                self.check_issue(project, number)?;
                let url = self.project_url(project, &["issues", &number.to_string()])?;
                let (method, body, state) = match self.kind() {
                    ProviderKind::GitHub => {
                        let state = if open { "open" } else { "closed" };
                        (Method::PATCH, json!({"state": state}), state)
                    }
                    ProviderKind::GitLab => (
                        Method::PUT,
                        json!({"state_event": if open { "reopen" } else { "close" }}),
                        if open { "opened" } else { "closed" },
                    ),
                };
                let result: ResourceState = self.write(method, url, Some(&body))?;
                if result.number == number && result.state == state { Ok(Mutation::Applied) }
                else { Err(ProviderError::OutcomeUnknown) }
            }
            IssueAction::Assign { number, assignee } => self.assign_issue(project, number, assignee),
            IssueAction::AddLabel { number, label } => self.label_issue(project, number, label),
        }
    }

    fn check_issue(&self, project: &Project, number: u64) -> Result<()> {
        self.issue_snapshot(project, number).map(|_| ())
    }

    pub(crate) fn issue_exists(&self, project: &Project, number: u64) -> Result<()> {
        self.verify_write_project(project)?;
        self.check_issue(project, number)
    }

    fn issue_snapshot(&self, project: &Project, number: u64) -> Result<IssueMetadata> {
        if number == 0 { return Err(ProviderError::InvalidInput("an issue number is required")); }
        let row: IssueMetadata = self.get(self.project_url(project, &["issues", &number.to_string()])?)?;
        if row.resource.number != number || row.pull_request.is_some() {
            return Err(ProviderError::Stale);
        }
        Ok(row)
    }

    // https://docs.github.com/en/rest/issues/assignees#add-assignees-to-an-issue
    // https://docs.gitlab.com/api/issues/#edit-an-issue
    fn assign_issue(&self, project: &Project, number: u64, assignee: &str) -> Result<Mutation> {
        self.check_issue(project, number)?;
        let number_text = number.to_string();
        match self.kind() {
            ProviderKind::GitHub => {
                nonblank(assignee, "a GitHub login is required")?;
                let url = self.project_url(project, &["issues", &number_text, "assignees"])?;
                #[derive(Deserialize)]
                struct Assigned {
                    number: u64,
                    assignees: Vec<Actor>,
                    pull_request: Option<serde::de::IgnoredAny>,
                }
                let result: Assigned = self.write(Method::POST, url, Some(&json!({"assignees": [assignee]})))?;
                if result.number == number && result.pull_request.is_none()
                    && result.assignees.iter().any(|actor| actor.login.eq_ignore_ascii_case(assignee)) {
                    Ok(Mutation::Applied)
                } else { Err(ProviderError::OutcomeUnknown) }
            }
            ProviderKind::GitLab => {
                let id = assignee.parse::<u64>().ok().filter(|id| *id != 0)
                    .ok_or(ProviderError::InvalidInput("a positive GitLab user ID is required"))?;
                // GitLab Free supports only one issue assignee; replace exactly as confirmed.
                let url = self.project_url(project, &["issues", &number_text])?;
                let result: IssueMetadata = self.write(Method::PUT, url, Some(&json!({"assignee_ids": [id]})))?;
                if result.resource.number == number && result.assignees.len() == 1 && result.assignees[0].id == id {
                    Ok(Mutation::Applied)
                } else { Err(ProviderError::OutcomeUnknown) }
            }
        }
    }

    // https://docs.github.com/en/rest/issues/labels#add-labels-to-an-issue
    // https://docs.gitlab.com/api/labels/#retrieve-a-project-label
    fn label_issue(&self, project: &Project, number: u64, label: &str) -> Result<Mutation> {
        nonblank(label, "a label name is required")?;
        self.check_issue(project, number)?;
        let number_text = number.to_string();
        let mut lookup = self.project_url(project, &["labels", label])?;
        if self.kind() == ProviderKind::GitLab {
            if label.contains(',') { return Err(ProviderError::InvalidInput("GitLab label names cannot contain commas")); }
            lookup.query_pairs_mut().append_pair("include_ancestor_groups", "true");
        }
        let existing: Label = self.get(lookup)?;
        if existing.name != label { return Err(ProviderError::Stale); }
        let applied = match self.kind() {
            ProviderKind::GitHub => {
                let url = self.project_url(project, &["issues", &number_text, "labels"])?;
                let labels: Vec<Label> = self.write(Method::POST, url, Some(&json!({"labels": [label]})))?;
                labels.iter().any(|row| row.name == label)
            }
            ProviderKind::GitLab => {
                let url = self.project_url(project, &["issues", &number_text])?;
                #[derive(Deserialize)]
                struct Labeled {
                    iid: u64,
                    labels: Vec<String>,
                }
                let result: Labeled = self.write(Method::PUT, url, Some(&json!({"add_labels": label})))?;
                result.iid == number && result.labels.iter().any(|name| name == label)
            }
        };
        if applied { Ok(Mutation::Applied) } else { Err(ProviderError::OutcomeUnknown) }
    }

    pub(crate) fn mutate_review(&self, project: &Project, action: ReviewAction<'_>) -> Result<Mutation> {
        self.verify_write_project(project)?;
        match action {
            ReviewAction::Create { source_branch, target_branch, head_sha, title, description } => {
                self.create_review(project, source_branch, target_branch, head_sha, title, description)
            }
            ReviewAction::Comment { number, body } => {
                self.review_snapshot(project, number)?;
                let resource = match self.kind() { ProviderKind::GitHub => "issues", ProviderKind::GitLab => "merge_requests" };
                self.post_comment(project, resource, number, body)
            }
            ReviewAction::InlineComment { review, anchor, body } => self.inline_comment(project, review, anchor, body),
            ReviewAction::Reply { number, thread, body } => self.reply_review(project, number, thread, body),
            ReviewAction::ResolveThread { number, thread, resolved } => self.resolve_thread(project, number, thread, resolved),
            ReviewAction::Approve { review } => self.approve(project, review),
            ReviewAction::Merge { review, method } => self.merge(project, review, method),
            ReviewAction::AddAssignee { number, actor } => self.change_assignee(project, number, actor, true),
            ReviewAction::RemoveAssignee { number, actor } => self.change_assignee(project, number, actor, false),
        }
    }

    fn post_comment(&self, project: &Project, resource: &str, number: u64, body: &str) -> Result<Mutation> {
        nonblank(body, "a comment body is required")?;
        let route = match self.kind() { ProviderKind::GitHub => "comments", ProviderKind::GitLab => "notes" };
        let url = self.project_url(project, &[resource, &number.to_string(), route])?;
        let response: Created = self.write(Method::POST, url, Some(&json!({"body": body})))?;
        confirmed_id(response.id)
    }

    fn create_review(&self, project: &Project, source: &str, target: &str, head_sha: &str, title: &str, description: &str) -> Result<Mutation> {
        validate_sha(head_sha)?;
        nonblank(title, "a review title is required")?;
        if source == target || source.contains(':') {
            return Err(ProviderError::InvalidInput("choose distinct published branches in this project"));
        }
        self.branch_tip(project, target)?;
        if self.branch_tip(project, source)? != head_sha { return Err(ProviderError::Stale); }
        let url = self.review_url(project, &[])?;
        let body = match self.kind() {
            ProviderKind::GitHub => json!({"head": source, "base": target, "title": title, "body": description}),
            ProviderKind::GitLab => json!({"source_branch": source, "target_branch": target, "title": title, "description": description}),
        };
        let created: ResourceState = self.write(Method::POST, url, Some(&body))?;
        confirmed_id(created.number)
    }

    // https://docs.github.com/en/rest/pulls/comments#create-a-review-comment-for-a-pull-request
    // https://docs.gitlab.com/api/discussions/#create-a-merge-request-thread
    fn inline_comment(&self, project: &Project, review: &Review, anchor: InlineAnchor<'_>, body: &str) -> Result<Mutation> {
        validate_sha(&review.head_sha)?;
        nonblank(body, "a comment body is required")?;
        if anchor.line == 0 { return Err(ProviderError::InvalidInput("an inline comment requires a line number")); }
        let files = self.review_files(project, review)?;
        let coordinates = files.iter().find(|file| {
            file.path == anchor.new_path && file.old_path.as_deref().unwrap_or(&file.path) == anchor.old_path
        }).and_then(|file| file.patch.as_deref())
            .and_then(|patch| super::browse::patch_coordinates(patch, anchor.old_side, anchor.line))
            .ok_or(ProviderError::Unavailable("this line is not in an available patch for the confirmed revision"))?;
        let latest = self.review_snapshot(project, review.number)?;
        super::browse::same_revision(review, &latest)?;
        let number = review.number.to_string();
        match self.kind() {
            ProviderKind::GitHub => {
                if anchor.old_side && coordinates.1.is_some() {
                    return Err(ProviderError::InvalidInput("GitHub requires the new side for unchanged context lines"));
                }
                let side = if anchor.old_side { "LEFT" } else { "RIGHT" };
                let url = self.review_url(project, &[&number, "comments"])?;
                let response: Created = self.write(Method::POST, url, Some(&json!({
                    "body": body, "commit_id": review.head_sha, "path": anchor.new_path, "side": side, "line": anchor.line,
                })))?;
                confirmed_id(response.id)
            }
            ProviderKind::GitLab => {
                #[derive(Deserialize)]
                struct ThreadCreated { notes: Vec<Created> }
                let refs = review.diff_refs.as_ref().ok_or(ProviderError::Unavailable("GitLab has not prepared this diff revision"))?;
                if refs.head_sha != review.head_sha { return Err(ProviderError::Stale); }
                let mut position = Map::from_iter([
                    ("position_type".into(), json!("text")), ("base_sha".into(), json!(refs.base_sha)),
                    ("start_sha".into(), json!(refs.start_sha)), ("head_sha".into(), json!(refs.head_sha)),
                    ("old_path".into(), json!(anchor.old_path)), ("new_path".into(), json!(anchor.new_path)),
                ]);
                if let Some(line) = coordinates.0 { position.insert("old_line".into(), json!(line)); }
                if let Some(line) = coordinates.1 { position.insert("new_line".into(), json!(line)); }
                let url = self.review_url(project, &[&number, "discussions"])?;
                let response: ThreadCreated = self.write(Method::POST, url, Some(&json!({"body": body, "position": position})))?;
                confirmed_id(response.notes.first().map_or(0, |note| note.id))
            }
        }
    }

    // https://docs.github.com/en/rest/pulls/comments#create-a-reply-for-a-review-comment
    // https://docs.gitlab.com/api/discussions/#add-a-note-to-a-merge-request-thread
    fn reply_review(&self, project: &Project, number: u64, thread: &str, body: &str) -> Result<Mutation> {
        nonblank(thread, "a review discussion identifier is required")?;
        nonblank(body, "a comment body is required")?;
        self.review_snapshot(project, number)?;
        let number = number.to_string();
        let url = match self.kind() {
            ProviderKind::GitHub => {
                #[derive(Deserialize)]
                struct Root { id: u64, in_reply_to_id: Option<u64> }
                let id = thread.parse::<u64>().ok().filter(|id| *id != 0)
                    .ok_or(ProviderError::InvalidInput("a positive root comment ID is required"))?;
                let comments = self.review_url(project, &[&number, "comments"])?;
                if !self.diff_list::<Root>(comments)?.iter().any(|comment| comment.id == id && comment.in_reply_to_id.is_none()) {
                    return Err(ProviderError::Stale);
                }
                self.review_url(project, &[&number, "comments", &id.to_string(), "replies"])?
            }
            ProviderKind::GitLab => {
                #[derive(Deserialize)]
                struct Discussion { id: String, individual_note: bool }
                let url = self.review_url(project, &[&number, "discussions", thread])?;
                let discussion: Discussion = self.get(url.clone())?;
                if discussion.id != thread || discussion.individual_note { return Err(ProviderError::Stale); }
                append(url, &["notes"])?
            }
        };
        let reply: Created = self.write(Method::POST, url, Some(&json!({"body": body})))?;
        confirmed_id(reply.id)
    }

    fn resolve_thread(&self, project: &Project, number: u64, thread: &str, resolved: bool) -> Result<Mutation> {
        nonblank(thread, "a review discussion identifier is required")?;
        if self.kind() == ProviderKind::GitHub {
            return self.github_resolve_thread(&self.review_snapshot(project, number)?, thread, resolved);
        }
        #[derive(Deserialize)]
        struct ThreadState { id: String, notes: Vec<ThreadNote> }
        #[derive(Deserialize)]
        struct ThreadNote { resolvable: bool, resolved: Option<bool> }
        let url = self.review_url(project, &[&number.to_string(), "discussions", thread])?;
        let current: ThreadState = self.get(url.clone())?;
        if current.id != thread || !current.notes.iter().any(|note| note.resolvable) {
            return Err(ProviderError::Unavailable("this review discussion cannot be resolved or reopened"));
        }
        let changed: ThreadState = self.write(Method::PUT, url, Some(&json!({"resolved": resolved})))?;
        let mut notes = changed.notes.iter().filter(|note| note.resolvable).peekable();
        if changed.id == thread && notes.peek().is_some() && notes.all(|note| note.resolved == Some(resolved)) {
            Ok(Mutation::Applied)
        } else { Err(ProviderError::OutcomeUnknown) }
    }

    pub(crate) fn approval_status(&self, project: &Project, review: &Review) -> Result<ApprovalStatus> {
        let fresh = self.check_review_revision(project, review)?;
        let actor = self.actor()?;
        let number = review.number.to_string();
        match self.kind() {
            ProviderKind::GitHub => {
                let url = self.review_url(project, &[&number, "reviews"])?;
                let last = self.diff_list::<GitHubApproval>(url)?.into_iter().rev().find(|row| {
                    row.user.as_ref().is_some_and(|user| user.id == actor.id)
                        && matches!(row.state.as_str(), "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED")
                });
                let (actor_approved, reviewed_head) = last.map_or((false, None), |row| {
                    if row.state == "APPROVED" { (true, row.commit_id) } else { (false, None) }
                });
                let rules_satisfied = match self.github_review_decision(&fresh) {
                    Ok(decision) => decision,
                    Err(ProviderError::Stale) => return Err(ProviderError::Stale),
                    Err(_) => None,
                };
                Ok(ApprovalStatus { actor_approved, reviewed_head, rules_satisfied })
            }
            ProviderKind::GitLab => {
                let url = self.review_url(project, &[&number, "approvals"])?;
                let row: GitLabApproval = self.get(url)?;
                // Community Edition reports whether anyone approved, not rule satisfaction.
                Ok(ApprovalStatus { actor_approved: row.includes(&actor), reviewed_head: None,
                    rules_satisfied: row.has_approval_rules.and(row.approved) })
            }
        }
    }

    fn check_review_revision(&self, project: &Project, review: &Review) -> Result<Review> {
        validate_sha(&review.head_sha)?;
        let fresh = self.review_snapshot(project, review.number)?;
        super::browse::same_revision(review, &fresh)?;
        Ok(fresh)
    }

    // https://docs.github.com/en/rest/pulls/reviews#create-a-review-for-a-pull-request
    // https://docs.gitlab.com/api/merge_request_approvals/#approve-merge-request
    fn approve(&self, project: &Project, review: &Review) -> Result<Mutation> {
        let actor = self.actor()?;
        let fresh = self.check_review_revision(project, review)?;
        let number = review.number.to_string();
        match self.kind() {
            ProviderKind::GitHub => {
                let url = self.review_url(project, &[&number, "reviews"])?;
                let approved: GitHubApproval = self.write(Method::POST, url, Some(&json!({
                    "event": "APPROVE", "commit_id": review.head_sha,
                })))?;
                if approved.id != 0 && approved.state == "APPROVED" && approved.commit_id.as_deref() == Some(review.head_sha.as_str())
                    && approved.user.is_some_and(|user| user.id == actor.id) { Ok(Mutation::Applied) } else { Err(ProviderError::OutcomeUnknown) }
            }
            ProviderKind::GitLab => {
                if fresh.merge_status.as_deref().is_some_and(|status| matches!(status, "checking" | "approvals_syncing")) {
                    return Err(ProviderError::Unavailable("GitLab is still processing approval eligibility"));
                }
                let url = self.review_url(project, &[&number, "approve"])?;
                let approved: GitLabApproval = self.write(Method::POST, url, Some(&json!({"sha": review.head_sha})))
                    .map_err(stale_on_conflict)?;
                if approved.includes(&actor) { Ok(Mutation::Applied) } else { Err(ProviderError::OutcomeUnknown) }
            }
        }
    }

    // https://docs.github.com/en/rest/repos/repos#get-a-repository
    // https://docs.gitlab.com/api/projects/#retrieve-a-project
    pub(crate) fn merge_methods(&self, project: &Project) -> Result<Vec<MergeMethod>> {
        #[derive(Deserialize)]
        struct Policy {
            id: u64,
            allow_merge_commit: Option<bool>,
            allow_squash_merge: Option<bool>,
            allow_rebase_merge: Option<bool>,
            squash_option: Option<String>,
        }
        let policy: Policy = self.get(self.project_url(project, &[])?)?;
        if policy.id != project.id { return Err(ProviderError::Stale); }
        let methods = match self.kind() {
            ProviderKind::GitHub => [
                (policy.allow_merge_commit, MergeMethod::MergeCommit),
                (policy.allow_squash_merge, MergeMethod::Squash),
                (policy.allow_rebase_merge, MergeMethod::Rebase),
            ].into_iter().filter_map(|(allowed, method)| (allowed == Some(true)).then_some(method)).collect(),
            ProviderKind::GitLab => match policy.squash_option.as_deref() {
                Some("always") => vec![MergeMethod::Squash],
                Some("never") => vec![MergeMethod::NoSquash],
                Some("default_on") => vec![MergeMethod::Squash, MergeMethod::NoSquash],
                Some("default_off") => vec![MergeMethod::NoSquash, MergeMethod::Squash],
                _ => Vec::new(),
            },
        };
        if methods.is_empty() {
            return Err(ProviderError::Unavailable("the provider did not report an available merge method"));
        }
        Ok(methods)
    }

    // Both APIs enforce source SHA, but neither can atomically pin the target tip.
    fn merge(&self, project: &Project, review: &Review, method: MergeMethod) -> Result<Mutation> {
        if method != MergeMethod::Default && !self.merge_methods(project)?.contains(&method) {
            return Err(ProviderError::Unsupported("the selected merge method is not enabled for this project"));
        }
        self.check_review_revision(project, review)?;
        if review.base_sha.is_empty() {
            return Err(ProviderError::Unavailable("the current destination branch tip must be readable before merging"));
        }
        validate_sha(&review.base_sha)?;
        if self.branch_tip(project, &review.target_branch)? != review.base_sha { return Err(ProviderError::Stale); }
        let url = self.review_url(project, &[&review.number.to_string(), "merge"])?;
        match self.kind() {
            ProviderKind::GitHub => {
                #[derive(Deserialize)]
                struct Merged { merged: bool, sha: Option<String> }
                let method = match method {
                    MergeMethod::Default | MergeMethod::MergeCommit => "merge",
                    MergeMethod::Squash => "squash",
                    MergeMethod::Rebase => "rebase",
                    MergeMethod::NoSquash => return Err(ProviderError::Unsupported("GitHub requires a concrete merge method")),
                };
                let result: Merged = self.write(Method::PUT, url, Some(&json!({
                    "sha": review.head_sha, "merge_method": method,
                }))).map_err(stale_on_conflict)?;
                if result.merged && result.sha.as_deref().is_some_and(|sha| validate_sha(sha).is_ok()) {
                    Ok(Mutation::Applied)
                } else if result.merged { Err(ProviderError::OutcomeUnknown) } else { Err(ProviderError::Conflict) }
            }
            ProviderKind::GitLab => {
                #[derive(Deserialize)]
                struct MergeState {
                    iid: u64,
                    state: String,
                    sha: String,
                    squash_commit_sha: Option<String>,
                    #[serde(default)]
                    merge_when_pipeline_succeeds: bool,
                }
                let mut body = json!({"sha": review.head_sha, "auto_merge": false});
                match method {
                    MergeMethod::Squash => body["squash"] = json!(true),
                    MergeMethod::NoSquash => body["squash"] = json!(false),
                    MergeMethod::Default => {}
                    _ => return Err(ProviderError::Unsupported("GitLab uses the project's merge policy")),
                }
                let result: MergeState = self.write(Method::PUT, url, Some(&body)).map_err(stale_on_conflict)?;
                if result.iid != review.number || result.sha != review.head_sha { return Err(ProviderError::OutcomeUnknown); }
                if result.state == "merged" {
                    match (method, result.squash_commit_sha.as_deref().filter(|sha| !sha.is_empty())) {
                        (MergeMethod::Squash, Some(sha)) if validate_sha(sha).is_ok() => Ok(Mutation::Applied),
                        (MergeMethod::NoSquash, None) | (MergeMethod::Default, _) => Ok(Mutation::Applied),
                        _ => Err(ProviderError::OutcomeUnknown),
                    }
                }
                else if result.merge_when_pipeline_succeeds { Ok(Mutation::Scheduled) }
                else { Err(ProviderError::OutcomeUnknown) }
            }
        }
    }

    fn change_assignee(&self, project: &Project, number: u64, actor: &Actor, add: bool) -> Result<Mutation> {
        #[derive(Deserialize)]
        struct Assignees {
            #[serde(alias = "iid")]
            number: u64,
            assignees: Vec<Actor>,
        }
        if actor.id == 0 { return Err(ProviderError::InvalidInput("a provider assignee is required")); }
        let response: Assignees = match self.kind() {
            ProviderKind::GitHub => {
                nonblank(&actor.login, "a GitHub assignee login is required")?;
                let identity: Actor = self.get(self.endpoint(&["users", &actor.login])?)?;
                if identity.id != actor.id { return Err(ProviderError::Stale); }
                self.review_snapshot(project, number)?;
                let url = self.project_url(project, &["issues", &number.to_string(), "assignees"])?;
                self.write(if add { Method::POST } else { Method::DELETE }, url, Some(&json!({"assignees": [actor.login]})))?
            }
            ProviderKind::GitLab => {
                let identity: Actor = self.get(self.endpoint(&["users", &actor.id.to_string()])?)?;
                if identity.id != actor.id || !identity.login.eq_ignore_ascii_case(&actor.login) {
                    return Err(ProviderError::Stale);
                }
                // GitLab's update sets the full list; the API has no compare-and-set for it.
                let review = self.review_snapshot(project, number)?;
                let mut ids: Vec<_> = review.assignees.into_iter().map(|item| item.id).filter(|id| *id != actor.id).collect();
                if add { ids.push(actor.id); }
                if ids.is_empty() { ids.push(0); }
                let url = self.review_url(project, &[&number.to_string()])?;
                self.write(Method::PUT, url, Some(&json!({"assignee_ids": ids})))?
            }
        };
        if response.number == number && response.assignees.iter().any(|item| item.id == actor.id) == add {
            Ok(Mutation::Applied)
        } else { Err(ProviderError::OutcomeUnknown) }
    }
}

pub(super) fn nonblank(text: &str, reason: &'static str) -> Result<()> {
    if text.trim().is_empty() { Err(ProviderError::InvalidInput(reason)) } else { Ok(()) }
}

fn confirmed_id(id: u64) -> Result<Mutation> {
    if id == 0 { Err(ProviderError::OutcomeUnknown) } else { Ok(Mutation::Created(id)) }
}

fn stale_on_conflict(error: ProviderError) -> ProviderError {
    if error == ProviderError::Conflict { ProviderError::Stale } else { error }
}
