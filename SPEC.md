# Sindri product specification

## Objective

- **Users** → developers who manage local Git repositories and review work hosted on GitHub or GitLab.
- **Outcome** → inspect changes, make local Git edits, and handle provider reviews and issues without leaving a full-screen terminal interface, except when opening the editor.
- **Scope** → Linux first; Rust 2024 from `Cargo.toml`. Use the installed Git executable for local operations. Choose and pin terminal, configuration, and provider dependencies during implementation planning.
- **Non-goals** → automatic cloning, background writes to providers, force-push, and a general-purpose Git command shell.

## Startup and project discovery

```mermaid
flowchart TD
    Start[Start Sindri] --> Repo{Inside a Git worktree?}
    Repo -->|Yes| Local[Open local project]
    Repo -->|No| Picker[Open project picker]
    Picker --> Roots[Scan configured local roots]
    Picker --> Provider[Select GitHub or GitLab profile]
    Roots --> Local
    Provider --> Hosted[Select hosted project and open without cloning]
    Hosted --> Need{Local action requested?}
    Need -->|No| Hosted
    Need -->|Yes| Checkout[Open matching checkout or confirm a clone destination]
    Checkout --> Local
```

| Input | Behavior |
| --- | --- |
| Start inside a worktree | Open its root, including linked worktrees and newly initialized repositories. Default tab → Status. Local tabs work without a provider or network access. |
| Start outside a worktree | Open the picker. Offer configured GitHub and GitLab profiles and local results. A hosted profile lists accessible projects, with pagination and search. An empty or unauthorized profile shows the reason and allows switching profiles. |
| Select a hosted project | Open the provider's default branch and select Commits. Show hosted commits, diffs, branches, review requests, issues and available settings without creating a checkout. Status and Stash explain that they require a checkout. |
| Request a local-only action in hosted mode | Offer to open a matching checkout or clone to an explicit user-selected destination. Cancel leaves hosted mode unchanged; on success, open the local project but do not automatically perform the pending mutation. |
| Press `:` | Open the command palette from any tab. Type to fuzzy-filter command names, use `↑` / `↓` or `Ctrl-P` / `Ctrl-N` to move, and press `Enter` to run the highlighted command. Escape preserves the active project, selection, and filter. |
| Press `F2` in the picker | Choose a host from the `gh` and `glab` login configuration or a Sindri provider profile. Host selection and hosted project search stay in the picker popup until a project is selected. `F3` loads the next page. In all picker lists, typing fuzzy-finds loaded results and `↑` / `↓` or `Ctrl-P` / `Ctrl-N` moves the selection. |
| Scan for local repositories | Scan configured roots, defaulting to the launch directory if none are set. Root depth = 0; default maximum depth = 2, inclusive. Do not follow directory symlinks or descend into `.git` metadata. Skip unreadable entries and keep the picker usable. Depth limits local scanning, not provider project search. |
| Match a local remote to a provider | Match host and project path against configured profiles. If multiple remotes or profiles match, show the candidates and let the user choose; never infer write targets from list order. |

## Terminal interface

