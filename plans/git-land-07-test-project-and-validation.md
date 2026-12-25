# git land — 07 Test project and validation

## Goal

Prove the whole thing against real `act`, real Docker and real GitHub, first on a demo repo built to be awkward, then on a real project.

This plan is last on purpose. Everything before it is finished and tested with stand-ins, so no time goes into a demo project until the functionality exists.

## Depends on

01 to 06.

## Scope

### The demo repo

Deliberately awkward, so green, red and unknown all occur from day one.

- **Two languages** in one repo (for example a Python package and a Node package), each with its own tests, to show the tool does not care about the language.
- **Workflow jobs:**
  - lint and test per language — runnable under `act`
  - one job `act` cannot run (for example a macOS runner, or a job that needs a secret that only exists on GitHub)
- **Prepared branches:**

| Branch | Content | Expected |
|---|---|---|
| `agent/ok-1` … `ok-4` | Small valid changes | Green, batched |
| `agent/broken-test` | A test that fails on purpose | Red, held locally |
| `agent/needs-github` | Touches the job `act` cannot run | Unknown, regular PR |
| `agent/conflict-a`, `conflict-b` | Edit the same lines | One is dropped as conflict |
| `agent/clash-a`, `clash-b` | Each passes alone, together a test fails | Bisect names one |

A script recreates the repo and all branches from scratch, so every run starts clean.

Worst case, or in parallel, an existing project can be used instead of or next to the demo repo.

### End-to-end runs

1. **Verdicts.** `git land check` on each prepared branch gives the expected verdict with a sensible reason. Compare against the findings note from plan 02 and fix the rules where reality differs.
2. **Batch.** Queue the `ok` branches, fire each trigger in turn (commits, lines, time, manual), see one batch PR, one GitHub run, merge to `develop`.
3. **Red.** `broken-test` never leaves the machine; the report is good enough for an agent to fix it; after the fix it joins the next batch.
4. **Unknown.** `needs-github` arrives as a regular PR. Then switch `unknown_joins_batch` on and confirm it joins the batch with the job marked not verified locally.
5. **Conflict and clash.** The conflicting branch is dropped; bisect finds the clashing branch; the rest lands.
6. **Gate.** A direct `git push` of an agent branch is blocked. `--no-verify` gets through the hook and is stopped by the chosen lock (no credentials or ruleset).
7. **Automation.** Start `git land run`, commit on agent branches from separate worktrees, touch nothing else, watch it land.
8. **Learning.** The unrunnable job reaches the skip list. Force one drift case (a job that passes locally and fails on GitHub) and confirm it is recorded and demoted.
9. **Report.** `git land report` matches what GitHub's usage page shows for the same period.

### First real repo

Staged, each stage a few days:

1. **Read-only.** `git land check` only. Learn the unknown rate and whether `act` verdicts match GitHub. No change to the workflow.
2. **Dry run.** Batches assembled locally with `--dry-run`, branches still pushed the old way. Compare what the batch said with what GitHub said.
3. **Live, small.** Real handoff with a small batch size (for example 5 commits). Lock not yet enforced.
4. **Live, full.** Normal batch size, lock enforced.

Pick a repo with a simple pipeline first, not OxidDB. Go back a stage whenever drift shows up.

### Measure

Record GitHub runner minutes per week before stage 3 and after stage 4. That number is the result of the project.

## Out of scope

New features. Anything found here goes back into the plan it belongs to.

## Steps

1. Demo repo generator script and workflows.
2. End-to-end runs 1 to 9, fixing what breaks.
3. Update the findings note and classifier rules.
4. Real repo stages 1 to 4.
5. Before and after measurement, short write-up.

## Done when

- All nine end-to-end runs pass on the demo repo with real `act` and real GitHub.
- One real repo runs live at full batch size with the lock enforced.
- The before and after runner minutes are written down.
