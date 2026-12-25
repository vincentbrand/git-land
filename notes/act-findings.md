# act findings (spike for plan 02)

What real `act` does, recorded on 2026-12-24. Everything here was observed, not read from documentation. Where the evidence is thin it says so.

## Setup

- `act version 0.2.89`, Docker 29.10.2 (Docker Desktop), macOS on Apple silicon, 18 cores.
- Runner image: `node:22-trixie-slim` mapped with `-P ubuntu-latest=…` (already on the machine, small, has Node for JavaScript actions, has no `git`). `postgres:16-alpine` for services, `alpine/helm:4.3.2` for the two cases that need `git` in the job. `catthehacker/ubuntu:act-latest` was not used.
- There is no `~/.actrc` and no `~/Library/Application Support/act/actrc` on this machine. Nothing was created or changed there.
- Event: `pull_request`. Throwaway repos without a remote; nothing was pushed.
- Reproduce: `SPIKE_SCRATCH=<tmp dir> spike/run-all.sh` re-records every fixture (about 4 minutes, needs network for three actions), `spike/expected.py` rewrites the `expected.json` files, `spike/classify.py` applies the rule table below to every fixture and compares (82 run fixtures, 0 mismatches).
- Fixtures: `tests/fixtures/act/<scenario>/` with `stdout`, `stderr`, `exit_code`, `argv` (one argument per line), `env` (only when the run had overrides or was killed), `duration_seconds`, `workflow/`, `expected.json`. Output is unedited except four substitutions: the repo path → `/WORKDIR`, the scratch root → `/SCRATCH`, the home directory → `/HOME`, the host's LAN address → `HOSTIP`.

## What act prints

With `--json`:

- **stdout**: one JSON object per line, only job output. Every line has `dryrun`, `job`, `jobID`, `level`, `matrix`, `msg`, `time`.
- **stderr**: `act`'s own messages. A mix of JSON lines without `job` (`{"level":"info","msg":"Using docker host …"}`, `{"level":"fatal",…}`), one non-JSON line (`level=warning msg= ⚠ You are using Apple M-series chip …`), and at the end, on failure, one plain line `Error: …`.

Fields that matter:

| Field | Meaning |
|---|---|
| `jobID` | the job's key in the workflow file. Not unique across workflow files. |
| `job` | `<workflow name>/<job name>`, **padded with trailing spaces**, with `-<n>` appended for matrix legs. For a reusable workflow: `<caller job name>/<callee workflow name>/<callee job name>`. Job names can contain spaces and unexpanded expressions. Trim it; do not split it on `/`. |
| `matrix` | `{}` or the leg's values, e.g. `{"version":20}` |
| `stage` + `stepID` | present on lines of the workflow's own steps: `stage` is `Pre`, `Main` or `Post`; `stepID` is `["<index or step id>"]` |
| `stepid` (lower case) | present on `act`'s own bookkeeping steps: `["--setup-job"]`, `["--complete-job"]` |
| `stepResult` | `success` or `failure`, on the line that ends a step. Skipped steps print nothing. |
| `jobResult` | `success` or `failure`, on the last line of a job: `🏁  Job succeeded` / `🏁  Job failed`. With `-v` also `skipped` (level `debug`). |
| `raw_output: true` | a line the step itself printed |
| `dryrun` | `true` on every line of a `-n` run |

## Cases

`Fixture` is the directory under `tests/fixtures/act/`. "Rule" is the resulting classification.

