# git land — 05 Handoff to GitHub

## Goal

A ready batch becomes one PR to `develop`. Branches with an unknown verdict go to GitHub the regular way. Nothing else reaches GitHub.

## Depends on

01 to 04.

## Scope

### Batch PR

1. Push the integration branch `land/batch-<id>`.
2. Open one PR to `develop` using the `gh` CLI.
3. PR body, generated: the branches in the batch, their commits, the local verdict per job, anything not verified locally, and what was dropped and why.
4. GitHub's runners run once for the batch. This is the final check.
5. On GitHub green: merge with a merge commit (auto-merge if `handoff.auto_merge` is on, otherwise a human merges).
6. After the merge: entries move to `landed`. Source branches are left alone unless `handoff.delete_landed_branches` is set.

`develop` → `staging` → `main` is not touched by the tool.

### When GitHub disagrees

Local green and GitHub red on the batch PR is the one case the whole design has to handle honestly.

- The batch PR stays open and is marked failed in the tool.
- The failing job is recorded as a drift event (used in plan 06).
- Entries go back to `green` in the pool but are held until someone decides: `git land retry <batch>` after a fix, or `git land split <batch>` to send the branches as regular PRs.

### Regular path for unknowns

A branch with verdict unknown is pushed as its own branch and gets its own ordinary PR to `develop`, labelled so it is clear why it skipped the batch, with the unknown reason in the body. GitHub's runners judge it as they do today.

With `batch.unknown_joins_batch = true`, a branch whose only problem is jobs that could not be judged locally joins the batch instead, and the PR body lists those jobs as not verified locally. Off by default.

### Red stays local

Red and conflict entries are never pushed. They are held and reported for the owning agent.

### The push gate

**pre-push hook**, installed by `git land init`:

- Allows a push only when it matches a handoff the tool has recorded (a batch branch, or a regular-path branch with an unknown verdict at that exact commit).
- Blocks everything else with a message that points to `git land add`.
- With hooks shared across worktrees, one install covers every agent.

**The hook is not a lock.** `git push --no-verify` skips it, and coding agents use that flag. Two real fixes; pick one per setup:

| Option | How | Trade-off |
|---|---|---|
| Agents have no push credentials | Only the `git land` process holds a token that can push. Agents run with a read-only remote or without credentials. | Strongest. Needs the agents' environment to be set up that way. |
| GitHub ruleset | Restrict branch creation and updates to the `land/*` and regular-path branch patterns, and restrict who can push them. Require PRs for `develop`. | Enforced server-side. Depends on plan and permissions on GitHub. |

Both can be combined. The hook stays in either case, because it gives a fast and clear message for honest mistakes.

### Workflow triggers on GitHub

Savings only happen if the runs really disappear. Check during setup:

- Agent branches are no longer pushed, so their `push` and `pull_request` runs are gone.
- A batch push should start one run, not two (`push` and `pull_request` for the same commit). `git land doctor` warns when the workflow triggers would double-run a batch.

## Out of scope

Deciding when to hand off (plan 04), background operation (plan 06).

## Steps

1. Push and PR creation for a ready batch, with generated body.
2. Poll PR checks, record the GitHub result per job.
3. Merge handling and `landed` state.
4. Failed batch handling: `retry`, `split`.
5. Regular path for unknown branches.
6. pre-push hook and its install in `init`.
7. `doctor` checks: `gh` authenticated, hook installed, workflow double-run warning.
8. Setup notes for the two lock options.

## Testing

- A local bare repo acts as the remote; a stand-in for `gh` records calls and replays check results.
- Ready batch → one push, one PR, correct body.
- Unknown branch → its own push and PR.
- Red branch → no push at all.
- Hook: recorded handoff passes, a direct `git push` of an agent branch is blocked, a moved commit is blocked.
- GitHub red on a locally green batch → drift event stored, pool held, `split` sends regular PRs.

## Done when

- A batch travels from the pool to a merged PR on `develop` with one GitHub run.
- Unknown branches arrive on GitHub as ordinary PRs.
- A direct push of an unchecked branch is stopped by the hook, and the chosen lock option is documented for the setup.
