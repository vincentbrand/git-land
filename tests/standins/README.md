# Stand-in for `act`

`tests/standins/act` is an executable Python script (Python 3.9+, standard library only) that takes the arguments real `act` takes and prints what real `act` would print, without Docker. Tests set `act.binary` to its path.

It has two sources of output:

- **Recorded scenarios**: the directories under `tests/fixtures/act/`. Replayed byte for byte (stdout, stderr, exit code). Their job names are fixed (workflow `Spike CI`, jobs `build`, `test`, …).
- **Synthetic scenarios**: a small JSON spec from which the stand-in generates output in `act`'s format, for whatever jobs a test needs.

Run `tests/standins/selftest.sh` to check it (no Docker needed). It proves, among other things, that replay is byte-identical to the fixtures and that synthetic output for the `mixed` workflow has the same jobs, labels, JSON keys, marker lines and result fields as the real recording.

## Which invocation does what

| Invocation | Behaviour | `kind` in the log |
|---|---|---|
| `act --version` | prints `act version 0.2.89`, or `act version $ACT_STANDIN_VERSION` | `version` |
| `act [event] --list` | prints `act`'s job table for the workflows in the working tree | `list` |
| `act --validate` | prints nothing, exit 0 | `validate` |
| `act [event] -n …` | a run with `"dryrun": true` on every line (synthetic scenarios only; like real `act` every job then says `success`) | `dryrun` |
| anything else | a run: pick a scenario, print it, exit with its code | `run` |

Flags are parsed like `act` parses them (`-j x`, `--job x`, `--job=x`, `--pull=false`, repeated `-P`). An unknown flag ends with `Error: unknown flag: --x` and exit 1, as real `act` does, so a typo in the tool's argv fails loudly. The working tree is the current directory, or `-C <dir>`.

## Scenario selection

First match wins:

1. **Rules file**, path in `ACT_STANDIN_RULES`. The first rule whose `when` holds for the working tree decides. If no rule matches and the file has a top-level `default`, that is used; otherwise selection continues below.
2. **`.act-scenario.json`** in the working tree: a scenario object (see below).
3. **`.act-scenario`** in the working tree: first line is a scenario name.
4. **`ACT_STANDIN_SCENARIO`**: a scenario name, or a scenario object as inline JSON (value starts with `{`).
5. Default: the recorded scenario `pass`.

Files 2 and 3 must be committed on the test branch if the tool checks the branch out into a scratch worktree.

A **scenario** is either a name or an object:

- a name of a directory in `tests/fixtures/act/` (recorded), or one of the built-ins below;
- an object with `"scenario": "<recorded name>"` plus controls (`exit_code`, `sleep_seconds`, …);
- an object with `"jobs"` and/or `"default"`: a synthetic spec;
- an object with `"raw": {"stdout": "...", "stderr": "...", "exit_code": 0}`: literal output.

Built-in names:

| Name | Meaning |
|---|---|
| `auto-pass` | every job found in the working tree's workflows succeeds |
| `auto-fail` | every job fails in its last step |
| `auto-docker-down` | every job fails in `Set up job` with the Docker-unreachable message, exit 1 |
| `auto-hang` | every job starts, prints no result, then the process sleeps for an hour |
| `garbage` | unparsable stdout, exit 0 |
| `garbage-exit-1` | unparsable stdout and stderr, exit 1 |
| `empty` | no output, exit 0 (what real `act -j <skipped job>` looks like) |

Most tests with their own throwaway workflows want `ACT_STANDIN_SCENARIO=auto-pass` as the baseline and a rules file or `.act-scenario.json` for the exceptions.

### Rules file

```json
{
  "rules": [
    {
      "when": {"all": [{"file_exists": "clash-a.txt"}, {"file_exists": "clash-b.txt"}]},
      "scenario": {"jobs": {"test": {"result": "failure", "step": "Run tests"}}}
    },
    {
      "when": {"file_contains": {"path": "src/app.txt", "text": "BROKEN"}},
      "scenario": "auto-fail",
      "per_job": {"lint": "auto-pass"}
    },
    {"scenario": "auto-pass"}
  ],
  "default": "auto-pass"
}
```

