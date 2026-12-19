use super::*;
use serde_json::json;

impl Project {
    fn gitlab_requests_endpoint(&self) -> String {
        format!("projects/{}/merge_requests", encoded(&self.path))
    }

    pub(super) fn gitlab_list(&self, filter: Filter) -> io::Result<Vec<Summary>> {
        let state = match filter {
            Filter::Open => "opened",
            Filter::Closed => "closed",
            Filter::Merged => "merged",
        };
        let endpoint = self.gitlab_requests_endpoint();
        self.pages(&format!("{endpoint}?scope=all&state={state}"))?
            .iter()
            .map(|request| {
                Ok(Summary {
                    number: number(request, "iid")?,
                    title: text(request, "title"),
                    draft: draft_flag(request),
                })
            })
            .collect()
    }

    pub(super) fn gitlab_details(&self, number: u64) -> io::Result<Details> {
        let endpoint = format!("{}/{number}", self.gitlab_requests_endpoint());
        let metadata = self.api(&endpoint, "GET", None)?;
        let mut request = parse_request(&metadata)?;
        let refs = current_refs(&metadata);
        let mut files = Vec::new();
        let mut warning = String::new();
        if let Some(refs) = refs {
            let mut omitted = metadata["changes_count"]
                .as_str()
                .is_some_and(|value| value.ends_with('+'));
            for mut file in self.pages(&format!("{endpoint}/diffs?unidiff=true"))? {
                omitted |= flag(&file, "collapsed") || flag(&file, "too_large");
                let patch = match file.get_mut("diff") {
                    Some(Value::String(patch)) => std::mem::take(patch),
                    _ => String::new(),
                };
                files.push(DiffFile {
                    old_path: text(&file, "old_path"),
                    new_path: text(&file, "new_path"),
                    patch,
                });
            }
            // The paginated diffs route follows the latest version, not a supplied SHA.
            let after = self.api(&endpoint, "GET", None)?;
            if current_refs(&after) != Some(refs) {
                return Err(io::Error::other(
                    "The GitLab diff changed while loading; refresh the review.",
                ));
            }
            request.diff_version = refs.parts().into_iter().map(str::to_owned).collect();
            if omitted {
                warning = "GitLab omitted some diffs because of its diff limits.".into();
            }
        } else {
            warning = "The current GitLab diff is not available yet; refresh to try again.".into();
        }
        let threads = self
            .pages(&format!("{endpoint}/discussions"))?
            .iter()
            .filter_map(|discussion| parse_thread(discussion, refs))
            .collect();
        Ok(Details {
            request: request.into(),
            ci: pipeline_status(&metadata).into(),
            threads,
            files,
            warning,
        })
    }

    pub(super) fn gitlab_apply(&self, request: &Request, action: &Mutation) -> io::Result<()> {
        let endpoint = format!("{}/{}", self.gitlab_requests_endpoint(), request.number);
        match action {
            Mutation::Approve => {
                self.gitlab_current_target(&endpoint, request)?;
                self.api(
                    &format!("{endpoint}/approve"),
                    "POST",
                    Some(json!({ "sha": expected_head(request)? })),
                )?
            }
            Mutation::Merge | Mutation::AutoMerge => {
                return self.gitlab_merge(
                    &endpoint,
                    request,
                    matches!(action, Mutation::AutoMerge),
                );
            }
            Mutation::Close => {
                self.api(&endpoint, "PUT", Some(json!({ "state_event": "close" })))?
            }
            Mutation::Description(description) => {
                reject_quick_actions(description)?;
                let current = self.api(&endpoint, "GET", None)?;
                unchanged_description(current["description"].as_str(), request)?;
                let mut update = json!({ "description": description });
                if let Some(version) = current["lock_version"].as_u64() {
                    update["lock_version"] = json!(version);
                }
                self.api(&endpoint, "PUT", Some(update))?
            }
            Mutation::Draft(draft) => return self.gitlab_set_draft(&endpoint, *draft),
            Mutation::Assign(username) => return self.gitlab_assign(&endpoint, username),
            Mutation::Resolve(id) => self.api(
                &format!("{endpoint}/discussions/{}", encoded(id)),
                "PUT",
                Some(json!({ "resolved": true })),
            )?,
            Mutation::Comment(comment) => {
                reject_quick_actions(&comment.body)?;
                let mut body = json!({ "body": comment.body });
                let resource = if let Some(anchor) = &comment.anchor {
                    let metadata = self.api(&endpoint, "GET", None)?;
                    body["position"] = inline_position(request, &metadata, anchor)?;
                    "discussions"
                } else {
                    "notes"
                };
                self.api(&format!("{endpoint}/{resource}"), "POST", Some(body))?
            }
        };
        Ok(())
    }

