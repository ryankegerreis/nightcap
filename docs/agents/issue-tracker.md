# GitHub Issues

Use `gh` in the Nightcap checkout. Before creating issues, verify that
`gh repo view --json nameWithOwner` returns `ryankegerreis/nightcap`.

**PRs as a request surface: no.** Triage issues only.

Publish specs and tickets with `gh issue create`. Read tickets with
`gh issue view <number> --json number,title,body,labels,comments`.
Use `gh issue list` to filter by state and label, and `gh issue edit` to
change labels. Post an explanation with `gh issue comment` before closing
an issue with `gh issue close`.

Use `--parent` and `--blocked-by` when creating issues. For existing
issues, use `--add-sub-issue` on the parent and `--add-blocked-by` on
the blocked issue. A ticket is ready when all its blockers are closed.

## Wayfinding operations

Use a `wayfinder:map` issue with child issues labelled `wayfinder:research`,
`wayfinder:prototype`, `wayfinder:grilling`, or `wayfinder:task`.
Before using a label for the first time, check `gh label list --limit 1000`
and create it with `gh label create <name>` if missing.

List the map's sub-issues in order. Take the first open, unassigned child
with no open blockers. Claim it with `gh issue edit <number> --add-assignee @me`.
Comment with the answer, close the child, and link the decision from the map.