| Case | How act reports it | Exit | Rule |
|---|---|---|---|
| Job passes (`pass`) | all `stepResult: success`, `jobResult: success` | 0 | green |
| Test step fails (`test-fails`) | `stepResult: failure` with `stage: Main`, then `level: error` `exitcode '1': failure`, `jobResult: failure`; stderr `Error: Job 'test' failed` | 1 | red, step-failed |
| Unset secret, step then fails (`secret-missing-fails`) | identical to a test failure | 1 | **output says red**. Preflight must make it unknown, missing-secret. |
| Unset secret, used silently (`secret-missing-silent`) | secret and `vars.*` are empty strings, job passes | 0 | **output says green**. Preflight must make it unknown, missing-secret. |
| `runs-on: macos-latest` / `windows-latest` (`runs-on-macos`, `runs-on-windows`) | one info line `🚧  Skipping unsupported platform -- Try running with `-P macos-latest=...``. No `jobResult`. | **0** | unknown, unsupported-runner |
| `runs-on` label not in the `-P` map (`runs-on-unmapped`) | `ubuntu-22.04`: act used a built-in default image (`node:16-bullseye-slim`, pulled without asking) and the job passed. `[self-hosted, linux, x64]`: one skip line per label. | 0 | preflight: unknown, unsupported-runner |
| Service container (`service-container`) | works, both for a job on the runner (service on `localhost:<mapped port>`) and for a job with `container:` (service by name) | 0 | green |
| Service image cannot be pulled (`service-image-missing`) | `Set up job` fails, `jobResult: failure` | 1 | unknown, infra-image-pull-failed |
| OIDC, `permissions: id-token: write` (`oidc`) | accepted. `ACTIONS_ID_TOKEN_REQUEST_URL` is empty. A step that needs it fails like a test; a step that does not check passes. | 1 / 0 | preflight: unknown, oidc |
| `concurrency:` (`concurrency`) | accepted and ignored | 0 | green |
| `actions/cache@v4` (`cache-miss`, `cache-hit`, `cache-no-server`) | works; act runs its own cache server on a random port. Second run restores. With `--no-cache-server` the action warns and the job still passes. | 0 | green |
| `upload-artifact@v4` / `download-artifact@v4` (`artifacts`, `artifacts-no-server`) | only with `--artifact-server-path`. Without it the upload step fails as a `Main` step: `Unable to get the ACTIONS_RUNTIME_TOKEN env variable`. | 0 / 1 | green / unknown, act-limitation |
| Matrix, all legs pass (`matrix-pass`) | one `jobResult: success` per leg | 0 | green |
| Matrix, one leg fails (`matrix-one-fails`, `matrix-fail-fast-false`) | **every leg prints `jobResult: failure`**, also legs whose steps all succeeded. Only the failing leg has a failed step. Other legs are not cancelled. | 1 | red (the job), failed step from the failing leg |
| Local reusable workflow (`reusable-pass`, `reusable-fails`) | inner jobs appear as `call/Reusable/inner` with `jobID: inner`. The calling job `call` never gets a `jobResult`. | 0 / 1 | caller is green only if every job of the called file has `jobResult: success` |
| Job skipped by `if:` (`if-skipped`, `if-skipped-no-event`) | **no output at all** | 0 | unknown, skipped-by-condition |
| `needs` an upstream job that failed (`needs-upstream-fails`) | downstream jobs print **nothing**. A job with `if: always()` runs. Unrelated jobs run. | 1 | upstream red; downstream unknown, upstream-not-green |
| `needs` a job that was skipped (`needs-skipped`) | downstream prints nothing, whether the upstream was skipped for its runner or by `if:` | **0** | unknown, upstream-not-green |
| Several jobs, mixed outcomes (`mixed`) | each job that ran has its own `jobResult` line, lines interleaved. stderr names **one** failed job, by job name, and which one varies between runs. | 1 | per job |
| Step with `continue-on-error` fails (`continue-on-error`) | info line `Failed but continue next step`, then `stepResult: failure`, no `exitcode` line, `jobResult: success` | 0 for that job | green |
| Job with `continue-on-error` fails | `jobResult: failure`, exit 1 | 1 | red |
| Docker not reachable (`docker-down`) | `Set up job` fails: `failed to connect to the docker API at …`, `jobResult: failure` | 1 | unknown, infra-docker-unavailable |
| Image cannot be pulled (`image-pull-fails-dns`, `image-pull-fails-notfound`) | `Set up job` fails: `failed to resolve reference …` or `pull access denied …` | 1 | unknown, infra-image-pull-failed |
| Action cannot be downloaded (`action-not-downloadable`) | `level: error` lines with `stage: Pre` (`Unable to clone …`), no `stepResult`, `jobResult: failure` | 1 | unknown, action-download-failed |
| Job hangs, act gets SIGTERM (`hang-sigterm`) | act reports the running step as **failed** (`stepResult: failure`, `stage: Main`), error `context canceled`, `jobResult: failure`, stderr `Error: context canceled`. Container removed. | 1 | unknown, timeout. Looks red unless handled. |
| Job hangs, act gets SIGKILL (`hang-sigkill`) | output stops mid-job. **Container keeps running.** | 137 | unknown, timeout |
| Step `timeout-minutes` (`step-timeout`) | honoured: step fails with `context deadline exceeded` | 1 | unknown, step-timeout |
| Job `timeout-minutes` (`step-timeout`, job `job-timeout`) | **ignored**: a job limited to 1 minute ran 80 s and passed | 0 | green locally; GitHub would cancel |
| Invalid YAML (`invalid-yaml`, `invalid-one-of-two`) | empty stdout, stderr `Error: workflow is not valid. '<file>': …`. One broken file stops every workflow. | 1 | all jobs unknown, workflow-invalid |
| Valid YAML, invalid workflow (`invalid-schema`, `invalid-schema-secrets-in-if`) | same, with `Actions YAML Schema Validation Error detected` | 1 | all jobs unknown, workflow-invalid |
| No workflow listens to the event (`no-event-match`) | empty stdout, stderr `Error: Could not find any stages to run. …` | 1 | unknown, no-jobs-for-event |
| `on.pull_request` with `branches`, `paths`, `types` filters (`on-filters`) | filters are ignored; the job runs | 0 | green (GitHub might not run it) |
| No `-P` and no actrc (`no-actrc-no-platform`) | act asks an interactive question on stdout, reads EOF, stderr `{"level":"fatal","msg":"EOF"}` | 1 | unknown, act-fatal |
| Dry run `-n` (`dryrun-mixed`) | **every job prints `jobResult: success`**, including the ones that fail for real. Every line has `"dryrun": true`. | 0 | unknown, dry-run |
| Two workflow files, same `name:` and same job id (`same-workflow-name-two-files`) | identical `job` and `jobID` for both; they fight over one container name; one fails in `Set up job` with `Conflict. The container name … is already in use` | 1 | preflight: unknown, ambiguous-job |
| Two act runs at once, same workflow and job name (`collide-first`, `collide-second`) | the later run removes the earlier run's container. Earlier run: `Main` step fails with `exitcode '137'`. Later run: passes, with nothing unusual in its output. | 1 / 0 | see "Parallel runs" |