    pub(super) fn gitlab_identity(&self, id: u64) -> io::Result<String> {
        let endpoint = format!("{}/{id}", self.gitlab_requests_endpoint());
        let request = self.api(&endpoint, "GET", None)?;
        Ok(number(&request, "id")?.to_string())
    }

    pub(super) fn gitlab_check_inline_revision(&self, request: &Request) -> io::Result<()> {
        let endpoint = format!("{}/{}", self.gitlab_requests_endpoint(), request.number);
        let metadata = self.api(&endpoint, "GET", None)?;
        reviewed_diff(request, &metadata)?;
        Ok(())
    }

    fn gitlab_current_target(&self, endpoint: &str, request: &Request) -> io::Result<()> {
        let current = self.api(endpoint, "GET", None)?;
        if field(&current, "target_branch") != Some(request.target.as_str()) {
            return Err(io::Error::other(
                "The GitLab merge request target changed. Refresh and review the new target.",
            ));
        }
        Ok(())
    }

    fn gitlab_merge(&self, endpoint: &str, request: &Request, auto: bool) -> io::Result<()> {
        self.gitlab_current_target(endpoint, request)?;
        let result = self.api(
            &format!("{endpoint}/merge"),
            "PUT",
            Some(json!({ "sha": expected_head(request)?, "auto_merge": auto })),
        )?;
        // GitLab can return 200 without merging; only the returned state confirms it.
        // https://docs.gitlab.com/api/merge_requests/#merge-a-merge-request
        if field(&result, "state") == Some("merged")
            || (auto && flag(&result, "merge_when_pipeline_succeeds"))
        {
            return Ok(());
        }
        Err(io::Error::other(if auto {
            "GitLab did not enable auto-merge."
        } else {
            "GitLab did not merge the request."
        }))
    }

    fn gitlab_set_draft(&self, endpoint: &str, draft: bool) -> io::Result<()> {
        let current = self.api(endpoint, "GET", None)?;
        if draft_flag(&current) == draft {
            return Ok(());
        }
        // Updating the title is GitLab's documented REST-compatible draft toggle.
        // https://docs.gitlab.com/user/project/merge_requests/drafts/
        let title = field(&current, "title")
            .ok_or_else(|| io::Error::other("GitLab did not return the merge request title."))?;
        let mut body = if draft {
            json!({ "title": format!("Draft: {title}") })
        } else {
            let title = ready_title(title);
            if title.is_empty() {
                return Err(io::Error::other("Set a non-draft title in GitLab first."));
            }
            json!({ "title": title })
        };
        if let Some(lock_version) = current["lock_version"].as_u64() {
            body["lock_version"] = json!(lock_version);
        }
        let updated = self.api(endpoint, "PUT", Some(body))?;
        if draft_flag(&updated) != draft {
            return Err(io::Error::other("GitLab did not change the draft status."));
        }
        Ok(())
    }