Conditions, evaluated against the working tree `act` is run in (so they see **merged** content):

| Key | Value | True when |
|---|---|---|
| `file_exists` | path or list of paths | every path exists |
| `file_absent` | path or list of paths | no path exists |
| `file_contains` | `{"path", "text"}` or a list of them | every file exists and contains its text |
| `file_not_contains` | same | no file contains its text (a missing file counts as not containing) |
| `all` | list of conditions | all hold |
| `any` | list of conditions | at least one holds |
| `not` | condition | it does not hold |

Several keys in one condition object are combined with AND. A rule without `when` always matches. An unknown key is an error (exit 1).

`per_job` maps a job id to a scenario. It applies only when the invocation has `-j <that id>`; then it replaces the rule's `scenario`.

### Synthetic spec

```json
{
  "jobs": {
    "lint": "success",
    "test": {"result": "failure", "step": "Run tests"},
    "mac": "skipped-unsupported-runner",
    "deploy": "missing-secret"
  },
  "default": "success",
  "exit_code": 1
}
```

Top-level fields:

| Field | Default | Meaning |
|---|---|---|
| `jobs` | `{}` | job id → result string or job object |
| `default` | `"success"` | result for jobs found in the workflows but not listed in `jobs` |
| `discover` | `true` | read `.github/workflows/*.yml` (or `-W`) of the working tree for job ids, job names, `needs`, step names, workflow name, and which jobs `act` would plan for the event and `-j`. With `false` only the jobs in `jobs` exist. |
| `workflow` | discovered name, else `CI` | workflow name used in the `job` field |
| `run_error` | none | `"docker-down"`: every job that starts fails in `Set up job` |
| `interleave` | `true` | interleave the lines of jobs of one stage, as real `act` does |
| `exit_code` | computed | override. Computed: 1 if any job printed `jobResult: failure`, else 0, exactly like `act`. |
| `sleep_seconds`, `sleep_at`, `on_sigterm` | | see Controls |

Jobs listed in `jobs` that exist in no workflow file are added. Jobs of the workflow files that `act` would not plan (wrong event, not selected by `-j`) stay out even when listed.

Job results:

| Result | Output, as recorded from real `act` |
|---|---|
| `success` | all steps succeed, `jobResult: success` |
| `failure` | a `Main` step fails (`stepResult: failure`, `exitcode '1': failure`), `jobResult: failure` |
| `missing-secret` | same as `failure` with step `Use token` and output `DEPLOY_TOKEN is empty`. Real `act` gives no other sign of a missing secret. |
| `skipped-unsupported-runner` | one line `🚧  Skipping unsupported platform -- Try running with `-P macos-latest=...``, no `jobResult` |
| `skipped` | nothing at all (job skipped by `if:`) |
| `docker-down`, `image-pull-fails`, `setup-failure` | `Set up job` fails with the matching error, `jobResult: failure`, no `Main` step |
| `action-download-failed` | error in stage `Pre`, `jobResult: failure`, no `stepResult` |
| `container-killed` | a `Main` step fails with `exitcode '137'` |
| `cancelled` | what `act` prints when it gets SIGTERM mid-step (`context canceled`) |
| `no-result` | the job starts and prints nothing further (as when `act` is SIGKILLed) |

Aliases: `pass`, `green`, `ok` → `success`; `fail`, `red` → `failure`; `unsupported-runner`; `skipped-if`, `upstream-failed` → `skipped`; `image-pull-failed`; `hang` → `no-result`.

