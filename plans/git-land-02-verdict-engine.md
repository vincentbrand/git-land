# git land — 02 Verdict engine

## Goal

One command, `git land check <branch>`, that runs `act` on a single branch and answers green, red or unknown for every job, and one overall verdict for the branch. Just that. The queue and the batch come later.

## Depends on

01.

## Step 0: the spike (half a day)

The rules below are written from `act`'s documentation, not from observed output. Before any engine code, record how `act` really behaves.

Run `act` by hand against a few small workflows and capture stdout, stderr and exit code for each case:

- a job that passes
- a job where a test fails
- a job that references a secret that is not set
- a job with `runs-on` for macOS or Windows
- a job with a service container
- a job that uses OIDC, `concurrency`, caching, artifacts, a matrix, a reusable workflow
- Docker not running, image cannot be pulled
- a job that hangs until the timeout

For each case note: how `act` reports it, whether the exit code distinguishes it, whether the machine-readable output is enough to classify per job, and what it prints when it skips a job.

Deliverables:

- A short findings note that corrects the rules in this plan.
- The captured outputs saved as fixtures. They become the scripts for the stand-in.

`act`'s own list of unsupported functionality is not fully in step with its releases, so the spike decides, not the docs.

## Verdicts

Per job:

| Verdict | Rule |
|---|---|
| Green | The job ran to the end and every step succeeded |
| Red | A step of the project's own workflow ran and failed |
| Unknown | Anything else |

Per branch: any red job → red. Otherwise any unknown job → unknown. Otherwise green.

Unknown is the default. A job only becomes green or red when the evidence is clear. Expected sources of unknown:

- runner type `act` cannot provide
- secret or variable the workflow needs and the machine does not have
- service or feature `act` does not support or could not start
- job skipped by `act` although GitHub would run it
- infrastructure failure: Docker down, image pull failed, disk full
- timeout
- output that the classifier does not recognise

Each unknown carries a reason. No fixing, no pretending: the tool reports the reason and moves on.

## Scope

### Preflight

Before spending Docker time, read the workflow files and mark jobs that cannot be judged locally (unsupported runner, missing secrets, jobs on the skip list from plan 06). Those are unknown without running. If every remaining job is runnable, run them.

Preflight only ever produces unknown. It never produces green.

### Runner

- Invoke the configured `act` binary with the configured event for the branch's commit.
- Capture full output to `logs/`.
- Enforce `timeout_minutes`.
- Jobs run through `act` as one invocation or per job, whichever the spike shows gives reliable per-job results.

### Classifier

- Turn output and exit code into a per-job verdict with a reason.
- Rules are data-driven where possible, so new findings are a rule change, not a rewrite.

### Result

- Stored against the commit SHA plus a hash of the workflow files and the `act` version. Same inputs → cached verdict, no rerun.
- `git land check` prints a table of jobs with verdict and reason, and the branch verdict. Exit code 0 green, 1 red, 2 unknown.
- `--json` for the other components.

### The stand-in for act

A small script that takes the same arguments as `act`, looks up a scenario and replays recorded output with the recorded exit code. Tests set `act.binary` to it. This is what keeps plans 02 to 06 testable without Docker and without a demo project.

## Out of scope

Queueing, isolation of worktrees (the check runs in the current checkout for now), batching, remembering unknown jobs across runs.

## Steps

1. Spike and findings note.
2. Stand-in plus fixtures from the spike.
3. Workflow reader and preflight.
4. Runner with timeout and log capture.
5. Classifier.
6. Result store and cache.
7. `git land check` output and exit codes.

## Testing

- One stand-in scenario per row of the spike list, asserting job verdict and reason.
- Property: an unrecognised output is never green.
- Cache: second check of the same commit does not invoke the binary.

## Reality check (optional)

After this plan `git land check` can be pointed at an existing repo. It is read-only: it reports verdicts and changes nothing. Useful to learn early how many jobs come back unknown.

## Done when

- `git land check` gives a correct, explained verdict for every recorded scenario.
- The findings note exists and the rules in this plan match it.