    fn gitlab_assign(&self, endpoint: &str, username: &str) -> io::Result<()> {
        let username = username.trim().trim_start_matches('@');
        if username.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Enter a GitLab username.",
            ));
        }
        let users = self.pages(&format!("users?username={}", encoded(username)))?;
        let mut matching = users.iter().filter(|user| {
            field(user, "username").is_some_and(|name| name.eq_ignore_ascii_case(username))
        });
        let user = matching
            .next()
            .filter(|_| matching.next().is_none())
            .ok_or_else(|| io::Error::other("No unique GitLab user matched that username."))?;
        let id = number(user, "id")?;
        let updated = self.api(endpoint, "PUT", Some(json!({ "assignee_ids": [id] })))?;
        if !updated["assignees"].as_array().is_some_and(|assignees| {
            matches!(assignees.as_slice(), [assignee] if assignee["id"].as_u64() == Some(id))
        }) {
            return Err(io::Error::other("GitLab did not set that user as the assignee."));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DiffRefs<'a> {
    base: &'a str,
    start: &'a str,
    head: &'a str,
}

impl<'a> DiffRefs<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        Some(Self {
            base: field(value, "base_sha")?,
            start: field(value, "start_sha")?,
            head: field(value, "head_sha")?,
        })
    }

    fn parts(self) -> [&'a str; 3] {
        [self.base, self.start, self.head]
    }
}

fn current_refs(metadata: &Value) -> Option<DiffRefs<'_>> {
    let refs = DiffRefs::parse(&metadata["diff_refs"])?;
    // A push can update the source SHA before GitLab prepares the new diff.
    if field(metadata, "sha").is_some_and(|sha| sha != refs.head) {
        return None;
    }
    Some(refs)
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|value| !value.is_empty())
}

fn flag(value: &Value, key: &str) -> bool {
    value[key].as_bool().unwrap_or(false)
}

fn draft_flag(value: &Value) -> bool {
    value["draft"]
        .as_bool()
        .unwrap_or_else(|| flag(value, "work_in_progress"))
}

fn ready_title(mut title: &str) -> &str {
    const PREFIXES: [&str; 6] = ["Draft:", "[Draft]", "(Draft)", "WIP:", "[WIP]", "(WIP)"];
    while let Some(rest) = PREFIXES.iter().find_map(|prefix| {
        let (start, rest) = title.trim_start().split_at_checked(prefix.len())?;
        start.eq_ignore_ascii_case(prefix).then_some(rest)
    }) {
        title = rest.trim_start();
    }
    title
}

fn parse_request(value: &Value) -> io::Result<Request> {
    Ok(Request {
        number: number(value, "iid")?,
        identity: number(value, "id")?.to_string(),
        title: text(value, "title"),
        author: text(&value["author"], "username"),
        created_at: text(value, "created_at"),
        updated_at: text(value, "updated_at"),
        status: match value["state"].as_str() {
            Some("opened") => RequestStatus::Open,
            Some("closed") => RequestStatus::Closed,
            Some("merged") => RequestStatus::Merged,
            Some("locked") => RequestStatus::Locked,
            _ => RequestStatus::Unknown,
        },
        source: text(value, "source_branch"),
        target: text(value, "target_branch"),
        draft: draft_flag(value),
        head: field(value, "sha")
            .or_else(|| field(&value["diff_refs"], "head_sha"))
            .unwrap_or_default()
            .into(),
        description: text(value, "description"),
        diff_version: Vec::new(),
    })
}

fn pipeline_status(value: &Value) -> &str {
    field(&value["head_pipeline"], "status")
        .or_else(|| field(&value["pipeline"], "status"))
        .unwrap_or("No visible pipeline")
}

