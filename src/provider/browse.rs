use super::*;

#[derive(Deserialize)]
struct ProjectRow {
    id: u64,
    #[serde(rename = "full_name", alias = "path_with_namespace")]
    path: String,
    name: String,
    #[serde(alias = "html_url")]
    web_url: String,
    #[serde(alias = "http_url_to_repo")]
    clone_url: String,
    default_branch: Option<String>,
}

impl ProjectRow {
    fn into_project(self, service: &Arc<Service>) -> Result<Project> {
        validate_project_urls(service, &self)?;
        Ok(Project { id: self.id, path: self.path, name: self.name, web_url: self.web_url,
            clone_url: self.clone_url, default_branch: self.default_branch, service: service.clone() })
    }
}

#[derive(Deserialize)]
struct Sha {
    #[serde(alias = "id")]
    sha: String,
}

#[derive(Deserialize)]
struct BranchRow {
    name: String,
    commit: Sha,
}

#[derive(Deserialize)]
struct GitHubCommit {
    sha: String,
    parents: Vec<Sha>,
    commit: GitHubCommitContent,
}

#[derive(Deserialize)]
struct GitHubCommitContent {
    message: String,
    author: Option<Signature>,
}

#[derive(Deserialize)]
struct Signature {
    name: String,
    date: String,
}

#[derive(Deserialize)]
struct GitLabCommit {
    id: String,
    title: String,
    author_name: String,
    authored_date: String,
    parent_ids: Vec<String>,
}

