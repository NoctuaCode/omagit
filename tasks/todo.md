# Sindri implementation checklist

[Plan](plan.md) · [Specification](../SPEC.md). Task numbers match the plan. Dependencies are prerequisites, not permission to start implementation.

## Local terminal and Status

- [x] **01** Open a real terminal and show local status · no dependencies
- [x] **02** Configure and navigate the local project picker · 01
- [x] **03** Render and navigate staged and unstaged diffs · 01
- [x] **04** Stage and unstage an exact path · 03
- [x] **05** Stage an exact text hunk · 03
- [x] **06** Wire editor, ignore, discard, branch, stash, fetch and commit · 04, 09, 10

## Local history

- [x] **07** Browse commits and select changed files and commits · 03
- [x] **08** Apply commits or partial patches; check out, branch and tag · 07
- [x] **09** Browse the branch graph and operate on refs · 07
- [x] **10** Browse, pop and drop exact stash entries · 03
- [x] **11** Reword, squash and edit in place with recovery · 07

## Hosted browsing

- [x] **12** Configure and open a GitHub or GitLab project without cloning · 02
- [x] **13** Browse hosted commits, diffs and branch graphs · 07, 09, 12
- [x] **14** Browse reviews, descriptions, files and comments · 03, 12
- [x] **15** Browse issues, descriptions and comments · 12

## Hosted collaboration and settings

- [x] **16** Open a review request from Branches · 09, 12
- [x] **17** Submit review comments and manage threads · 14
- [x] **18** Approve and merge the confirmed revision · 14
- [x] **19** Change assignees and create review worktrees · 14
- [x] **20** Create, comment on and close issues · 15
- [x] **21** Read and update supported protected branch rules · 12
- [x] **22** Manage automation variables and write-only secrets · 12

## Review gates

- [x] Review the technical plan before implementation.
- [x] Build, run 25 approved local and offline tests, and exercise local tabs, commit amendment and hosted profile selection in a real terminal.
- [ ] Verify authenticated GitHub and GitLab workflows against approved sandbox projects. No live provider writes were performed.