Job object fields: `result`, `step` (name of the failing step; default: the job's last step), `steps` (list of step names; default: those in the workflow file), `output` (lines the failing step prints), `exit_code` (of the failing step, default 1), `name` (job name), `workflow`, `needs` (list), `runs_on` (label named in the skip line, default `macos-latest`), `message` (error text for setup failures), `matrix` (list of objects, one leg each) and `failing_legs` (indexes into `matrix`; default all).

Faithful details: a job whose needed job did not succeed prints nothing; with a matrix every leg prints `jobResult: failure` when one leg fails; stderr carries `Error: Job '<job name>' failed` for one failed job only; the `job` field is `<workflow name>/<job name>` padded with spaces.

## `-j` / `--job`

Mirrors what the spike observed:

- The job **and every job it `needs`** run. An unknown job id gives `Error: Could not find any stages to run…` on stderr, empty stdout, exit 1.
- `-j` ignores the event filter.
- Recorded scenario `X` with `-j J`: if a recorded `X-j-J` exists (for `mixed` and others) it is replayed byte for byte. Otherwise the recording of `X` is filtered to `J` and its `needs` (read from `X/workflow/`), the exit code and the `Error: Job … failed` line are recomputed. If `X` has no job `J`, the "no stages" error is returned.
- A fixture that was itself recorded with `-j` is replayed unchanged.

## Controls

| Control | Where | Effect |
|---|---|---|
| `sleep_seconds` / `ACT_STANDIN_SLEEP` | scenario object / env | sleep that many seconds |
| `sleep_at` / `ACT_STANDIN_SLEEP_AT` | scenario object / env | `start` (default: sleep, then all output), `mid` (first half of stdout, sleep, rest), `end` (stdout, sleep, stderr) |
| `on_sigterm: "cancel"` / `ACT_STANDIN_ON_SIGTERM=cancel` | scenario object / env | on SIGTERM print `Error: context canceled` and exit 1, as real `act` does. Default: die from the signal at once. |
| `exit_code` | scenario object | override the exit code |
| `ACT_STANDIN_DOCKER_DOWN=1` | env | any run becomes a synthetic run in which every job fails in `Set up job` (Docker unreachable), exit 1 |
| `ACT_STANDIN_VERSION` | env | version number printed by `--version` |
| `ACT_STANDIN_FIXTURES` | env | directory of recorded scenarios (default `../fixtures/act` next to the script) |

The stand-in starts no child process while sleeping, so SIGTERM or SIGKILL to it or to its process group ends it immediately.

## Invocation log

If `ACT_STANDIN_LOG` names a file, every invocation appends one JSON line, before any sleep, so a run that is later killed is still counted:

```json
{"argv": ["pull_request", "--json", "-j", "lint"], "cwd": "/…/scratch", "workdir": "/…/scratch",
 "event": "pull_request", "job": "lint", "head": "<HEAD sha or null>", "kind": "run",
 "scenario": "auto-pass", "source": "env", "exit_code": 0, "sleep_seconds": 0.0,
 "ts": "2026-12-24T13:30:00+01:00", "epoch": 1798115400.12, "pid": 1234}
```

- `kind`: `run`, `dryrun`, `list`, `validate`, `version`. To assert "the binary was not invoked" for a cached verdict, count lines with `kind == "run"`.
- `source`: `rules[<n>]`, `rules[<n>].per_job[<job>]`, `rules.default`, `.act-scenario.json`, `.act-scenario`, `env`, `default`.
- `scenario`: the name, `<synthetic>` for an inline spec, with a suffix such as `[-j lint filtered]` or `+docker-down` when that applied.
- `head`, `scenario`, `source` are `null` for `--version`.

Each line is written with one `write` on an `O_APPEND` descriptor under an exclusive `flock`, so concurrent invocations cannot interleave.

## Limits

- The workflow reader is a small line-based parser for block-style YAML: workflow `name`, `on`, job ids, job `name`, `needs`, `runs-on`, `if`, `uses`, step names. It does not expand matrices or evaluate expressions; give `matrix` in the spec when a test needs legs.
- Recorded output contains the placeholder paths `/WORKDIR`, `/SCRATCH`, `/HOME`, `HOSTIP` and the recording's timestamps.
- `--list` prints rows in file order; real `act` prints them in varying order.
- `-n` with a recorded scenario replays the recording unchanged.

# gh stand-in

`tests/standins/gh` is an executable Python script (Python 3.9+, standard library only; a small `sh` header finds `python3` even on a PATH that holds nothing but `git`) that takes the arguments real `gh` takes and answers the way real `gh` 2.x answers, without the network. Tests set `handoff.gh_binary` to its path. It is a fake GitHub with one repository (and, where a test needs them, pull requests of others): pull requests, labels, check results and merges.

Self-tests: `cargo test --test gh_standin`.

## Environment

| Variable | Meaning |
|---|---|
| `GH_STANDIN_DIR` | The state directory. Required for everything except `--version`. Created if missing. |

Files in the state directory:

| File | Owner | Content |
|---|---|---|
| `script.json` | the test | How this GitHub behaves (below). Optional; re-read on every call, so a test can change it between calls. |
| `state.json` | the stand-in | `prs`, `labels`, `next_number`, `counters`. Tests may read it (`prs[i].body`, `.labels`, `.state`, ...). |
| `calls.jsonl` | the stand-in | One JSON object per invocation, appended before anything else happens: `{"argv": [...], "cwd": "...", "ts": <unix seconds>, "pid": n}`. Assert "one PR" by counting `["pr", "create", ...]` lines and "no call at all" by the file being absent or empty. |
| `lock` | the stand-in | `flock` held for a whole invocation, so concurrent calls are serialised. |

## Commands

Flags are accepted in the long and the short form, as `--flag value` and `--flag=value`. `-R/--repo` chooses the repository (`[HOST/]OWNER/REPO`), then `GH_REPO`, then `script.default_repo`, then `script.repo`; an unknown one is gh's `Could not resolve to a Repository`. An unknown flag ends with `unknown flag: --x` and exit 1; an unsupported command with exit 2.

| Command | Behaviour |
|---|---|
| `--version` | `gh version 2.106.0 (stand-in ...)`. Works without `GH_STANDIN_DIR`. |
| `auth status` | Exit 0 and the "Logged in to github.com account ..." block, or exit 1 and "You are not logged into any GitHub hosts ...". |
| `auth token` | A fake token, or exit 1. |
| `pr create --base B --head H --title T (--body TEXT \| --body-file FILE \| --body-file -) [--label L]... [--draft]` | Prints the PR URL `https://github.com/<repo>/pull/<n>`. Exit 1 with gh's `a pull request for branch "H" into branch "B" already exists:` plus the URL when an open one exists; `could not add label: 'L' not found` for an unknown label; with a `remote`, gh's "Head ref must be a branch" error when the head is not in the bare repo and "No commits between" when the base contains it already. |
| `pr view <n \| url \| branch> --json FIELDS` | Fields: `number, url, state (OPEN/MERGED/CLOSED), title, body, headRefName, headRefOid, isCrossRepository, baseRefName, labels, mergeCommit ({oid} or null), mergedAt, closedAt, closed, createdAt, updatedAt, isDraft, autoMergeRequest, id, author ({login}, `land-bot` unless `script.prs` says `author`)`. An unknown field is gh's `Unknown JSON field` error. |
| `pr list [--head H] [--base B] [--state open\|closed\|merged\|all] [--label L] [--limit N] --json FIELDS` | A JSON array, newest first. Default state `open`. |
| `pr checks <n> --json FIELDS` | Fields: `name, state, bucket, workflow, event, link, startedAt, completedAt, description`. Exit 0 all passed, 8 something pending, 1 something failed or cancelled; exit 1 with `no checks reported on the '<head>' branch` and no stdout when there are none. Each call moves the PR to its next scripted poll. |
| `pr merge <n> (--merge \| --squash) [--auto] [--delete-branch] [--match-head-commit SHA]` | Merges (see below). `--rebase` is not emulated. An already merged PR is exit 0 with "was already merged". |
| `pr edit <n> [--add-label L] [--remove-label L] [--title T] [--body TEXT \| --body-file F]` | The label must exist. |
| `pr close <n> [--comment TEXT] [--delete-branch]` | |
| `label create NAME [--color C] [--description D] [--force]` | Exit 1 "already exists; use `--force`" without `--force`. |
| `run list [--branch B] [--commit SHA] [--event E] [--status S] [--workflow W] [--limit N] --json FIELDS` | Replays `script.runs`. |

When `auth.ok` is false every command except `auth ...` fails with exit 4 and gh's "please run: gh auth login".

## script.json

Every key is optional.

```json
{
  "repo": "acme/widgets",
  "remote": "/abs/path/to/origin.git",
  "default_repo": "upstream/widgets",
  "merge_commits": true,
  "head_lag": false,
  "prs": [{"repo": "acme/widgets", "fork": true, "head": "land/batch-1", "headRefOid": "<sha>"}],
  "auth": {"ok": true, "user": "land-bot", "message": "text for the failure"},
  "labels": ["already-there"],
  "checks": [ ...polls for heads no rule matches... ],
  "rules": [
    {
      "head": "land/batch-*",
      "checks": [
        [],
        {"test": "IN_PROGRESS", "lint": "SUCCESS"},
        [{"name": "test", "state": "FAILURE", "workflow": "ci", "seconds": 90}]
      ],
      "merge": {"require_green": true, "error": "text", "exit": 1}
    }
  ],
  "fail": [
    {"command": "pr create", "head": "agent/*", "times": 1, "exit": 1,
     "stderr": "connection reset", "after_effect": true}
  ],
  "runs": [{"headBranch": "land/batch-1", "startedAt": "...", "updatedAt": "..."}]
}
```

- **`repo`**: used in URLs. Default `standin/repo`.
- **`default_repo`**: the repository real gh would pick from the clone's remotes when no `--repo` is given (it prefers a remote called `upstream`). Default: `repo`.
- **`prs`**: pull requests somebody else opened, added to `state.json` once. Keys as there (`number`, `head`, `base`, `headRefOid`, `state`, `url`, ...), plus `repo` (default: this one) and `fork` (the head is in a fork: `isCrossRepository`, and `headRefOid` stays as given). Fork commits must be in the bare repository to be merged.
- **`merge_commits`**: `false` plays a squash-only repository: `pr merge --merge` fails with "Merge commits are not allowed on this repository."
- **`head_lag`**: `true` plays the moment right after a push: `headRefOid` stays where it was although the branch has moved. A merge looks at the branch itself.
- **`remote`**: path of the bare repository that plays GitHub's copy. With it, `pr create` requires the head and base branches to exist there, `headRefOid` follows the branch, `pr merge` creates a real merge commit on the base branch (`git merge-tree --write-tree` + `commit-tree`, parents: old base, head) and fails on a conflict or when `--match-head-commit` differs, and `--delete-branch` deletes the head ref. Without it, merges and deletes are only recorded in `state.json` (`mergeCommit` stays null).
- **`rules`**: the first rule whose `head` glob (`fnmatch`) matches the PR's head branch applies.
  - **`checks`**: a list of polls. A poll is a list of check objects or a map `name -> state`; `[]` means "no checks reported". The first `pr checks` call for a PR sees poll 1, the next poll 2, and so on; the last poll repeats. Each PR has its own counter. `state` is GitHub's word (`SUCCESS`, `FAILURE`, `IN_PROGRESS`, `QUEUED`, `PENDING`, `SKIPPED`, `NEUTRAL`, `CANCELLED`, `TIMED_OUT`, ...); `bucket` is derived from it as real gh does. Optional per check: `workflow` (default `ci`), `event` (`pull_request`), `link`, `description`, `startedAt` (default `2026-01-01T00:00:00Z`), `seconds` (run time, default 60; sets `completedAt`), `completedAt`. Unfinished checks get gh's zero time `0001-01-01T00:00:00Z`.
  - **`merge.require_green`**: `true` plays a protected base branch: `pr merge` without `--auto` fails with "the base branch policy prohibits the merge" until the PR's current poll is all green; with `--auto` it is accepted and the merge happens by itself as soon as a later `pr checks`, `pr view` or `pr list` sees a green poll. `false` plays an unprotected branch: `--auto` is refused like GitHub refuses it. Unset: a plain merge always works and `--auto` waits for green.
  - **`merge.error`**: `pr merge` fails with this text (and `merge.exit`, default 1).
- **`fail`**: failures to inject. An entry applies to `command` (two words: `pr create`, `pr checks`, `pr merge`, `label create`), optionally only for heads matching `head`, for the first `times` matching calls (always, when `times` is missing). With `after_effect: true` (only `pr create`) the PR *is* created and the call then fails: what a dropped connection or a crash between "GitHub did it" and "the tool knows" looks like.
