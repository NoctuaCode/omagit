# Terminal project management roadmap

Continuation of [the product specification](../SPEC.md). The original [plan](plan.md) and [checklist](todo.md) cover the initial release and stay intact. This roadmap expands the day-to-day workflow, not every switch offered by Git or a hosting provider. No force-push, automatic cloning, protection bypasses, or arbitrary shell commands.

```mermaid
flowchart TD
    A[1. Recover paused Git operations] --> B[2. Complete local sync]
    A --> C[3. Complete local editing and history]
    B --> D[4. Repository and checkout management]
    D --> E[5. Connect hosted tabs to the checkout]
    E --> F[6. Reviews and issues]
    F --> G[7. Checks and deployments]
    B --> H[8. Tags and releases]
    E --> H
    E --> I[9. Project settings]
    F --> J[10. Planning and inbox]
```

## Delivery plan

| # | Surface | Deliverable | Acceptance checkpoint |
| --- | --- | --- | --- |
| 1a | **Status: paused operations** | Identify merge, rebase, cherry-pick, and revert in the current worktree. Edit and mark individual conflicts resolved, continue with Git's prepared message, confirm abort and skip, and show conflicts without a resumable operation separately. | Resume an operation begun outside Sindri after reopening it. A linked checkout sees only its own operation. A moved operation is rejected; no generic reset or automatic skip. |
| 1b | **Status: conflict sides** | Inspect base, ours, and theirs for the selected path; confirm taking a side or recording its deletion. Label side semantics during rebase; support binary and missing sides without treating them as empty text. | Resolving one path leaves every unrelated path and index entry intact; retrying a stale choice requires refresh. |
| 2a | **Status: upstream sync** | Reuse `:fetch`, `:pull`, and `:push`. Show the local branch, upstream, and ahead/behind counts. Pull fast-forward only by default; offer merge or rebase explicitly, with conflicting flags rejected. Keep a confirmed, exact non-force push/publish target and report the outcome. | Verify ahead, behind, diverged, missing upstream, detached head, rejected push, and confirmed upstream setup against disposable repositories. |
| 2b | **Branches: integrate and track** | Compare divergence; rename local branches and set/change/unset upstream. Merge a selected ref into the current branch or rebase the current branch onto it. Distinguish creating a tracking branch from creating and switching. Create/delete a selected hosted branch where supported. | Confirmation shows source and destination; a moved ref, ambiguous remote, or branch checked out elsewhere is not silently substituted. |
| 3a | **Status: staging and messages** | Stage/unstage marked paths or all; discard an exact selected hunk; edit multiline commit messages; amend the tip with separate message-only and staged-content options. | Verify mixed layers, untracked files, and a stale hunk; message-only amend leaves staged content untouched. |
| 3b | **Commits: browsing and application** | Load older history, search by ref/path/author/message/commit ID, compare refs and commits, apply marked files/hunks, and revert selected commits. Select a branch or tag in hosted history; hand an exact commit to a matching checkout. | A commit past the initial load is findable. A failed partial application does not turn into a cherry-pick or an incomplete success. |
| 3c | **Commits: recovery** | Browse reflog and Sindri recovery refs; recover a deleted branch or detached tip into a new branch; start, mark good/bad, skip and reset a bisect. | Recovery creates a new ref without moving the current branch; restarting Sindri preserves the in-progress bisect. |
| 3d | **Stash** | Create from the tab: staged-only, selected paths, keep staged, and optional untracked files. Apply/pop with or without restoring the index; create a branch from a stash; apply individual files/hunks without consuming it. | Compare the selected stash identity before removal; conflicts and partial applications keep the entry. |
| 4a | **Picker** | Initialize locally, clone by URL to a confirmed path, create or fork a hosted repository, search projects on the provider, and find a matching known checkout. | No checkout is created until the path is confirmed. Search can find a project beyond the initially fetched page. |
| 4b | **Remotes** | List/add/rename/remove; edit fetch/push URLs separately; fetch all or prune explicitly; inspect tracking configuration. | Changes target one named remote and never expose credentials in the rendered URL or result. |
| 4c | **Worktrees and submodules** | Extend branch worktree creation with list/open/move/lock/unlock/remove/prune. List/init/update/sync selected submodules. | A dirty worktree is not removed; operations identify the exact path and preserve the current checkout. |
| 5a | **Connected local tabs** | Select and retain the exact hosted project for a checkout; keep Reviews, Issues, and available Settings under that checkout. Reuse the hosted components. | Multiple matches require an explicit choice; offline local tabs still work; a provider account change does not reuse a confirmed write. |
| 5b | **Find and confirm targets** | Add load-more or remote search to capped hosted lists and older branch graphs. Keep filters and selection after refresh. Show the actual account/project/item on confirmation and select the result when the provider confirms it. | Beyond-first-page items are discoverable; unsupported, forbidden, stale, and unknown write outcomes remain distinct. |
| 6a | **Reviews: discussion** | Navigate diff lines and threads, reply in place, draft/preview/submit comments, request changes or reviewers, and withdraw approvals where available. | Stale anchors are rejected without converting the draft into a general comment; selection survives refresh. |
| 6b | **Reviews: lifecycle** | Edit title/body/base, mark draft/ready, close/reopen, label/milestone, create from a fork, choose an allowed merge method, and manage auto-merge/queues where supported. Complete the pinned review worktree flow after an explicit clone. | Review revision remains pinned for merge or worktree creation. Failed checks and unsupported methods cannot be bypassed. |
| 6c | **Issues** | Edit/reopen, assign/unassign, label and schedule; edit/delete permitted comments; manage related, duplicate, and parent/sub-issues. Filter full project results and create a branch or link a review. | Complete create → triage → review → close/reopen from the connected checkout on each supported provider. |
| 7a | **Checks** | List runs and jobs; show required checks on a review; read logs, download artifacts, trigger workflows, retry failed jobs, and cancel runs. | Runs trace back to the exact commit; a retried job is not reported complete until the provider reports it. |
| 7b | **Deployments** | Inspect environments and deployments, approve manual gates, and roll back where supported. | Show the environment and revision before confirmation; never silently choose a production target or bypass gates. |
| 8a | **Tags** | List and compare; create annotated or signed tags; publish/delete exact local or remote tags with distinct confirmations. | Signed tags use Git's configured signer; no overwrite or deletion inferred from a remote-tracking name. |
| 8b | **Releases** | Create/edit/publish drafts, generate notes, and upload/download assets. | Release points to the selected tag, not a moved branch; publishing and replacing an asset are explicit. |
| 9a | **Settings: protected branches and automation** | Create/edit/remove supported protection rules; manage required reviews/checks/code-owner rules; select environment and supported scope/protection flags for variables and secrets. | Preview before/after; inherited settings and missing permissions are explained. Secret values remain write-only or masked. |
| 9b | **Settings: repository administration** | Set default branch and allowed merge methods; manage repository access, webhooks, and integrations. | Affects only the selected project; permission and integration changes are explicit and verified from the provider. |
| 10a | **Planning** | Manage project labels/milestones and update supported boards, iterations, or sprints. | Distinguish project items from organization/group items and enforce the selected scope. |
| 10b | **Inbox** | List assigned work, review requests, and notifications across configured projects; open items, mark notifications read, and unsubscribe where supported. | No cross-account writes; each row identifies its source and opens the correct project and item. |

## Verification and sequencing

- **Local slices:** static check after the last edit, then a manual terminal walkthrough against a disposable repository. Bash and Fish use the same static command: `cargo check --locked`.
- **Hosted slices:** verify read-only capability differences first. Use disposable provider projects and require separate authorization for each live write runbook. Never infer parity between GitHub and GitLab.
- **Automated tests:** ask once after implementation before adding, modifying, or running tests. Prioritize interrupted-operation recovery, stale targets, and branch/ref identity over keybinding-only tests.
- **Parallel work:** local history, provider project discovery, and tag/release browsing can proceed independently once the shared command and target contracts are settled. Integrate changes to terminal state and confirmations sequentially.
