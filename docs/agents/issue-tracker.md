# Issue tracker conventions

Issues and tickets live in GitHub repository `hewel/zgui-js` on GitHub Project #1 (`zgui-js`, `https://github.com/users/hewel/projects/1`). Run all tracker actions with the `gh` CLI.

Before creating the first issue of a session, confirm the target repository with `gh repo view --json nameWithOwner`. Never file issues into an external upstream repository unless the user owns it.

## Commands

- **Create an issue.** Run `gh issue create --project "zgui-js" --title "..." --body "..."`. Use a heredoc for multi-line bodies.
- **Read an issue.** Run `gh issue view <number> --json number,title,body,labels,comments`.
- **List open issues.** Run `gh issue list --state open --json number,title,body,labels,comments --jq '[.[] | {number, title, body, labels: [.labels[].name], comments: [.comments[].body]}]'`.
- **Update Project #1 status.** Run `gh project item-edit 1 --owner hewel --url <issue-url> --field "Status" --value "Todo|In Progress|Done"`. Set `"In Progress"` when claiming work and `"Done"` when closing.
- **Link a sub-issue.** Run `gh issue create --parent <parent> ...` or `gh issue edit <parent> --add-sub-issue <child>`. If sub-issues are unavailable, place `Part of #<parent>` at the top of the child body.
- **Add a blocking dependency.** Run `gh issue create --blocked-by <n>,<n> ...` or `gh issue edit <child> --add-blocked-by <blocker>`. Check open blocker count with `gh api repos/hewel/zgui-js/issues/<n> --jq .issue_dependencies_summary.blocked_by` (`0` means unblocked).
- **Comment and label.** Run `gh issue comment <number> --body "..."` and `gh issue edit <number> --add-label "..."`.
- **Close an issue.** Post the closing summary with `gh issue comment`, set Project #1 `"Status"` to `"Done"`, and run `gh issue close <number>`.

## Pull request triage setting

**PRs as a request surface: no.**

GitHub shares one number space across issues and pull requests. Resolve an ambiguous `#<n>` with `gh pr view <n>` and fall back to `gh issue view <n>`.

## Wayfinder tickets

When using `/wayfinder`:

- **Map issue.** Create one issue labeled `wayfinder:map` on Project #1 holding Notes, Decisions-so-far, and Fog.
- **Child tickets.** Create sub-issues labeled `wayfinder:research`, `wayfinder:prototype`, `wayfinder:grilling`, or `wayfinder:task` and link dependencies with `--blocked-by`.
- **Claim and resolve.** Assign `@me`, set Project #1 `"Status"` to `"In Progress"`, post the result on resolution, set `"Status"` to `"Done"`, close the child issue, and append a pointer to the map's Decisions-so-far.