| Surface | Contract |
| --- | --- |
| Layout | Full-screen tab bar → Status, Commits, Branches, Pull Requests or Merge Requests, Issues, Stash, Settings where available. Left pane → selection list. Right pane → selection preview. Show current project, local or hosted mode, and focused pane. |
| Navigation | `↑` / `↓` or `k` / `j` move within the focused list or preview. With list focus, `←` / `→` or `h` / `l` change tabs. With preview focus, those keys scroll horizontally where applicable. `Enter` focuses an interactive preview; `Esc` unwinds a popup, search, or preview focus before any higher-level action. Text input takes precedence over global keys. |
| Help | `?` toggles a popup showing bindings for the current mode, tab and focus; unavailable actions include a reason. |
| Action menus | The footer follows the active tab and focused pane. Press `Space` for the bottom command menu, then a family key to see its actions. `Esc` goes back one layer; typing in a filter, picker, or form never opens the menu. Press `M` to mark paths in Status or commits in Commits. A menu selection opens the same confirmation as the direct action when confirmation is required. |
| Search | `/` filters the current tab's list, case-insensitively, by the labels and identifiers shown there. `Enter` retains the filter; `Esc` while editing restores the previous filter. Filters are per project and tab. Provider-backed lists must either search all supported results or label the filter as limited to loaded results. |
| Pickers and messages | Use `↑` / `↓` or `Ctrl-P` / `Ctrl-N` in fuzzy lists. In a commit message, `Ctrl-O` adds a line and `Enter` submits. |
| Diffs | Side-by-side by default, with old and new line numbers and synchronized vertical scrolling. Deletions are red and additions are green in both layouts. Status and Commits share a configurable side-by-side or unified layout. Review requests and Stash use side-by-side. On narrow terminals, horizontal scrolling preserves both sides. Binary, truncated and unavailable patches have a labeled state, not an empty text diff. |
| Loading and errors | Lists and previews show loading, empty, error and unavailable states separately. Scans, Git reads, and provider requests must not block input. A late response must not replace the active selection's preview. Restore the terminal on exit and when handing it to the editor. |

| Command | Behavior |
| --- | --- |
| `host` | Fuzzy-find a configured GitHub or GitLab host, then choose a project. |
| `project` | Choose a project on the active hosted session or the checkout's uniquely matched host. If no host is available, browse local checkouts (current first, then nested repositories and other discovered checkouts). Escape from the checkout's hosted picker also opens local results. |
| `clone` / `init` | Enter the source URL and destination for a clone, or the destination for an empty repository. Confirm the exact destination before writing; open it only after Git succeeds. |
| `fetch` | Fetch from Git's default remote without integrating changes. |
| `pull [flags]` | Enter optional flags, then pull. Defaults to fast-forward only with no automatic stash. Use `--rebase` or `--no-rebase` to opt into another integration strategy. Also supports `--ff-only`, `--autostash`, `--no-autostash`, and `--prune`; conflicting strategy or stash flags are rejected. A paused operation must finish before another pull. |
| `push [flags]` | Enter optional flags, then confirm the exact branch and remote. Pushes the current branch to its upstream, or to the same name on `origin` or the sole configured remote with `--set-upstream` or `--dry-run`. Also supports `--atomic`, `--signed`, `--signed=if-asked`, and `--no-signed`. No force pushes. |
| `worktree` | Fuzzy-find a local or remote-tracking branch, then enter a path. Creates a detached worktree at the selected commit. On a blank path, use a directory named for the checkout and branch under the launch directory, or beside the checkout if launched from inside it. Explicit relative paths resolve against the launch directory. |
| `settings` | Suspend the terminal interface and open Sindri's `config.toml` in the configured editor. |

`fetch`, `pull`, `push`, and `worktree` require an active local checkout.

Use `Space f` / `Space F` / `Space P` for fetch, pull, and push; `Space Z` for worktrees; `Space M` for remotes; and `Space o` to open, clone, or initialize a project. Other families follow the active tab, for example `Space c` for commit actions in Status, `Space l` for history in Commits, and `Space z` for stash actions.

## Tab behavior

### Status