## Answers to the design questions

### Is `--json` enough to classify per job?

Yes, with two conditions.

1. **The classifier needs the list of expected jobs from the workflow files.** A job that did not run (skipped by `if:`, upstream not green, filtered) leaves no line. Absence can only be noticed against a list.
2. **Jobs are identified by workflow plus `jobID`**, not by `jobID` alone and not by parsing `job`. Match a line to a job when `jobID` equals the job's id and `job.trim()` starts with `<workflow name>/` (the workflow's `name:`, or its file name when it has none). Legs of a matrix are told apart by `matrix`.

Markers:

- Job success: a line with `jobResult: "success"` and `dryrun: false`.
- Job failure: `jobResult: "failure"`. It does not say why.
- Step of the workflow failed: `stepResult: "failure"` and `stage: "Main"`, not preceded by `msg == "Failed but continue next step"` for the same `stepID`.
- Infrastructure failed before the job's steps: `stepResult: "failure"` with `stepid: ["--setup-job"]`, or `level: "error"` lines with `stage: "Pre"`.
- Unsupported runner: `msg` contains `Skipping unsupported platform`. Level `info`, no `jobResult`, exit code 0. This is distinguishable from success only because the success line is missing. Anything that treats "exit 0 and no failure line" as green reads it as green.
- Skipped by `if:` or because of `needs`: no line. With `-v` there is a `debug` line `Skipping job '<id>' due to '<expression>'` carrying `jobResult: "skipped"`; the expression is `success()` when the cause is an upstream job.

### Exit code

Only 0 and 1 were seen (137 when the spike killed act itself). 1 means at least one job failed or act could not start. It says nothing per job. **0 does not mean green**: unsupported runner, skipped jobs, dry run and silently missing secrets all exit 0. 1 does not mean red: Docker down, pull failures, invalid YAML, port conflicts and cancellation all exit 1.

### One invocation or one per job?

**One invocation for all jobs.** Evidence:

- In one invocation every job that ran has its own `jobResult` line, and a failing job does not stop unrelated jobs (`mixed`: 8 jobs, 2 fail, the other runnable ones complete; 1.9 s).
- `-j X` runs X **and every job X needs**, again, each time (`mixed-j-after-lint` runs `lint` too). With an upstream failure, `-j b` prints only the failure of `a` (`needs-j-b`, `needs-j-c`), so the output for `b` is the output for `a`.
- `-j X` for a job skipped by `if:` gives exit 0 and empty stdout (`mixed-j-skipped`).
- `-j` ignores the event filter: `act pull_request -j publish` ran a job from a workflow that only listens to `push` (`multi-workflow-j-publish`), and `-j inner` ran a job from a `workflow_call`-only file (`reusable-j-inner`).
- `-j build` with the id in two workflows runs both (`multi-workflow-j-build`).