fn parse_thread(value: &Value, current: Option<DiffRefs<'_>>) -> Option<Thread> {
    let id = field(value, "id")?;
    let mut notes = value["notes"]
        .as_array()?
        .iter()
        .filter(|note| !flag(note, "system"));
    let first = notes.next()?;
    let position = &first["position"];
    let mut resolvable = false;
    let mut unresolved = false;
    let notes = std::iter::once(first)
        .chain(notes)
        .map(|note| {
            if flag(note, "resolvable") {
                resolvable = true;
                unresolved |= !flag(note, "resolved");
            }
            Note {
                author: text(&note["author"], "username"),
                body: text(note, "body"),
            }
        })
        .collect();
    Some(Thread {
        id: id.into(),
        anchor: parse_anchor(position),
        inline: position.is_object(),
        resolvable,
        resolved: resolvable && !unresolved,
        outdated: position.is_object()
            && (current.is_none() || DiffRefs::parse(position) != current),
        notes,
    })
}

fn parse_anchor(position: &Value) -> Option<Anchor> {
    if field(position, "position_type")? != "text" {
        return None;
    }
    let line_number = |key: &str| {
        usize::try_from(position[key].as_u64()?)
            .ok()
            .filter(|&line| line > 0)
    };
    let old = line_number("old_line");
    let (side, line, other) = match line_number("new_line") {
        Some(new) => (Side::New, new, old),
        None => (Side::Old, old?, None),
    };
    Some(Anchor {
        old_path: field(position, "old_path")?.into(),
        new_path: field(position, "new_path")?.into(),
        side,
        line,
        other,
    })
}

pub(super) fn reject_quick_actions(text: &str) -> io::Result<()> {
    // A comment or description must not implicitly execute a second, unconfirmed action.
    // https://docs.gitlab.com/user/project/quick_actions/
    let normalized;
    let text = if text.contains('\r') {
        normalized = text.replace('\r', "");
        normalized.as_str()
    } else {
        text
    };
    if text.lines().any(|line| {
        let Some(command) = line.trim_start().strip_prefix('/') else {
            return false;
        };
        let name_len = command
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || b"_-".contains(b))
            .count();
        name_len != 0
            && command[name_len..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
    }) {
        return Err(io::Error::other(
            "GitLab may execute slash commands. Wrap command text in backticks and try again.",
        ));
    }
    Ok(())
}

fn expected_head(request: &Request) -> io::Result<&str> {
    if !matches!(request.head.len(), 40 | 64)
        || !request.head.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err(io::Error::other(
            "The reviewed source commit is unavailable; refresh the review.",
        ));
    }
    Ok(&request.head)
}

fn reviewed_diff<'a>(request: &Request, metadata: &'a Value) -> io::Result<DiffRefs<'a>> {
    let head = expected_head(request)?;
    current_refs(metadata)
        .filter(|refs| {
            refs.head == head
                && refs
                    .parts()
                    .into_iter()
                    .eq(request.diff_version.iter().map(String::as_str))
        })
        .ok_or_else(|| {
            io::Error::other(
                "The GitLab diff changed or is not ready; the inline comment was not posted.",
            )
        })
}

