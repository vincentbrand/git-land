# git land — 06 Automation and learning

## Goal

The whole flow runs without anyone typing commands, the tool stops wasting time on jobs it cannot judge, it notices when local results stop matching GitHub, and it shows what was saved.

## Depends on

01 to 05.

## Scope

### Background runner

`git land run` is a long-running process for one repo:

- **Pickup.** Watches local branches matching `watch.branches` (for example `agent/*`). A new or moved branch is added to the queue. A `post-commit` hook can call `git land add` for instant pickup; the watcher is the safety net.
- **Check.** Runs the worker from plan 03.
- **Trigger.** Evaluates the triggers from plan 04 on every change and on a timer, so the time trigger fires even when nothing else happens.
- **Handoff.** Runs plan 05 for ready batches and unknown branches, and follows open PRs to their result.
- **Recovery.** On start, cleans scratch worktrees, re-queues interrupted checks and resumes open batches.

Installable as a user service (`git land run --install`, launchd on macOS, systemd user unit on Linux) so it survives restarts. One log file, `git land status` works while it runs.

A quiet settle time (a branch must be unchanged for a short, configurable period before it is picked up) avoids checking half-finished work while an agent is still committing.

### Skip list

The smart part. The tool remembers which jobs came back unknown and stops trying them locally.

- After a job is unknown for the same reason `learning.skip_after` times (default 2), it goes on the skip list for this repo.
- A job on the skip list is marked unknown in preflight, with the stored reason, and costs no Docker time.
- An entry is retried when the workflow file changes, when the `act` version changes, or after `learning.skip_retry_days`.
- Infrastructure reasons (Docker down, image pull failed) never put a job on the list.
- `git land skips` lists entries; `git land skips clear <job>` removes one.

This is honest by design: the list only ever turns "try and get unknown" into "unknown straight away". It never turns anything green.

### Drift detection

`act` is close to GitHub's runners, not identical. For every job that ran both locally and on GitHub for the same batch, compare the results.

| Local | GitHub | Meaning |
|---|---|---|
| Green | Green | Agreement |
| Green | Red | Drift. The dangerous one. |
| Red | — | Never reached GitHub |

- Each drift event is stored with job, batch and log references.
- A job with `learning.drift_limit` drift events (default 2) within a window is no longer trusted locally: it is treated as unknown until someone clears it. The tool does not try to fix `act`.
- Occasionally (configurable sample rate) a locally red branch can be sent the regular way to see whether GitHub agrees, to catch false reds. Off by default, since it costs a run.

### Savings report

`git land report [--since <date>]`:

- branches processed; green, red, unknown shares
- batches sent, average size, which trigger closed them
- GitHub runs avoided: branches that would each have started a run, minus the runs actually started
- estimated runner minutes and cost saved, using the measured duration of the repo's own GitHub runs and a configured price per minute
- local compute time spent
- reds caught locally (each one a failed paid run that never happened)
- unknown rate per job, skip list size, drift events

Output as text and `--json`.

## Out of scope

Making `act` behave more like GitHub. Dashboards.

## Steps

1. Runner loop: pickup, check, trigger, handoff, recovery.
2. Service install and logging.
3. Skip list: recording, preflight integration, expiry, commands.
4. Drift: comparison, storage, demotion to unknown.
5. Report.

## Testing

With the stand-ins for `act` and `gh`, throwaway repos and a controllable clock:

- Commit on a watched branch → batch PR opened, no command typed.
- Time trigger fires with no activity.
- Kill and restart the runner at each stage; no entry lost, no duplicate PR.
- Job unknown twice → third branch skips it in preflight; workflow change → tried again.
- Two drift events → job treated as unknown afterwards.
- Report numbers match a scripted history.

## Done when

- A commit on an agent branch ends up in a merged batch on `develop`, or as a regular PR, or held as red, with no manual step.
- Repeated unknown jobs stop costing local time.
- Drift is visible and acted on.
- `git land report` answers "what did this save".