`-j` stays useful for re-running one job by hand. The engine should not use it. `--matrix k:v` runs a subset of legs and reports the job green (`matrix-leg`); the engine should not use it either.

### Listing jobs without running

- `act pull_request --list`: a fixed-width text table (Stage, Job ID, Job name, Workflow name, Workflow file, Events). `--json` does not change it. Needs no Docker and no `-P` (`list-docker-down`). Row order varies between runs. Job names contain spaces and unexpanded expressions (`Test (${{ matrix.version }})`). Matrix legs and the jobs inside reusable workflows are not listed. Exit 1 with the validation error when a workflow is invalid. 0.5 s.
- `act --validate`: silent, exit 0 or the same error. 
- `act -n` (dry run): do not use for anything; see the table.

Usable as a cross-check (does act accept the workflows, which jobs does it plan for the event), not as the source for preflight. Preflight needs `runs-on`, `needs`, `if`, `secrets.*` and `permissions`, which the table does not show. Parse the YAML.

### Parallel runs

act names the job container, its two volumes and the service network `act-<workflow name>-<job name>[-<leg>]-<hash>`, where the hash depends on the same names only. **The repository path is not part of it. There is no flag to add a prefix** (checked against `act --help`).

Observed (`collide-first`, `collide-second`): two repos, same workflow and job name, started 2 s apart. The second run removed the first run's container. The first run reported a `Main` step failure with `exitcode '137'`, which reads as red. The second run passed with clean output. The workspace volume has the same name in both runs, so a job can also see another branch's files; that was not demonstrated, but nothing prevents it. During the spike another process on this machine was running act with a workflow also named `CI`, and it replaced one of the spike's leftover containers. The collision is machine-wide, not per repository.

Other shared resources:

- `--artifact-server-port` is fixed (default 34567). A second run with the artifact server dies at once: `{"level":"fatal","msg":"listen tcp …: bind: address already in use"}`, exit 1 (`artifact-port-collision-second`). Port `0` does not work (`artifact-port-zero`). Each concurrent run needs its own port.
- Services that publish a fixed host port (`ports: ["5432:5432"]`) bind it on the host. Two runs of that job at once cannot both bind it. Not tested, follows from Docker.
- The cache server takes a random port by default and did not collide.

What works: giving each run a different workflow `name:`. Two repos whose workflows are named `CollideSpike land-A` and `CollideSpike land-B` ran side by side without touching each other (`collide-renamed-*`). The same worked with `-W <copy of the workflow dir with the name changed>`. Limits of that test: one trivial job, two runs. Containers of a reusable workflow are named after the calling job and the called workflow (`act-call-Reusable-inner-…`), not after the calling workflow, so the called file's `name:` would have to change too; not tested. Changing `name:` changes `github.workflow` inside the job.

Recommendation: start with **one act invocation at a time per machine** (a lock outside the repo, since other repos collide too) and let act run the jobs of that invocation in parallel (`--concurrent-jobs`, default = number of CPUs). Treat parallel branches as a later step that needs unique workflow names plus unique artifact ports, and a decision on fixed service ports.

### Working directory, worktrees

- act does not bind the directory. At the `actions/checkout` step it **copies the working tree as it is on disk** into a Docker volume: committed files, uncommitted modifications and untracked files, without files matched by `.gitignore` (`context-worktree-detached`). `--use-gitignore=false` copies ignored files too. `actions/checkout` itself is not executed. Without a checkout step the job's directory is empty.
- `--bind` mounts the directory instead: the job sees ignored files and writes into the real tree (`context-worktree-bind`). Not suitable for a scratch tree that must match the commit.
- **Detached linked worktree** (`git worktree add --detach`): act runs normally, `github.sha` is the worktree's HEAD. But `.git` in a linked worktree is a file pointing to a host path, and that path does not exist in the container. `git` inside the job fails: `fatal: not a git repository: (null)`, exit 128, reported as a failed `Main` step (`git-in-detached-worktree`). In a normal checkout the same job passes (`git-in-main-checkout`). Any workflow that calls `git` gets a false red in a linked worktree. A scratch **clone** has a real `.git` directory and avoids this; that was not run in the spike, only the normal checkout was.
- act reads `.secrets`, `.env`, `.vars` and `.input` from the working directory by default (visible with `-v`).