| Surface | Acceptance |
| --- | --- |
| File list and preview | Show separate index and worktree states, including files with both staged and unstaged changes, plus untracked paths and conflicts. Distinguish index-to-worktree from commit-to-index diffs; show an empty commit baseline on an unborn branch. |
| Stage or unstage | Apply only to the selected file and requested index side. Keep the cursor on that file after refresh, or on the nearest remaining row if the file disappears. Unstaging preserves worktree content, including on an unborn branch. `Enter` focuses the diff and highlights the active hunk; `[` / `]` select adjacent hunks, `Tab` switches layers, `s` stages the highlighted unstaged text hunk, and `u` unstages the highlighted staged text hunk. Hunk actions require a modified tracked file with unchanged mode. On a stale or inapplicable patch, report the failure and refresh; never fall back to a whole-file operation. |
| Editor | `e` opens the selected existing file using the user's configured editor. Suspend the terminal interface while the editor is active; restore it and refresh status afterward. Deleted files cannot be opened as if they still exist. |
| Discard | Confirm the exact file and layer being discarded. Discarding tracked worktree edits restores from the index and leaves staged content intact. Deleting an untracked file is a separate confirmed operation; no blanket clean. |
| Ignore | Add a literal, repository-relative pattern to the root `.gitignore` for the selected untracked path. Do not untrack an already tracked path or stage `.gitignore` implicitly. |
| Branch and stash | Create or switch branches and create, pop or drop a selected stash from Status. Do not switch branches forcibly or hide Git conflicts. Pop conflicts preserve the stash entry. |
| Fetch and commit | Fetch the selected remote without merging or rebasing. Commit opens a message popup and commits the index only; unstaged changes stay unstaged. |
| Conflict recovery | Identify a paused merge, rebase, cherry-pick, or revert for this worktree. Edit a conflicted file and press `s` to confirm marking that path resolved. `F5` continues with Git's prepared message after all paths are resolved, `F6` aborts, and `F7` skips the current commit when supported. Confirm recovery actions and recheck the operation before running them. Conflicts left by a stash application have no operation to continue. |

### Commits

| Surface | Acceptance |
| --- | --- |
| List and preview | List commits on the left; right pane shows changed files and code diff for the selected file. `Enter` focuses the preview and highlights the active hunk in either diff layout. `[` / `]` select adjacent hunks in the focused diff and adjacent files from the list; `{` / `}` change files without leaving the preview. A merge commit names the comparison parent; default to its first parent. |
| Selection | Select multiple commits without losing the selection while scrolling. Show the count and execution order before an ordered operation. Single-target actions identify their target explicitly. |
| Apply or checkout | Cherry-pick a commit or a supported ordered selection into the current branch. Checkout a selected commit as detached `HEAD`; identify this state and offer branch creation. Create a named branch or tag at the selected commit. Merge commits require an explicit mainline choice where Git requires one. |
| Partial application | Apply selected file changes or text hunks from a commit as uncommitted changes when the patch applies. Show the selected paths or hunks and resulting staging behavior before applying. Unsupported patches or conflicts are reported without substituting a full cherry-pick. |
| Rewrite | Reword commits, squash contiguous selections, and pause on a selected commit for edits on the current branch. Reword and squash require a clean checkout. For edits, stage the amendment in Status; `F5` replays it onto the selected commit and `F6` cancels without discarding staged or working files. Publish the candidate history only when its final tree matches the staged tree and the branch still matches the original tip. Show the target and recovery reference before writing. Block rewrites when upstream safety cannot be established. Never push rewritten history. |

### Branches

| Surface | Acceptance |
| --- | --- |
| List and graph | Show local and remote-tracking branches in a checkout, or provider branches in hosted mode. Both previews show the selected branch's ancestry and merge edges. Press `Enter` to focus the graph and `j` / `k` to select commit nodes. |
| Checkout, delete and tag | Switch to the selected local branch, or offer to create a local tracking branch for a remote-tracking branch. Checkout a graph node as detached `HEAD`. Confirm deleting a local branch, use Git's safe deletion behavior, and never delete a remote ref as a side effect. Tag the selected branch tip. |
| Open a review request | Choose the provider project, source and target branches, title and description. If the source is not published at the intended revision, present the exact push separately for confirmation. Show the created request only after the provider confirms it. |

### Pull requests and merge requests