fn inline_position(request: &Request, metadata: &Value, anchor: &Anchor) -> io::Result<Value> {
    let refs = reviewed_diff(request, metadata)?;
    // https://docs.gitlab.com/api/discussions/#create-a-new-thread-in-the-merge-request-diff
    let mut position = json!({
        "position_type": "text",
        "base_sha": refs.base,
        "start_sha": refs.start,
        "head_sha": refs.head,
        "old_path": anchor.old_path,
        "new_path": anchor.new_path,
    });
    let (old, new) = match anchor.side {
        Side::Old => (Some(anchor.line), anchor.other),
        Side::New => (anchor.other, Some(anchor.line)),
    };
    if let Some(line) = old {
        position["old_line"] = json!(line);
    }
    if let Some(line) = new {
        position["new_line"] = json!(line);
    }
    Ok(position)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "c30caf1e332959323e6559e6f1cc110daebe0457";

    #[test]
    fn gitlab_request_keeps_dates_and_uses_lifecycle_status() {
        let value = json!({
            "iid": 7, "id": 71, "state": "opened", "draft": true,
            "created_at": "2026-10-01T07:30:00.000Z", "updated_at": "2026-10-02T09:00:00.000Z",
            "detailed_merge_status": "need_rebase"
        });
        let request = parse_request(&value).unwrap();
        assert_eq!(request.status.label(request.draft), "Draft");
        assert_eq!(request.created_at, "2026-10-01T07:30:00.000Z");
        assert_eq!(request.updated_at, "2026-10-02T09:00:00.000Z");
    }

    #[test]
    fn gitlab_comments_and_descriptions_cannot_implicitly_execute_actions() {
        assert!(reject_quick_actions("Looks good.\n/approve").is_err());
        assert!(reject_quick_actions("/app\rove").is_err());
        assert!(reject_quick_actions("  /assign @someone").is_err());
        assert!(reject_quick_actions("Quote `/approve` here.\n/usr/local/bin").is_ok());
    }

    fn revision() -> (Request, Value) {
        let request = Request {
            head: HEAD.into(),
            diff_version: ["base", "start", HEAD].map(str::to_owned).into(),
            ..Request::default()
        };
        let response = json!({
            "sha": HEAD,
            "diff_refs": { "base_sha": "base", "start_sha": "start", "head_sha": HEAD },
        });
        (request, response)
    }

    #[test]
    fn renamed_context_position_keeps_both_paths_and_distinct_line_numbers() {
        let (request, response) = revision();
        let position = inline_position(
            &request,
            &response,
            &Anchor {
                old_path: "old/name.rs".into(),
                new_path: "new/name.rs".into(),
                side: Side::Old,
                line: 6,
                other: Some(9),
            },
        )
        .unwrap();
        assert_eq!(
            position,
            json!({
                "position_type": "text", "base_sha": "base", "start_sha": "start",
                "head_sha": HEAD, "old_path": "old/name.rs", "new_path": "new/name.rs",
                "old_line": 6, "new_line": 9,
            }),
        );
    }

    #[test]
    fn deleted_line_position_omits_new_line() {
        let (request, response) = revision();
        let anchor = Anchor {
            old_path: "deleted.rs".into(),
            new_path: "deleted.rs".into(),
            side: Side::Old,
            line: 2,
            other: None,
        };
        let position = inline_position(&request, &response, &anchor).unwrap();
        assert!(position.get("new_line").is_none());
        assert_eq!(position["old_line"], json!(2));
    }

    #[test]
    fn inline_comment_rejects_push_or_retarget_even_if_diff_head_did_not_change() {
        let (request, mut response) = revision();
        let anchor = Anchor {
            old_path: "change.rs".into(),
            new_path: "change.rs".into(),
            side: Side::New,
            line: 15,
            other: None,
        };
        response["sha"] = json!("pushed");
        assert!(inline_position(&request, &response, &anchor).is_err());
        response["sha"] = json!(HEAD);
        response["diff_refs"]["start_sha"] = json!("different-target");
        assert!(inline_position(&request, &response, &anchor).is_err());
    }

    #[test]
    fn discussion_on_an_old_base_is_outdated_and_preserves_replies() {
        let (_, response) = revision();
        let discussion = json!({
            "id": "discussion",
            "notes": [{
                "body": "First comment",
                "resolvable": true,
                "resolved": false,
                "position": {
                    "position_type": "text", "base_sha": "previous", "start_sha": "start",
                    "head_sha": HEAD, "old_path": "a.rs", "new_path": "a.rs", "new_line": 10,
                },
            }, { "body": "Reply", "resolvable": false }],
        });
        let thread = parse_thread(&discussion, current_refs(&response)).unwrap();
        assert!(thread.outdated && thread.resolvable && !thread.resolved);
        assert_eq!(thread.anchor.unwrap().line, 10);
        assert_eq!(thread.notes[1].body, "Reply");
    }

    #[test]
    fn draft_prefix_removal_leaves_non_prefix_title_text() {
        assert_eq!(
            ready_title(" [WIP] (draft) Draft: fix café: draft"),
            "fix café: draft",
        );
    }
}