### The `pull_request` event without a payload

Runs, with broken context: `github.ref` is `refs/pull/%!f(<nil>)/merge`, `github.base_ref`, `github.head_ref` and `github.event.pull_request.*` are empty, `github.repository` is `nektos/act` when the repo has no `origin` (`context-no-event`). A job with `if: github.base_ref == 'develop'` is silently skipped (`if-skipped-no-event`).

With `-e event.json` containing `pull_request.number`, `pull_request.base.ref`, `pull_request.head.ref`, `pull_request.draft`: `github.ref` is `refs/pull/1/merge`, `base_ref` and `head_ref` are set, the job runs (`context-with-event`, `if-skipped`). `github.sha` is always the local HEAD, not what the payload says. The tool should always write a payload with the target branch as base.

### GITHUB_TOKEN

**act passes the user's real GitHub token into every job.** With no `-s GITHUB_TOKEN`, `secrets.GITHUB_TOKEN` and `github.token` were 40 characters long and had the same SHA-256 prefix as the output of `gh auth token` on this machine (check: `spike/cases/token`). It is the token of the logged-in `gh` user, with that user's rights. A workflow step that pushes, merges or publishes with it would do so for real. `-s GITHUB_TOKEN=` makes both empty (verified). Steps that call the GitHub API then fail, as ordinary step failures.

### Flags

| Flag | Finding |
|---|---|
| `--json` | required for classification |
| `-P <label>=<image>` | required: without it and without an actrc act prompts and dies. Unlisted `ubuntu-*` labels fall back to act's built-in image. |
| `--rm` | without it the container of every **failed** job keeps running; the spike left more than ten behind before using it |
| `--pull=false` | no registry round trip when the image is present; still pulls when it is missing |
| `--action-offline-mode` | uses already downloaded actions without contacting GitHub; downloads when missing. The first run that had to download `actions/cache` took about 70 s, later runs 3 s. A moved tag (`@v4`) is then not picked up. |
| `-e <file>` | needed, see above |
| `-s GITHUB_TOKEN=` | see above |
| `--artifact-server-path` + `--artifact-server-port` | needed for artifact actions; the port must be unique per concurrent run |
| `--action-cache-path`, `--cache-server-path` | default to `~/.cache/act` and `~/.cache/actcache`, shared with the user's own act runs |
| `--secret-file`, `--var-file` | default to `.secrets` and `.vars` in the working directory |
| `--no-skip-checkout` | would run the real `actions/checkout` (network, token). Do not use. |
| `--bind` | see above. Do not use. |
| `-v` | six times the output (117 kB for `mixed`); gives the explicit `jobResult: skipped` lines. Not needed. Whether it prints secret values was not checked. |
| `--container-architecture linux/amd64` | not tested. act warns about it on Apple silicon on every run (stderr, non-JSON). |
| `--container-daemon-socket -` | not tested. By default the host's Docker socket is mounted into every job container. |

`act --version` prints exactly `act version 0.2.89` on stdout, exit 0.

act also contacts the network on its own: a version check and a "notices" request, and it pulls its default images without asking.

### Timing

Trivial job: 0.6 to 0.9 s wall time for the whole invocation. Eight jobs in one invocation: 1.9 s. Four matrix legs: 0.8 s. Two jobs with a Postgres service: 3.7 s. `--list`: 0.5 s. The overhead per job is under a second with a local image and act runs jobs of one stage in parallel, so the limit on concurrency is what the workflows themselves need (CPU, memory), not act. Measured with a 350 MB image and `echo` steps; real images and real builds were not measured.

## (a) Rule table for the classifier

Inputs: act's stdout, stderr and exit status; whether the engine killed act; the expected jobs from the workflow files (file, workflow name, job id, `needs`, `if`, `uses`). The same rules as data are in `spike/classifier-rules.json`; `spike/classify.py` is a reference implementation checked against all fixtures.

**Unknown is the default.** A job is green or red only through rules J3 and J4.

Run rules, first match wins. A match makes every expected job unknown with that reason, except that under R1 jobs with a complete `jobResult: success` stay green.