| Surface | Acceptance |
| --- | --- |
| List and preview | The MR/PR tab stays available in a checkout even without a remote, credentials, or any requests. It loads reviews from the unique configured project matching a fetch remote; if there are multiple matches, choose the project explicitly through `:` then `F2`. Left → number, title and state. Right → description, files and side-by-side diff with inline comments and threads. `Enter` enables navigation of files, lines and comments. If the provider omits a patch, label it and disable line actions for that patch. |
| Comments | Write general or inline comments, preview and explicitly submit drafts, and resolve or reopen existing threads where supported. Validate the inline anchor against the displayed revision before submitting; if the revision changed, require refresh and reselection. GitHub lets Sindri pin the reviewed commit but not atomically check the diff base; disclose that limit. |
| Approval and merge | Show the current approval and merge state. Confirm approval and merge separately with exact project, request number, and source revision. Pin approval to that revision and report rule satisfaction separately. Merge with a provider-enforced source revision check; recheck the target immediately before submission and disclose that the provider cannot check it atomically. Surface provider checks, conflicts or permission errors. |
| Assignees | View, add and remove assignees where permitted; show the resulting provider-confirmed set. |
| Local worktree | Fetch the reviewed revision and offer a user-selected new worktree path. Support forked requests through the provider's review refs when available. Do not switch or overwrite the current checkout. Pin the new worktree to the fetched reviewed revision and identify detached `HEAD` if used. |

### Issues

| Surface | Acceptance |
| --- | --- |
| List and preview | Left → number, title and state. Right → description and comments. Keep GitHub pull requests out of the issue list. |
| Actions | Create an issue with title and description, post a comment, and close an issue. Show the target before posting or closing; refresh from the provider after success. |

### Stash

| Surface | Acceptance |
| --- | --- |
| List and preview | Left → stash reference, message and date. Right → changed files and side-by-side diff, including untracked files when they were stashed. |
| Actions | Pop or drop the selected entry. Confirm drop using its message and identity. Revalidate the selected stash before the operation so a changed `stash@{n}` slot cannot affect another stash. On conflict, show Git's result without reporting the stash as dropped. |

### Settings

| Surface | Acceptance |
| --- | --- |
| Availability | Show Settings only when the provider and account can read at least one supported category. Gate writes separately; distinguish missing access from an empty settings list. |
| Protected branches | Show readable rules and values. Update supported rules after explicit confirmation showing project, affected branch pattern, and before/after values. Never bypass provider protections. |
| Continuous integration and delivery variables | List supported variable keys and non-secret values. Mask secret or protected values; never print, cache, or log those values. Allow explicitly confirmed creation, replacement and removal where supported. GitHub Actions secrets are write-only: show metadata, not a fabricated value. |

## Architecture and safety boundaries

```mermaid
flowchart LR
    Terminal[Terminal rendering and input] --> State[Project state and actions]
    State --> Git[Local Git adapter]
    State --> Host[Hosted project adapter]
    State --> Config[User configuration]
    Host --> Hub[GitHub]
    Host --> Lab[GitLab]
```

| Boundary | Contract |
| --- | --- |
| Configuration | User-owned config, outside repositories by default. `projects.roots` lists scan roots; `projects.scan_depth` defaults to `2`; `diff.layout` defaults to `side-by-side`; provider profiles name the provider, host, account and credential source. Never read credentials from a repository's config file for Sindri. |
| Provider credentials | Use credentials from an explicitly configured existing provider login or token source; choose exact mechanisms in planning. Restrict each credential to its configured host and use encrypted transport. Never include credentials in commands shown to the user, debug output or persisted project data. |
| Local operations | Pass paths, refs and messages as arguments or input, not interpolated shell. Validate mutation targets and honor Git safeguards. Repository or provider text must not emit terminal control sequences. |
| Destructive and remote writes | Confirm discard, stash drop, branch deletion, and history rewrites with the exact target. A distinct confirmation is required before any provider write. Cancel does not write. Read back resulting state; if it is uncertain whether a write completed, refresh rather than retrying automatically. |
| Provider capability | Treat the provider as the authority for access and supported operations. Handle not signed in, forbidden, unsupported, stale, and rate limited separately. A forbidden write must not be rendered as success. A provider error must not disable unrelated local tabs. |