#[derive(Deserialize)]
struct IssueRow {
    #[serde(alias = "iid")]
    number: u64,
    title: String,
    state: String,
    #[serde(alias = "user")]
    author: Option<Actor>,
    #[serde(alias = "body")]
    description: Option<String>,
    #[serde(alias = "html_url")]
    web_url: String,
    pull_request: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct ListedIssue {
    #[serde(flatten)]
    item: IssueRow,
    #[serde(default)]
    assignees: Vec<Actor>,
    #[serde(default)]
    labels: Vec<IssueLabel>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IssueLabel {
    GitHub { name: String },
    GitLab(String),
}

#[derive(Deserialize)]
struct GitHubReview {
    #[serde(flatten)]
    item: IssueRow,
    node_id: Option<String>,
    head: GitHubRef,
    base: GitHubRef,
    merged_at: Option<serde::de::IgnoredAny>,
    mergeable_state: Option<String>,
    changed_files: Option<u64>,
    #[serde(default)]
    assignees: Vec<Actor>,
}

#[derive(Deserialize)]
struct GitHubRef {
    #[serde(rename = "ref")]
    branch: String,
    sha: String,
    repo: Option<RepoIdentity>,
}

#[derive(Deserialize)]
struct RepoIdentity { id: u64 }

#[derive(Deserialize)]
struct GitLabReview {
    #[serde(flatten)]
    item: IssueRow,
    source_branch: String,
    target_branch: String,
    target_project_id: u64,
    sha: Option<String>,
    diff_refs: Option<DiffRefs>,
    detailed_merge_status: Option<String>,
    #[serde(default)]
    assignees: Vec<Actor>,
}

#[derive(Deserialize)]
struct Note {
    id: u64,
    node_id: Option<String>,
    #[serde(alias = "user")]
    author: Option<Actor>,
    body: String,
    path: Option<String>,
    line: Option<u64>,
    position: Option<NotePosition>,
    resolved: Option<bool>,
    in_reply_to_id: Option<u64>,
    #[serde(default)]
    system: bool,
}

#[derive(Deserialize)]
struct NotePosition {
    old_path: Option<String>,
    new_path: Option<String>,
    old_line: Option<u64>,
    new_line: Option<u64>,
}

#[derive(Deserialize)]
struct Discussion { id: String, individual_note: bool, notes: Vec<Note> }

#[derive(Deserialize)]
struct GitHubFile {
    filename: String,
    previous_filename: Option<String>,
    additions: u64,
    deletions: u64,
    patch: Option<String>,
}

#[derive(Deserialize)]
struct GitLabFile {
    old_path: String,
    new_path: String,
    diff: Option<String>,
    #[serde(default)]
    collapsed: bool,
    #[serde(default)]
    too_large: bool,
}

#[derive(Deserialize)]
struct GitLabVersion {
    id: u64,
    #[serde(flatten)]
    revision: VersionRefs,
}

#[derive(Deserialize)]
struct VersionRefs {
    base_commit_sha: String,
    start_commit_sha: String,
    head_commit_sha: String,
}

#[derive(Deserialize)]
struct GitLabVersionFiles {
    #[serde(flatten)]
    revision: VersionRefs,
    state: String,
    real_size: String,
    diffs: Vec<GitLabFile>,
}

impl VersionRefs {
    fn matches(&self, refs: &DiffRefs) -> bool {
        self.base_commit_sha == refs.base_sha && self.start_commit_sha == refs.start_sha && self.head_commit_sha == refs.head_sha
    }
}

impl ProviderClient {
    // https://docs.github.com/en/rest/repos/repos#list-repositories-for-the-authenticated-user
    // https://docs.gitlab.com/api/projects/#list-all-projects
    pub(crate) fn projects_page(&self, page: u32) -> Result<ProjectPage> {
        if page == 0 { return Err(ProviderError::InvalidInput("provider pages start at 1")); }
        let mut url = match self.kind() {
            ProviderKind::GitHub => self.endpoint(&["user", "repos"] )?,
            ProviderKind::GitLab => self.endpoint(&["projects"] )?,
        };
        if self.kind() == ProviderKind::GitLab {
            url.query_pairs_mut().append_pair("membership", "true");
        }
        let (rows, next): (Vec<ProjectRow>, _) = self.page(url, page)?;
        let projects = rows.into_iter().map(|row| row.into_project(&self.service)).collect::<Result<_>>()?;
        Ok(ProjectPage { projects, next_page: next.then(|| page.checked_add(1)).flatten() })
    }

    pub(crate) fn project_by_path(&self, path: &str) -> Result<Project> {
        let url = match self.kind() {
            ProviderKind::GitHub => {
                let (owner, name) = path.split_once('/').ok_or(ProviderError::NotFound)?;
                if owner.is_empty() || name.is_empty() || name.contains('/') { return Err(ProviderError::NotFound); }
                self.endpoint(&["repos", owner, name])?
            }
            ProviderKind::GitLab => self.endpoint(&["projects", path])?,
        };
        let row: ProjectRow = self.get(url)?;
        if row.path != path && !(self.kind() == ProviderKind::GitHub && row.path.eq_ignore_ascii_case(path)) {
            return Err(ProviderError::Stale);
        }
        row.into_project(&self.service)
    }

    pub(crate) fn commits(&self, project: &Project, reference: Option<&str>) -> Result<Vec<HostedCommit>> {
        let mut url = self.project_url(project, match self.kind() {
            ProviderKind::GitHub => &["commits"], ProviderKind::GitLab => &["repository", "commits"],
        })?;
        if let Some(reference) = reference.or(project.default_branch.as_deref()) {
            let key = match self.kind() { ProviderKind::GitHub => "sha", ProviderKind::GitLab => "ref_name" };
            url.query_pairs_mut().append_pair(key, reference);
        }
        Ok(match self.kind() {
            ProviderKind::GitHub => self.list::<GitHubCommit>(url)?.into_iter().map(|row| {
                let (author, date) = row.commit.author.map(|author| (author.name, author.date)).unwrap_or_default();
                HostedCommit {
                    sha: row.sha, title: first_line(row.commit.message), author, date,
                    parents: row.parents.into_iter().map(|parent| parent.sha).collect(),
                }
            }).collect(),
            ProviderKind::GitLab => self.list::<GitLabCommit>(url)?.into_iter().map(|row| HostedCommit {
                sha: row.id, title: row.title, author: row.author_name, date: row.authored_date, parents: row.parent_ids,
            }).collect(),
        })
    }

    pub(crate) fn branches(&self, project: &Project) -> Result<Vec<HostedBranch>> {
        Ok(self.list::<BranchRow>(self.branch_url(project, &[])?)?.into_iter()
            .map(|row| HostedBranch { name: row.name, sha: row.commit.sha }).collect())
    }

    // https://docs.github.com/en/rest/repos/repos#list-repository-tags
    // https://docs.gitlab.com/api/tags/#list-project-repository-tags
    pub(crate) fn tags(&self, project: &Project) -> Result<Vec<HostedBranch>> {
        let url = self.project_url(project, match self.kind() {
            ProviderKind::GitHub => &["tags"], ProviderKind::GitLab => &["repository", "tags"],
        })?;
        // Both APIs include the commit even when the tag itself is annotated.
        Ok(self.list::<BranchRow>(url)?.into_iter()
            .map(|row| HostedBranch { name: row.name, sha: row.commit.sha }).collect())
    }

    pub(crate) fn commits_at(&self, project: &Project, tip: &str) -> Result<Vec<HostedCommit>> {
        validate_sha(tip)?;
        let commits = self.commits(project, Some(tip))?;
        if commits.first().is_none_or(|commit| commit.sha != tip) {
            return Err(ProviderError::Stale);
        }
        Ok(commits)
    }

    pub(super) fn branch_tip(&self, project: &Project, branch: &str) -> Result<String> {
        let row: BranchRow = self.get(self.branch_url(project, &[branch])?)?;
        if row.name != branch { return Err(ProviderError::Stale); }
        validate_sha(&row.commit.sha).map_err(|_| ProviderError::InvalidResponse)?;
        Ok(row.commit.sha)
    }

    pub(super) fn branch_url(&self, project: &Project, tail: &[&str]) -> Result<Url> {
        let url = self.project_url(project, match self.kind() {
            ProviderKind::GitHub => &["branches"], ProviderKind::GitLab => &["repository", "branches"],
        })?;
        append(url, tail)
    }

    pub(crate) fn issues(&self, project: &Project) -> Result<Vec<Issue>> {
        let mut url = self.project_url(project, &["issues"])?;
        match self.kind() {
            ProviderKind::GitHub => { url.query_pairs_mut().append_pair("state", "all"); }
            ProviderKind::GitLab => { url.query_pairs_mut().append_pair("scope", "all"); }
        }
        Ok(self.list::<ListedIssue>(url)?.into_iter()
            .filter(|row| row.item.pull_request.is_none())
            .map(|row| {
                let mut issue = row.item.into_issue();
                issue.assignees = row.assignees;
                issue.labels = row.labels.into_iter().map(|label| match label {
                    IssueLabel::GitHub { name } | IssueLabel::GitLab(name) => name,
                }).collect();
                issue
            }).collect())
    }

    pub(crate) fn reviews(&self, project: &Project) -> Result<Vec<Review>> {
        let mut url = self.review_url(project, &[])?;
        url.query_pairs_mut().append_pair("state", "all");
        match self.kind() {
            ProviderKind::GitHub => self.list::<GitHubReview>(url)?.into_iter().map(|row| row.normalized(project)).collect(),
            ProviderKind::GitLab => self.list::<GitLabReview>(url)?.into_iter().map(|row| row.normalized(project)).collect(),
        }
    }

    pub(crate) fn review(&self, project: &Project, number: u64) -> Result<Review> {
        let mut review = self.review_snapshot(project, number)?;
        // GitLab diff_refs.start_sha is the target tip at diff creation, not the live destination.
        review.base_sha = match self.branch_tip(project, &review.target_branch) {
            Ok(sha) => sha,
            Err(ProviderError::NotFound | ProviderError::Forbidden) => String::new(),
            Err(error) => return Err(error),
        };
        Ok(review)
    }

    pub(super) fn review_snapshot(&self, project: &Project, number: u64) -> Result<Review> {
        let url = self.review_url(project, &[&number.to_string()])?;
        let row = match self.kind() {
            ProviderKind::GitHub => self.get::<GitHubReview>(url)?.normalized(project)?,
            ProviderKind::GitLab => self.get::<GitLabReview>(url)?.normalized(project)?,
        };
        if row.number != number { return Err(ProviderError::InvalidResponse); }
        Ok(row)
    }

    pub(super) fn review_url(&self, project: &Project, tail: &[&str]) -> Result<Url> {
        let url = self.project_url(project, &[match self.kind() { ProviderKind::GitHub => "pulls", ProviderKind::GitLab => "merge_requests" }])?;
        append(url, tail)
    }

    pub(crate) fn issue_comments(&self, project: &Project, number: u64) -> Result<Vec<Comment>> {
        match self.kind() {
            ProviderKind::GitHub => self.github_general_comments(project, number),
            ProviderKind::GitLab => self.gitlab_discussions(project, "issues", number),
        }
    }

    pub(crate) fn review_comments(&self, project: &Project, number: u64) -> Result<Vec<Comment>> {
        match self.kind() {
            ProviderKind::GitHub => {
                let mut comments = self.github_general_comments(project, number)?;
                let url = self.review_url(project, &[&number.to_string(), "comments"])?;
                let notes = self.list::<Note>(url)?;
                if notes.is_empty() { return Ok(comments); }
                let review = self.review_snapshot(project, number)?;
                // REST inline comments remain usable even if this token or server cannot read
                // GraphQL thread metadata. Don't fabricate thread IDs or resolution state.
                let threads = match self.github_threads(&review) {
                    Ok(data) => data,
                    Err(ProviderError::Stale) => return Err(ProviderError::Stale),
                    Err(_) => Default::default(),
                };
                let roots: std::collections::HashMap<_, _> = notes.iter().filter_map(|note| {
                    Some((note.id, threads.get(note.node_id.as_deref()?)?))
                }).collect();
                comments.extend(notes.into_iter().map(|row| {
                    let root = row.in_reply_to_id.unwrap_or(row.id);
                    let thread = roots.get(&root);
                    let mut comment = row.into_comment(thread.map(|thread| thread.id.clone()));
                    comment.reply_target = Some(root.to_string());
                    comment.resolved = thread.map(|thread| thread.is_resolved);
                    comment
                }));
                Ok(comments)
            }
            ProviderKind::GitLab => self.gitlab_discussions(project, "merge_requests", number),
        }
    }

    fn github_general_comments(&self, project: &Project, number: u64) -> Result<Vec<Comment>> {
        let url = self.project_url(project, &["issues", &number.to_string(), "comments"])?;
        Ok(self.list::<Note>(url)?.into_iter().map(|row| row.into_comment(None)).collect())
    }

    fn gitlab_discussions(&self, project: &Project, resource: &str, number: u64) -> Result<Vec<Comment>> {
        let url = self.project_url(project, &[resource, &number.to_string(), "discussions"])?;
        let mut notes = Vec::new();
        for thread in self.list::<Discussion>(url)? {
            notes.extend(thread.notes.into_iter().filter(|row| !row.system).map(|row| {
                let mut comment = row.into_comment((!thread.individual_note).then(|| thread.id.clone()));
                comment.reply_target = comment.thread.clone();
                comment
            }));
        }
        Ok(notes)
    }

    pub(crate) fn commit_files(&self, project: &Project, sha: &str) -> Result<Vec<HostedFile>> {
        validate_sha(sha)?;
        match self.kind() {
            ProviderKind::GitHub => {
                #[derive(Deserialize)]
                struct CommitFiles { sha: String, files: Vec<GitHubFile> }
                let url = self.project_url(project, &["commits", sha])?;
                let mut files = Vec::new();
                for page in 1..=DIFF_PAGES {
                    let (row, next): (CommitFiles, _) = self.page(url.clone(), page)?;
                    if row.sha != sha { return Err(ProviderError::Stale); }
                    files.extend(row.files.into_iter().map(GitHubFile::normalize));
                    if !next {
                        return if files.len() < 3000 { Ok(files) }
                            else { Err(ProviderError::Unavailable("GitHub may have omitted files at its commit diff limit")) };
                    }
                }
                Err(ProviderError::Unavailable("GitHub commit diff exceeds the supported file list limit"))
            }
            ProviderKind::GitLab => {
                let url = self.project_url(project, &["repository", "commits", sha, "diff"])?;
                Ok(self.diff_list::<GitLabFile>(url)?.into_iter().map(GitLabFile::normalize).collect())
            }
        }
    }

    pub(super) fn diff_list<T: DeserializeOwned>(&self, url: Url) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        for page in 1..=DIFF_PAGES {
            let (batch, next): (Vec<T>, _) = self.page(url.clone(), page)?;
            rows.extend(batch);
            if !next { return Ok(rows); }
        }
        Err(ProviderError::Unavailable("provider diff exceeds the supported file list limit"))
    }

    pub(crate) fn review_files(&self, project: &Project, selected: &Review) -> Result<Vec<HostedFile>> {
        let before = self.review_snapshot(project, selected.number)?;
        same_revision(selected, &before)?;
        let number = selected.number.to_string();
        match self.kind() {
            ProviderKind::GitHub => {
                let files: Vec<GitHubFile> = self.diff_list(self.review_url(project, &[&number, "files"] )?)?;
                same_revision(&before, &self.review_snapshot(project, selected.number)?)?;
                if files.len() >= 3000 || before.changed_files.is_some_and(|count| count != files.len() as u64) {
                    return Err(ProviderError::Unavailable("GitHub omitted part of the pull request file list"));
                }
                Ok(files.into_iter().map(GitHubFile::normalize).collect())
            }
            ProviderKind::GitLab => {
                let refs = before.diff_refs.as_ref().ok_or(ProviderError::Unavailable("GitLab is still preparing this review diff"))?;
                if refs.head_sha != before.head_sha { return Err(ProviderError::Stale); }
                let url = self.review_url(project, &[&number, "versions"])?;
                let version = self.list::<GitLabVersion>(url.clone())?.into_iter().find(|version| version.revision.matches(refs))
                    .ok_or(ProviderError::Unavailable("GitLab has no available diff for this revision"))?;
                let detail: GitLabVersionFiles = self.get(append(url, &[&version.id.to_string()])?)?;
                if !detail.revision.matches(refs) { return Err(ProviderError::Stale); }
                if detail.state != "collected" || detail.real_size.parse::<usize>().ok() != Some(detail.diffs.len()) {
                    return Err(ProviderError::Unavailable("GitLab omitted part of the merge request file list"));
                }
                Ok(detail.diffs.into_iter().map(GitLabFile::normalize).collect())
            }
        }
    }
}

pub(super) fn same_revision(expected: &Review, actual: &Review) -> Result<()> {
    if expected.service != actual.service || expected.project_id != actual.project_id || expected.number != actual.number
        || expected.head_sha != actual.head_sha || expected.source_branch != actual.source_branch
        || expected.target_branch != actual.target_branch
        || (expected.diff_refs.is_some() && expected.diff_refs != actual.diff_refs) {
        Err(ProviderError::Stale)
    } else { Ok(()) }
}

fn first_line(mut message: String) -> String {
    if let Some(index) = message.find('\n') { message.truncate(index); }
    message
}

fn login(actor: Option<Actor>) -> String { actor.map(|actor| actor.login).unwrap_or_default() }

impl IssueRow {
    fn into_issue(self) -> Issue {
        Issue { number: self.number, title: self.title, state: self.state, author: login(self.author),
            description: self.description, web_url: self.web_url, assignees: Vec::new(), labels: Vec::new() }
    }
}

impl GitHubReview {
    fn normalized(self, project: &Project) -> Result<Review> {
        if self.base.repo.is_none_or(|repo| repo.id != project.id) { return Err(ProviderError::Stale); }
        let item = self.item.into_issue();
        let diff_refs = Some(DiffRefs { base_sha: self.base.sha.clone(), start_sha: self.base.sha.clone(), head_sha: self.head.sha.clone() });
        Ok(Review { number: item.number, title: item.title, author: item.author, description: item.description, web_url: item.web_url,
            state: if self.merged_at.is_some() { "merged".into() } else { item.state }, source_branch: self.head.branch,
            target_branch: self.base.branch, head_sha: self.head.sha, base_sha: self.base.sha, assignees: self.assignees,
            merge_status: self.mergeable_state, changed_files: self.changed_files, project_id: project.id,
            service: project.service.clone(), node_id: self.node_id, diff_refs })
    }
}

impl GitLabReview {
    fn normalized(self, project: &Project) -> Result<Review> {
        if self.target_project_id != project.id { return Err(ProviderError::Stale); }
        let item = self.item.into_issue();
        Ok(Review { number: item.number, title: item.title, author: item.author, description: item.description, web_url: item.web_url,
            state: item.state, source_branch: self.source_branch, target_branch: self.target_branch, head_sha: self.sha.unwrap_or_default(),
            base_sha: String::new(), assignees: self.assignees, merge_status: self.detailed_merge_status, changed_files: None,
            project_id: project.id, service: project.service.clone(), node_id: None, diff_refs: self.diff_refs })
    }
}

impl Note {
    fn into_comment(self, thread: Option<String>) -> Comment {
        let (path, line) = match self.position {
            Some(position) if position.new_line.is_some() => (position.new_path, position.new_line),
            Some(position) => (position.old_path.or(position.new_path), position.old_line),
            None => (self.path, self.line),
        };
        Comment { id: self.id, author: login(self.author), body: self.body, path, line, thread, resolved: self.resolved, reply_target: None }
    }
}

impl GitHubFile {
    fn normalize(self) -> HostedFile {
        let patch = self.patch.filter(|patch| patch_counts(patch) == Some((self.additions, self.deletions)));
        HostedFile { path: self.filename, old_path: self.previous_filename, patch }
    }
}

impl GitLabFile {
    fn normalize(self) -> HostedFile {
        let patch = self.diff.filter(|patch| !self.collapsed && !self.too_large && patch_counts(patch).is_some());
        HostedFile { old_path: (self.old_path != self.new_path).then_some(self.old_path), path: self.new_path, patch }
    }
}

fn parse_range(token: &str, sign: char) -> Option<(u64, u64)> {
    let token = token.strip_prefix(sign)?;
    let (line, count) = token.split_once(',').unwrap_or((token, "1"));
    Some((line.parse().ok()?, count.parse().ok()?))
}

fn hunk_ranges(line: &str) -> Option<((u64, u64), (u64, u64))> {
    let mut parts = line.strip_prefix("@@ ")?.splitn(4, ' ');
    let old = parse_range(parts.next()?, '-')?;
    let new = parse_range(parts.next()?, '+')?;
    (parts.next()? == "@@").then_some((old, new))
}

fn patch_counts(patch: &str) -> Option<(u64, u64)> {
    let mut seen = false;
    let mut old = 0u64;
    let mut new = 0u64;
    let mut additions = 0;
    let mut deletions = 0;
    for line in patch.split_terminator('\n') {
        if let Some(((_, old_count), (_, new_count))) = hunk_ranges(line) {
            if old != 0 || new != 0 { return None; }
            seen = true;
            old = old_count;
            new = new_count;
        } else if seen {
            match line.as_bytes().first() {
                Some(b' ') => { old = old.checked_sub(1)?; new = new.checked_sub(1)?; }
                Some(b'+') => { new = new.checked_sub(1)?; additions += 1; }
                Some(b'-') => { old = old.checked_sub(1)?; deletions += 1; }
                Some(b'\\') if line == "\\ No newline at end of file" => {}
                _ => return None,
            }
        }
    }
    (seen && old == 0 && new == 0).then_some((additions, deletions))
}

pub(super) fn patch_coordinates(patch: &str, old_side: bool, line: u64) -> Option<(Option<u64>, Option<u64>)> {
    let mut old = 0u64;
    let mut new = 0u64;
    let mut in_hunk = false;
    for text in patch.split_terminator('\n') {
        if let Some(((old_start, _), (new_start, _))) = hunk_ranges(text) {
            old = old_start;
            new = new_start;
            in_hunk = true;
            continue;
        }
        if !in_hunk { continue; }
        let (old_exists, new_exists) = match text.as_bytes().first() {
            Some(b' ') => (true, true), Some(b'-') => (true, false), Some(b'+') => (false, true), _ => continue,
        };
        if (old_side && old_exists && old == line) || (!old_side && new_exists && new == line) {
            return Some((old_exists.then_some(old), new_exists.then_some(new)));
        }
        old = old.saturating_add(u64::from(old_exists));
        new = new.saturating_add(u64::from(new_exists));
    }
    None
}

fn validate_project_urls(service: &Service, row: &ProjectRow) -> Result<()> {
    let mut web_base = service.api.clone();
    if service.kind == ProviderKind::GitHub && service.api.host_str() == Some("api.github.com") {
        web_base.set_host(Some("github.com")).map_err(|_| ProviderError::InvalidResponse)?;
    } else {
        let suffix = match service.kind { ProviderKind::GitHub => "api/v3/", ProviderKind::GitLab => "api/v4/" };
        let prefix = service.api.path().strip_suffix(suffix).ok_or(ProviderError::InvalidResponse)?;
        web_base.set_path(prefix);
    }
    let sections = row.path.split('/').collect::<Vec<_>>();
    if row.id == 0 || sections.len() < 2 || sections.iter().any(|part| part.is_empty()) {
        return Err(ProviderError::InvalidResponse);
    }
    let expected = append(web_base, &sections).map_err(|_| ProviderError::InvalidResponse)?;
    for (raw, clone) in [(&row.web_url, false), (&row.clone_url, true)] {
        let url = Url::parse(raw).map_err(|_| ProviderError::InvalidResponse)?;
        let path = url.path().trim_end_matches('/');
        let path = if clone { path.strip_suffix(".git").unwrap_or(path) } else { path };
        if url.origin() != expected.origin() || path != expected.path() || !url.username().is_empty()
            || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
            return Err(ProviderError::InvalidResponse);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_gitlab_namespace_and_clone_destination() {
        let mut row: ProjectRow = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "Repo", "path": "repo", "path_with_namespace": "org/team/repo",
            "web_url": "https://git.example/code/org/team/repo",
            "http_url_to_repo": "https://git.example/code/org/team/repo.git", "default_branch": "main"
        })).unwrap();
        let service = Service { kind: ProviderKind::GitLab, api: api_base(ProviderKind::GitLab, "git.example/code").unwrap(), graphql: None };
        assert_eq!(row.path, "org/team/repo");
        assert!(validate_project_urls(&service, &row).is_ok());
        row.clone_url = "https://outside.example/code/org/team/repo.git".into();
        assert_eq!(validate_project_urls(&service, &row), Err(ProviderError::InvalidResponse));
    }

    #[test]
    fn omits_truncated_git_hub_patch_and_keeps_complete_rename() {
        let complete = "@@ -4,2 +4,2 @@\n context\n-before\n+after";
        assert_eq!(patch_counts(complete), Some((1, 1)));
        assert_eq!(patch_counts(complete.trim_end_matches("\n+after")), None);
        assert_eq!(patch_coordinates(complete, true, 5), Some((Some(5), None)));
        assert_eq!(patch_coordinates(complete, false, 4), Some((Some(4), Some(4))));
        assert_eq!(patch_coordinates(complete, false, 6), None);
    }

    #[test]
    fn identifies_pull_requests_in_github_issue_results() {
        let row: IssueRow = serde_json::from_value(serde_json::json!({
            "number": 9, "title": "review", "state": "open", "html_url": "https://github.com/a/b/pull/9",
            "pull_request": { "url": "https://api.github.com/repos/a/b/pulls/9" }
        })).unwrap();
        assert!(row.pull_request.is_some());
    }
}