| # | Condition | Reason |
|---|---|---|
| R1 | the engine killed act (timeout) | timeout |
| R2 | any stdout line has `dryrun: true` | dry-run |
| R3 | stderr has a JSON line with `"level":"fatal"` | act-fatal |
| R4 | stderr contains `Error: workflow is not valid.` | workflow-invalid |
| R5 | stderr contains `Error: Could not find any stages to run` | no-jobs-for-event |
| R6 | any stdout line is not a JSON object | unrecognised-output |
| R7 | act ended by a signal the engine did not send | act-crashed |

Job rules, per expected job, over the lines matched to it (grouped into legs by `matrix`), first match wins:

| # | Condition | Verdict | Reason |
|---|---|---|---|
| J1 | another expected job has the same workflow name and job id | unknown | ambiguous-job |
| J2 | the job has no `jobResult` line in any leg (usually no line at all) | unknown | upstream-not-green if a job it `needs` is not green; else skipped-by-condition if it has `if:`; else no-result |
| J3 | some leg has `jobResult: failure` and a failed workflow step (below), and no demotion pattern matches that step's lines | **red** | step-failed, with the step name |
| J4 | every leg has exactly one `jobResult`, all `success`, and no leg has a skip line | **green** | passed |
| J5 | a leg has a line containing `Skipping unsupported platform` | unknown | unsupported-runner |
| J6 | failed workflow step, and a demotion pattern matches | unknown | the pattern's reason |
| J7 | `stepResult: failure` with `stepid: ["--setup-job"]` | unknown | by setup pattern |
| J8 | `level: error` line with `stage: "Pre"` | unknown | action-download-failed |
| J9 | `jobResult: skipped` (only with `-v`) | unknown | upstream-not-green if `msg` contains `due to 'success()'`, else skipped-by-condition |
| J10 | anything else, including a `jobResult` value other than these three | unknown | unrecognised-output |

J3 is listed before J4 and J5 on purpose: with a matrix, red wins over a skipped leg or a leg without a result. A matrix job with some legs `success` and one leg without `jobResult` falls through to J10 (reason no-result in the reference implementation).

"Failed workflow step" = a line with `stepResult: "failure"` and `stage: "Main"` whose `stepID` has no earlier line with `msg == "Failed but continue next step"`.

A reusable-workflow caller (`uses: ./.github/workflows/x.yml`) is classified from the jobs of the called file, matched by the prefix `<caller job name>/<called workflow name>/`: red if any is red, green only if all are green. `uses:` pointing to another repository: unknown, reusable-remote (not tested).

Demotion patterns (substring in any line of the failing step) turn a would-be red into unknown:

| Pattern | Reason | Seen in |
|---|---|---|
| `Unable to get the ACTIONS_RUNTIME_TOKEN env variable` | act-limitation | `artifacts-no-server` |
| `Failed to CreateArtifact` | act-limitation | `artifact-port-zero` |
| `fatal: not a git repository` | act-limitation | `git-in-detached-worktree` |
| `exitcode '137'` | container-killed | `collide-first` |
| `context deadline exceeded` | step-timeout | `step-timeout` |
| `context canceled` | cancelled | `hang-sigterm` |