Runtime configuration lives at `$XDG_CONFIG_HOME/sindri/config.toml`, or `~/.config/sindri/config.toml` when the first location is unset. `token_env` is optional; set it to the **name** of an environment variable, never its value. If omitted, unset, or empty, Sindri uses the configured host's `gh` or `glab` login. An explicit invalid credential does not trigger fallback. Use `:host` to choose a hosted profile or `:settings` to edit this file.

Press **F4** in any view to open Sindri's theme settings. **Tokyo Night** is the default. Choose **Follow Omarchy** to track changes to `~/.config/omarchy/current/theme/colors.toml` while Sindri is open, or **Terminal default** to use the terminal's colors. Follow Omarchy also uses terminal colors when no palette is readable. Press **Enter** to apply and save the choice in the `theme` file alongside `config.toml`, or **Esc** to close without saving.

```toml
[projects]
roots = ["/path/to/work"]
scan_depth = 2

[diff]
layout = "side-by-side"

[providers.github]
kind = "github"
host = "github.com"
token_env = "SINDRI_GITHUB_TOKEN"

[providers.gitlab]
kind = "gitlab"
host = "gitlab.com"
token_env = "SINDRI_GITLAB_TOKEN"
```

## Project structure and commands

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | Process entry and terminal lifecycle. |
| `src/app/` | Project context, state, focus, action dispatch, confirmation and refresh. |
| `src/ui/` | Tab rendering, panes, diff and graph, popups. |
| `src/git/` | Local Git operations and output decoding. |
| `src/provider/` | GitHub and GitLab adapters with shared project operations and explicit capability differences. |
| `src/config.rs` | User configuration and validation. |
| `tests/` | Integration coverage using disposable repositories when approved. |

| Purpose | Bash | Fish |
| --- | --- | --- |
| Build | `cargo build` | `cargo build` |
| Launch | `cargo run --` | `cargo run --` |
| Static check | `cargo check` | `cargo check` |
| Formatting | `cargo fmt --check` | `cargo fmt --check` |
| Automated tests, with approval | `cargo test` | `cargo test` |

Use Rust naming and `rustfmt`. Keep terminal rendering free of blocking repository or provider calls. Use distinct project state variants so a hosted project cannot supply an implicit filesystem target:

```rust
enum ProjectContext {
    Local(LocalProject),
    Hosted(HostedProject),
}
```

## Verification strategy

| Layer | Evidence |
| --- | --- |
| Focused behavior | Verify depth boundaries, mixed staged/unstaged diffs, selective hunk staging, stash identity changes, and stale preview responses. Use Rust unit tests only when approved. |
| Git integration | Use disposable repositories for unborn branches, linked worktrees, divergent histories, conflicts, detached checkout, and recovery after a rewrite pauses. Verify actual index, refs and worktree contents. |
| Provider integration | Check supported behavior against documented GitHub and GitLab contracts. Verify authenticated workflows with explicitly approved sandbox projects and operations; include forbidden actions, stale review revisions, pagination and secret redaction. |
| Terminal smoke | Launch the built application inside and outside a checkout. Exercise tab and pane focus, editor handoff, project switching, resize and quit in a real terminal. |

Ask before creating, changing, or running automated tests. Choose coverage targets and test timing during planning; no numeric target is set by this brief.

## Delivery checkpoints

1. **Local foundation and Status** → open normal, linked and unborn worktrees; switch between repositories with `:project`; verify depth limits, keyboard controls, mixed staging, hunk staging, editor handoff and confirmed mutations.
2. **Local history** → complete Commits, Branches and Stash, including graph navigation and rewrite recovery. Verify against a disposable repository, not this project's history.
3. **Hosted discovery and browsing** → choose either provider and open a hosted project without cloning; show actual remote commits, branches, diffs, reviews and issues. A local action must explain the checkout requirement.
4. **Hosted collaboration** → submit review comments, approve, merge, manage assignees, create a review worktree, and create, comment on and close issues with explicit targets and confirmations.
5. **Available project settings** → read supported values, update supported branch protections and variables, and prove secret redaction. A restricted account must not see actions it cannot perform.
