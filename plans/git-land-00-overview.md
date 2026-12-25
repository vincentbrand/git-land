# git land — 00 Overview

The name is `git land` (binary: `git-land`). Licence: MIT.

## Goal

Paid CI runners are the main cost of the project. Code is cheap to produce, so many small PRs arrive, and each one starts a paid run.

`git land` moves most of that checking to the local machine and sends far fewer, larger, already-verified changes to GitHub:

1. Every branch is checked locally with `act` and must be green on its own.
2. Green branches are merged locally into one integration branch.
3. The merged result is checked once more with `act`.
4. One batch PR goes to `develop`. GitHub's runners run once for the whole batch.

Twenty runner jobs become one. The GitHub run stays as the final check; it just runs much less often.

## Principles

- **Three answers, not two.** Every local check ends as green, red or unknown. Unknown means `act` could not give a trustworthy answer.
- **Honesty over cleverness.** When `act` cannot run something, the tool says so. It does not try to fix or work around `act`. The affected work goes to GitHub the regular way.
- **When in doubt, unknown.** Nothing is ever reported green unless the job really ran and passed.
- **Language-agnostic.** `act` runs whatever the workflow file says. The tool never needs to know whether the project is PHP, Rust, Python or Node.
- **Fully automatic.** Once set up, branches are picked up, checked, batched and handed off without manual steps. A manual "go" exists for when a batch should leave now.
- **Configurable per repo.** Batch size, triggers and behaviour are settings, not code.
- **Branch model unchanged.** `develop` → `staging` → `main` stays as it is. Batches land in `develop`.

## How it fits into Git

No changes to Git itself. Two standard extension points:

- **Custom command.** A program on the PATH called `git-land` becomes `git land`. This is the Rust binary, the conductor.
- **pre-push hook.** Git runs it before every push and blocks the push if it fails. This is the gate.

A local hook can be skipped with `--no-verify`, and coding agents use that flag. The hook is a guard rail, not a lock. The real lock is covered in plan 05.

## Architecture

```
agent worktrees (branches)
        │  enqueue
        ▼
┌──────────────────────────── git land ────────────────────────────┐
│  queue ──► verdict engine (act, per branch, in scratch worktree) │
│              │ green        │ red            │ unknown           │
│              ▼              ▼                ▼                   │
│         batch pool     held locally     regular PR to develop    │
│              │                                                   │
│     trigger: commits / lines / time / manual go                  │
│              ▼                                                   │
│   merge into integration branch ──► final act run                │
│              │ green                    │ red                    │
│              ▼                          ▼                        │
│      one batch PR to develop      bisect, drop culprit, retry    │
└──────────────────────────────────────────────────────────────────┘
        │
        ▼
GitHub runners: one run per batch, plus the regular PRs for unknowns
```

Components: config, verdict engine, queue, batch assembler, handoff, background runner, learning store (skip list, drift log, savings).

## What happens to each verdict

| Verdict | Meaning | What happens |
|---|---|---|
| Green | Every job ran locally and passed | Branch enters the batch pool |
| Red | A job ran and failed because of the code | Branch is held locally and reported; the owning agent fixes and re-queues it |
| Unknown | At least one job could not be judged locally | Branch leaves the batch and goes to GitHub as a regular PR |

## Plan series

| # | Plan | Delivers |
|---|---|---|
| 01 | Foundation and config | The Rust binary, the `git land` commands, the config file |
| 02 | Verdict engine | `act` on one branch, answering green, red or unknown per job |
| 03 | Queue and isolation | Many branches checked without touching the agents' worktrees |
| 04 | Batch assembly and triggers | Count, lines and time triggers, local merge, final run, bisect |
| 05 | Handoff to GitHub | One batch PR to `develop`, the regular path for unknowns, the push gate |
| 06 | Automation and learning | Background runner, skip list, drift detection, savings report |
| 07 | Test project and validation | The awkward demo repo, end-to-end runs, first real repo |

## Testing strategy

The demo project is deliberately the last plan, so functionality gets finished first.

- Plans 01 to 06 are tested with a **scripted stand-in for `act`** (a small script that replays recorded output and exit codes) and **throwaway git repos** created inside the tests.
- Optional early reality checks on an existing repo:
  - after plan 02: read-only (`git land check` reports verdicts, changes nothing)
  - after plan 04: dry run (assembles a batch locally, pushes nothing)
- Plan 07 builds the demo repo and runs everything end to end.

## Open questions

1. **A job that is unknown on every branch.** Workflows are shared, so if one job can never run under `act`, every branch has an unknown job and everything takes the regular path. Nothing is saved. The optional switch `unknown_joins_batch` (off by default) lets such branches join the batch with that job marked "not verified locally". Decide per repo once the spike in plan 02 shows how common this is.
2. **Merge style of the batch PR.** Merge commit (keeps each branch visible in history) or squash. Plans assume a merge commit.
3. **Who merges the batch PR.** Auto-merge when GitHub is green, or a human click. Plans assume auto-merge is a setting, off by default.
4. **The lock.** Agents without push credentials, or a GitHub ruleset. See plan 05.
5. **Final run comes back unknown.** Plans assume: retry once, then leave the batch pool intact and report.
6. **Flaky tests.** Whether a red gets one automatic retry before it counts.

## Risks

| Risk | Effect | Mitigation |
|---|---|---|
| `act` differs from GitHub's runners | Local green, GitHub red | GitHub run stays the final check; drift detection (plan 06) demotes unreliable jobs to unknown |
| Verdict rules are written from `act`'s documentation, not observed output | Wrong classification | Half-day spike at the start of plan 02 records real behaviour |
| Local machine becomes the bottleneck | Queue backs up | Concurrency limit, result cache per commit, skip list |
| Agents bypass the gate with `--no-verify` | Unbatched pushes, cost returns | Remove push credentials from agents or enforce with a ruleset |
| Large batch fails on GitHub | Many changes blocked at once | Batch size triggers, drift log, batch can be split and resent |
| Branches conflict when merged | Batch cannot be assembled | Conflicting branch is dropped from the batch and reported, the rest continues |