Setup patterns (substring in the job's `level: error` lines):

| Pattern | Reason |
|---|---|
| `failed to connect to the docker API`, `Cannot connect to the Docker daemon` | infra-docker-unavailable |
| `pull access denied`, `failed to resolve reference`, `manifest unknown` | infra-image-pull-failed |
| `Conflict. The container name` | infra-container-conflict |
| anything else | infra-setup-failed |

Only the first and second pull patterns and the first Docker pattern were seen; the others are guesses from Docker's usual messages. "Disk full" was not provoked.

Overall: any red → red; else any unknown, a run rule, or no expected job at all → unknown; else green.

Step-timeout is classed as unknown, not red: the step may be slower here than on GitHub. That is a choice, not an observation.

## (b) Recommended invocation

One invocation per check, all jobs, run in the scratch checkout, stdin closed, in its own process group:

```
act pull_request
    --json
    --rm
    --pull=false
    --action-offline-mode
    -P <label>=<image>                 (one per configured label; at least one is mandatory)
    -s GITHUB_TOKEN=                   (unless the repo config explicitly opts in to a token)
    -e <state>/events/<check id>.json  (generated; base.ref = target branch)
    --action-cache-path <state>/act/actions
    --cache-server-path <state>/act/cache
    --artifact-server-path <state>/act/artifacts/<check id>
    --artifact-server-port <port not used by another running check>
```

Plus `-s NAME` / `--secret-file` and `--var-file` for secrets and variables the machine has. All fixtures were recorded with this argv (image `node:22-trixie-slim`, port 34731) unless their `argv` file shows otherwise.

Around the invocation:

- Timeout: send SIGTERM to the process group; act then removes its containers (seen with `--rm`). If it has not exited after a grace period, SIGKILL, then remove the leftover containers. They can be found by their workspace mount: act mounts the workspace volume at the host path of the working directory (`spike/cleanup.sh` does this).
- Never classify a run the engine killed by its output: R1.
- Not `-j`, not `--matrix`, not `-n`, not `-v`, not `--bind`, not `--no-skip-checkout`.

## (c) Preflight rules, from the workflow YAML alone

Each marks a job unknown without running it. None can produce green.

| Rule | Reason | Why the output cannot be trusted |
|---|---|---|
| `runs-on` (each label, also in a list) is not a label the config maps to an image | unsupported-runner | act skips with exit 0, or silently substitutes its own image for unlisted `ubuntu-*` labels |
| the job (its `env`, `with`, steps, or workflow-level `env`) references `secrets.X` or `vars.X` that the machine does not provide. `secrets.GITHUB_TOKEN` and `github.token` count when the token is blanked. | missing-secret | empty string; the job passes or fails like a test |
| `permissions` (workflow or job) grants `id-token` | oidc | no token endpoint; same two outcomes |
| two planned jobs share workflow name and job id | ambiguous-job | identical `job`/`jobID`, shared container name |
| the job `uses:` a workflow in another repository | reusable-remote | not tested |
| the job `uses:` a local workflow file | apply all rules to the jobs of that file; any hit marks the caller | |
| the job is on the skip list (plan 06) | stored reason | |

Preflight also has to produce, for the classifier: the planned jobs for the event (workflows whose `on` includes `pull_request`), each with file, workflow name (`name:` or file name), id, `needs`, whether it has `if:`, and the called file for local reusable workflows. If no job is planned: unknown, no-jobs-for-event, without running.

Things preflight can see but that do not make a job unknown, worth showing in the report: job-level `timeout-minutes` (ignored by act), `on.pull_request` filters `branches`/`paths`/`types` (ignored by act: the job runs here although GitHub might not run it), services with fixed host ports (cannot run twice at once), `concurrency` (ignored).

`runs-on: ${{ matrix.os }}` cannot be resolved without expanding the matrix. Let it run; a skipped leg is caught by J5. In one early run a matrix leg with a valid label failed in `Set up job` with `invalid reference format` and an empty image name; it did not happen again in four later runs of the same workflow. Cause unknown; it classifies as unknown, infra-setup-failed.

## (d) Where the plan's assumptions were wrong

1. **"Whether the exit code distinguishes it."** It does not. It is 0 or 1, and 0 includes skipped and unsupported jobs.
2. **A missing secret is not an event act reports.** The plan lists it as a source of unknown from a run. It is invisible in the output and can come out green or red. Only preflight can produce this unknown.
3. **An unsupported runner is not a failure.** One info line, exit 0.
4. **"Job skipped by act although GitHub would run it" leaves no trace** in the default output. It is detected by absence, which needs the job list from the YAML.
5. **"Service or feature act does not support" does not match what happened.** Services, cache and (with a flag) artifacts work. OIDC and job-level `timeout-minutes` are silently not provided. `concurrency` and `on` filters are silently ignored. None of these is announced.
6. **Timeout.** act converts SIGTERM into a failed step and a failed job. Classifying the output of a killed run gives red.
7. **"Red: a step of the workflow ran and failed" needs four exclusions**: `continue-on-error` steps, steps killed by cancellation, failures in `Set up job`/`Pre`, and known act limitations that surface as step failures (artifact token, `git` in a linked worktree, container killed by a colliding run).
8. **`jobResult` is per job id, not per matrix leg.** One failing leg marks every leg failed.
9. **Plan 03, "its own container names so parallel act runs do not collide".** act offers no such control. Names depend on workflow and job name only, across all repositories on the machine.
10. **Plan 03, `git worktree add --detach`.** Works for act, breaks `git` inside jobs. A scratch clone avoids it (not run in the spike).
11. **Result cache key (commit, workflow hash, act version) is too small.** The verdict also depends on the image map, the set of provided secrets and variables, the event payload (base branch) and the flags above.
12. **act cannot run unattended out of the box here.** Without `-P` it prompts. It also hands the user's `gh` token to every job unless told not to.
13. **Per-job invocation (`-j`) is not a way to get cleaner per-job results.** It re-runs dependencies, ignores the event filter and returns empty success for skipped jobs.
14. **The dry run is not a preflight.** It reports success for everything.
15. **`act --list` is not machine output.** Text table, unstable order, no JSON.

A consequence for open question 1 of the overview: any workflow with a job that is conditional on the event (`if: github.event_name == 'push'`, a deploy job) makes every branch unknown under the current rules, because that job is skipped here and unknown is contagious. With a payload file the skip is probably what GitHub would do too. Whether such a job should count as "not applicable" instead of unknown is a product decision the spike cannot make.

## Every way a job could be read as green by mistake

1. Trusting exit code 0: unsupported runner, job skipped by `if:`, job whose upstream was skipped, dry run (`runs-on-macos`, `mixed-j-skipped`, `needs-skipped`, `dryrun-mixed`).
2. Treating "no failure line for this job" as success: skipped and never-started jobs have no lines at all.
3. Counting a `jobResult: success` line with `dryrun: true`.
4. A missing secret or variable that the job tolerates (`secret-missing-silent`), or OIDC that the job does not check (`oidc`, job `oidc-silent`).
5. An unlisted `ubuntu-*` label run on act's substitute image (`runs-on-unmapped`).
6. Matching by `jobID` alone when two workflows have the same job id: one job's success is credited to the other (`multi-workflow`).
7. A matrix job where one leg was skipped for its runner and the others passed (`runs-on-unmapped`, job `expr`).
8. A reusable-workflow caller judged by the inner jobs that printed something, when another inner job was skipped (`reusable-fails`, `inner-mac`).
9. `-j <job>`: empty output with exit 0 for a skipped job; and a job run that the event would not trigger.
10. `--matrix`: a subset of legs reported as the job.
11. A job that exceeds its job-level `timeout-minutes` passes locally (`step-timeout`, job `job-timeout`).
12. Two act runs sharing container and volume names: the surviving run reports green and may have used the other run's workspace (`collide-second`). Not detectable from output; must be prevented.
13. A stale leftover container or volume from a killed run with the same names. act removed the old container before starting in what was seen, so no wrong result was observed; the volumes were not examined.
14. Uncommitted or untracked files in the directory act runs in: they are copied into the job. The scratch checkout must be exactly the commit.
15. Steps skipped by a step-level `if:` leave no trace; a job whose only real step was skipped is `success` (`if-skipped`, job `runs`). GitHub reports the same, so this is a false green only when the condition evaluates differently here, for example for lack of a payload.

False reds found on the way, each a branch held back for nothing: missing secret, OIDC, artifact server off, `git` in a linked worktree, colliding parallel run, killed-by-timeout, blanked `GITHUB_TOKEN`, `on` filters ignored.

## Not tested, or thin

- Only act 0.2.89 on macOS/arm64 with Docker Desktop. Linux hosts (host networking, file ownership) and other act versions were not tried. Messages are matched as substrings and can change between versions.
- Only a slim Node image and `echo`/`sleep`/`node` steps. No real build, no large repository (act copies the whole tree, `.git` included, into each job).
- Disk full, out-of-memory kills, Docker dying mid-run, network loss mid-run.
- Reusable workflows from another repository, composite actions, `docker://` actions, `pull_request_target`, `workflow_run`.
- Unique workflow names as isolation: two runs of one trivial job. Not with services, reusable workflows, or more runs.
- Fixed service ports across parallel runs; concurrent use of one action cache or cache-server directory.
- A scratch clone instead of a linked worktree.
- Whether `-v` prints secret values.
- `--container-architecture`, `--container-daemon-socket -`.
- Job-level `timeout-minutes` and step-level `timeout-minutes`: one run each.
- The `invalid reference format` failure seen once and not reproduced.
- The GitHub token finding rests on equal length and equal hash prefix with `gh auth token`, and on `-s GITHUB_TOKEN=` emptying it. How act obtains it was not traced.
