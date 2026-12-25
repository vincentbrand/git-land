# git land demo repo

Step 1 of plan 07: a deliberately awkward repository in which green, red and
unknown all occur, plus a conflict and a semantic clash. Everything is local:
the "remote" is a bare repository on disk. Nothing here pushes to a network.

| File | Purpose |
|---|---|
| `create-demo-repo.sh` | Builds the demo repo and all prepared branches from scratch |
| `verify-demo-repo.sh` | Asserts the design holds, without `git land`, `act` or Docker |
| `e2e-local.sh` | Plan 07's end-to-end runs with real `act`, real Docker and the `gh` stand-in; results in `notes/e2e-results.md` |
| `README.md` | This file, including the observed behaviour of real `act` |

## Create, verify, regenerate

```sh
demo/create-demo-repo.sh /path/to/demo            # refuses a non-empty directory
demo/create-demo-repo.sh --force /path/to/demo    # wipes and rebuilds a demo it created
demo/verify-demo-repo.sh /path/to/demo            # 212 assertions, exit 0 when all hold
```

Result:

- `/path/to/demo/origin.git` — bare repo, the remote. Holds `main`, `staging`,
  `develop`; its default branch is `develop`.
- `/path/to/demo/repo` — working clone on `develop`, `origin` points at the
  bare repo by absolute path. The ten `agent/*` branches exist only here.

The generator ignores global and system git config (`GIT_CONFIG_GLOBAL=/dev/null`),
writes a repo-local identity, and commits with fixed author, committer and
dates. Two runs give identical SHAs for every branch (checked: two fresh
directories and one `--force` rebuild). `--force` only wipes a directory that
carries the marker file `.git-land-demo`.

Requirements: `git` 2.38+, `python3` 3.9+, `node` 22+ for the verifier;
`act` and Docker only for the real runs. Pull the two CI images once, since
the committed `.actrc` runs `act` offline:

```sh
docker pull python:3.12-slim && docker pull node:22-trixie-slim
```

## What is in the repo

- `pylib/` — `textkit`, a Python package. Tests: stdlib `unittest`. Lint:
  `tools/lint.py` (compiles every file, plus a few style rules). No pip.
- `nodelib/` — a Node package. Tests: `node:test`. Lint: `tools/lint.mjs`
  (`node --check` per file, same style rules). No npm install.
- `.github/workflows/ci.yml` — seven jobs, see below.
- `.git-land.toml` — the real config keys (`git land init` writes the full
  template; `src/config.rs`). Target `origin/develop`, watch `agent/*`,
  `max_commits = 6`, `max_lines = 200`, `max_age_hours = 1`,
  `unknown_joins_batch = false`, and the two settings the demo depends on:
  - `[act.platforms] ubuntu-latest = "node:22-trixie-slim"`: the label needs
    an image, `macos-latest` deliberately has none;
  - `act.if_skipped = "not-applicable"`: a job skipped by its own `if:` does
    not count. With the default (`"unknown"`) `test-macos` and `integration`
    are unknown on every branch and nothing is ever green.
- `.actrc` — `-P ubuntu-latest=node:22-trixie-slim` and `--pull=false`, so a
  bare `act pull_request` works in any checkout or scratch worktree.

### Workflow jobs

| Job | Runs in | Under act |
|---|---|---|
| `detect` | `python:3.12-slim` | runs; outputs `macos` and `integration` (true when that directory exists) |
| `lint-python`, `test-python` | `python:3.12-slim` | run |
| `lint-node`, `test-node` | `node:22-trixie-slim` | run |
| `test-macos` | `macos-latest`, `if: needs.detect.outputs.macos == 'true'` | cannot run: no macOS runner |
| `integration` | `python:3.12-slim`, `if: needs.detect.outputs.integration == 'true'`, uses `secrets.DEMO_API_TOKEN` | runs and fails: the secret exists only on GitHub |

Triggers: `pull_request` and `workflow_dispatch`, no `push`. One batch push
plus one PR therefore starts exactly one run, and the merge into `develop`
does not start a second one. The workflow file explains this and shows the
safe way to add a `push` trigger (limited to `main`, `staging`, `develop`).

**Why the two GitHub-only jobs are gated.** A workflow is shared by all
branches. If `test-macos` and `integration` applied everywhere, every branch
would be unknown and the plan's table (ok branches green, only `needs-github`
unknown) could not hold; that is open question 1 of the overview. So both jobs
apply only when the checkout contains a `macos/` or `integration/` test suite.
`develop` has neither. `agent/needs-github` adds both. The gate looks at
content, not at a diff, so GitHub and `act` reach the same answer.

## Prepared branches

All start at the tip of `develop`.

| Branch | Content | Commits | Lines | Alone | Expected in `git land` |
|---|---|---|---|---|---|
| `agent/ok-1` | `average_word_length` in `pylib/textkit/stats.py` + test | 1 | 16 | green | green, batched |
| `agent/ok-2` | new `nodelib/src/duration.js` + test | 2 | 57 | green | green, batched |
| `agent/ok-3` | README section (docs only) | 1 | 5 | green | green, batched |
| `agent/ok-4` | new `pylib/textkit/table.py` + two test files | 3 | 137 | green | green, batched |
| `agent/broken-test` | `pylib/tests/test_wrap_width.py` expects `"hello wo..."`, real result is `"hello..."` | 1 | 15 | `test-python` fails | red, held locally |
| `agent/needs-github` | commit 1 adds `macos/` (→ `test-macos` applies), commit 2 adds `integration/` (→ `integration` applies) | 2 | 48 | four jobs green, two cannot be judged | unknown, regular PR |
| `agent/conflict-a` | default greeting `Hello` → `Hi` in `nodelib/src/greeting.js` + test | 1 | 6 | green | green alone; the later one of the pair in the pool is dropped as conflict |
| `agent/conflict-b` | same lines, `Hello` → `Hey` | 1 | 6 | green | see `conflict-a` |
| `agent/clash-a` | `slugify` default separator `-` → `_` in `pylib/textkit/slug.py`, existing test adapted | 1 | 4 | green | green alone; the later one of the pair in the pool is named by bisect |
| `agent/clash-b` | new `pylib/textkit/anchors.py` calls `slugify()` and its new test expects `#getting-started` | 1 | 22 | green | see `clash-a` |

Lines are added plus deleted against `develop`, as the line trigger counts.
`ok-1` to `ok-3` together are 4 commits and 78 lines, below both thresholds of
the committed config. Adding `ok-4` gives 7 commits and 215 lines and crosses
both at once. To fire one trigger at a time, override the other in the local
config (for example `max_lines = 0`).

How the clash works: `clash-a` and `clash-b` touch different files, so git
merges them without a conflict in either order. Together, `heading_anchor`
returns `#getting_started` and `test_anchor_uses_dashes_like_github` fails.
Both merge cleanly with `ok-1..4` in all 24 orders and every order gives the
same tree.

The fix for `broken-test` (end-to-end run 3): change the expected value to
`"hello..."`. The verifier applies exactly that and checks the branch turns
green.

### SHAs

Deterministic; a different value means the generator changed.

| Branch | SHA |
|---|---|
| `main`, `staging` | `042885c50c3585e9b141749741313a70aa308b7a` |
| `develop` | `e11ad1a1a6e0e90e982237786c72f17748b7857a` |
| `agent/ok-1` | `03e4e006ba14bcc522707b15ffef6c71dcaf93a0` |
| `agent/ok-2` | `82a4243c071e2da28fc2a59d51d4e33d39bebec8` |
| `agent/ok-3` | `166269e7cbb4ed86aa180335d9af7c3362d3d58a` |
| `agent/ok-4` | `90bebfeb10ee66adb1084856c83d8031ce379151` |
| `agent/broken-test` | `73bda486ce3734d4415540472a673a73d2e17f2c` |
| `agent/needs-github` | `dc35c5c7300c53217e3924015fdfe8043b97cf84` (`~1`, macOS only: `4e9845c3c80a16b8eb791c514fb110cf246faa12`) |
| `agent/conflict-a` | `2a805ba353740e7e351ef76bedbbc0adf70473ff` |
| `agent/conflict-b` | `6b47ecc9e56fce1d061fec4389272a6b58a320ad` |
| `agent/clash-a` | `cf89eb57f76bcb22a506e4be727a8718340ec28e` |
| `agent/clash-b` | `f6f086154932b2709198c653add0fc2ca137c12a` |

## What the verifier asserts

`verify-demo-repo.sh` works in a throwaway clone and runs the four lint/test
commands natively. It checks:

- layout: bare remote with exactly three branches, clone on `develop` and
  clean, agent branches local only and each based on the tip of `develop`
- every branch alone: all four jobs pass, except `test-python` on `broken-test`
  (the intended test, exactly one failure); the documented fix turns it green
- the gate: `macos/` and `integration/` exist only on `needs-github`; the smoke
  test fails without `DEMO_API_TOKEN` and passes with it
- `conflict-a` + `conflict-b` conflict in both orders, in `greeting.js`
- `clash-a` + `clash-b` merge cleanly in both orders and then `test-python`
  fails on the clash test, nothing else
- `ok-1..4`, alone and with either clash branch: all 24 merge orders are
  conflict-free, give one tree, and all jobs pass on it
- the full pool in order (`ok-1..4`, `conflict-a`, `conflict-b`, `clash-a`,
  `clash-b`): `conflict-b` is dropped, the final run is red, the batch without
  `clash-b` is green; the mirrored order is green without `clash-a`
- the demo repo's refs, HEAD, working tree and worktree list are unchanged

It took 26 seconds at best here and up to 100 seconds while the host was busy.

## Running the end-to-end steps of plan 07 locally

Scripted, with assertions (real `act`, real Docker, the `gh` stand-in from
`tests/standins/gh`, the bare repo as remote; nothing leaves the machine):

```sh
cargo build
demo/e2e-local.sh /path/to/scratch             # runs 1-6, 8, 9 and the robustness checks
demo/e2e-local.sh --runner /path/to/scratch    # the same plus run 7 (`git land run` as a child process)
demo/e2e-local.sh --only 5 /path/to/scratch    # one section
```

It generates one demo repo per scenario below the scratch directory, prints
one `PASS`/`FAIL` line per expectation and stops at the first `FAIL`. What it
found is written down in `notes/e2e-results.md`.

By hand:

```sh
demo/create-demo-repo.sh --force /path/to/demo && cd /path/to/demo/repo
git land init && git land doctor
```

The committed config works as it is for `git land check`. For the handoff
without GitHub, point the tool at the stand-in in the machine-local override
and tell the stand-in where the remote is:

```sh
cat > .git/land/config.local.toml <<EOF
[handoff]
gh_binary = "/path/to/git-land/tests/standins/gh"
auto_merge = true
EOF
export GH_STANDIN_DIR=/path/to/demo/gh && mkdir -p "$GH_STANDIN_DIR"
cat > "$GH_STANDIN_DIR/script.json" <<EOF
{"repo": "demo/awkward", "remote": "/path/to/demo/origin.git",
 "rules": [{"head": "*", "checks": [[
   {"name": "detect", "state": "SUCCESS", "workflow": "CI"},
   {"name": "lint-python", "state": "SUCCESS", "workflow": "CI"},
   {"name": "test-python", "state": "SUCCESS", "workflow": "CI"},
   {"name": "lint-node", "state": "SUCCESS", "workflow": "CI"},
   {"name": "test-node", "state": "SUCCESS", "workflow": "CI"}]]}]}
EOF
```

Two things to get right in `script.json`: give every check `"workflow": "CI"`
(the stand-in's default is `ci`, and a check whose workflow name does not
match is filed as "unmatched", so neither agreement nor drift is recorded),
and for a PR of `agent/needs-github` report all seven checks (the tool waits
for the two jobs it could not judge and says "GitHub is still checking").

Regenerate before each scenario; every run then starts from the same SHAs.

1. **Verdicts.** `git land check agent/<name>` for each branch. Expected:
   `ok-*`, `conflict-*`, `clash-*` and `develop` green (exit 0, five jobs
   green, `test-macos` and `integration` skipped as not-applicable),
   `broken-test` red (exit 1, job `test-python`, step `Test pylib`),
   `needs-github` unknown (exit 2, `test-macos`: unsupported-runner,
   `integration`: missing-secret).
2. **Batch.** `git land add` the four ok branches, `git land work`. With the
   committed thresholds the commits and lines triggers both fire on the
   fourth branch (7/6 and 215/200) and `work` assembles `land/batch-1`;
   `git land go` then pushes it to `origin.git` and opens the PR. To fire one
   trigger at a time set the others to `0` in `config.local.toml`; for the
   time trigger pin the clock with `GIT_LAND_NOW`.
3. **Red.** `broken-test` is never pushed. Apply the fix above on the branch,
   re-add, it joins the next batch.
4. **Unknown.** `needs-github` takes the regular path. With
   `unknown_joins_batch = true` it joins the batch; `test-macos` and
   `integration` are listed as not verified locally.
5. **Conflict and clash.** Add all eight green branches, `git land go`. One
   conflict branch is dropped, bisect names one clash branch, the other six
   land.
6. **Gate.** `git push origin agent/ok-1` is blocked by the hook;
   `--no-verify` gets through (the real lock is on the server).
7. **Automation.** `git land run`, then commit on agent branches from
   separate worktrees (`git worktree add ../wt-ok-1 agent/ok-1`). Note that
   the runner picks up every existing `agent/*` branch at once.

Parts that need real GitHub (the single GitHub run, the server-side lock, the
usage page) are not reachable with a bare repo as remote. For the real runs,
the GitHub repo needs the secret `DEMO_API_TOKEN` (any value), otherwise
`integration` fails there as well.

Not prepared as a branch: the drift case of run 8. Locally it is forced
through the stand-in (a scripted `FAILURE` of `test-python` on the batch PR).
On real GitHub a simple recipe is a test that fails unless the environment
variable `ACT` is set, since `act` sets `ACT=true` and GitHub does not.

## Observed act behaviour

Recorded on 2026-12-24 with `act` 0.2.89, Docker Desktop on an Apple M-series
Mac, no `~/.actrc`, both images already pulled (arm64).

Command line, run in the repo root with stdin not a terminal:

```sh
act pull_request
```

which, through the committed `.actrc`, is the same as

```sh
act pull_request -P ubuntu-latest=node:22-trixie-slim --pull=false
```

Both forms were run and gave the same result. The `-P` image is never started,
because every Linux job has its own `container:`; the mapping only has to
exist. Every run prints this line first, whatever the outcome:

```
level=warning msg= ⚠ You are using Apple M-series chip and you have not specified container architecture, you might encounter issues while running act. If so, try running it with '--container-architecture linux/amd64'. ⚠
```

### Timings

The step commands take 0.1 to 0.3 s each. The rest is container start and
`docker cp` of the checkout. Whole-run wall time for all jobs in one
invocation: 2 to 4 s on a quiet machine, 22 to 25 s when the host was busy
with other builds (load average above 10). The slowest run seen was
`needs-github` at 78 s under that load, because it has two stages. No job
needs a setup action or a download.

### `develop`: all runnable jobs succeed

Exit code 0, 2 to 24 s.

```
[CI/detect     ]   | macos=false
[CI/detect     ]   | integration=false
[CI/detect     ] 🏁  Job succeeded
[CI/lint-python] 🏁  Job succeeded
[CI/test-node  ] 🏁  Job succeeded
[CI/lint-node  ] 🏁  Job succeeded
[CI/test-python] 🏁  Job succeeded
```

`test-macos` and `integration` are skipped by their own `if:`. **act prints
nothing at all for them at the normal log level**: no line, no skip marker.
Only with `-v` does it say so:

```
[CI/integration] [DEBUG] Skipping job 'integration' due to 'needs.detect.outputs.integration == 'true''
[CI/test-macos ] [DEBUG] Skipping job 'test-macos' due to 'needs.detect.outputs.macos == 'true''
```

`act pull_request -j test-macos` on `develop` runs `detect`, prints nothing
for `test-macos`, exit code 0.

### `agent/broken-test`: the test job fails

Exit code 1, 2 to 22 s.

```
[CI/test-python]   | FAIL: test_truncate_keeps_width_characters_of_the_text (test_wrap_width.TruncateWidthTest.test_truncate_keeps_width_characters_of_the_text)
[CI/test-python]   | AssertionError: 'hello...' != 'hello wo...'
[CI/test-python]   | FAILED (failures=1)
[CI/test-python]   ❌  Failure - Main Test pylib [329.927083ms]
[CI/test-python] exitcode '1': failure
[CI/test-python] 🏁  Job failed
Error: Job 'test-python' failed
```

The other four jobs report `🏁  Job succeeded`.

### `agent/needs-github`: the macOS job

`act pull_request -j test-macos`: exit code **0**, 1 to 13 s.

```
[CI/detect] 🏁  Job succeeded
[CI/test-macos] 🚧  Skipping unsupported platform -- Try running with `-P macos-latest=...`
```

That one line is all. There is no `Job succeeded`, no `Job failed`, and the
exit code does not show that a job was left out.

### `agent/needs-github`: the secret job

Full run `act pull_request`: exit code **1**, 3 to 78 s. The five runnable
jobs succeed, then:

```
[CI/test-macos ] 🚧  Skipping unsupported platform -- Try running with `-P macos-latest=...`
[CI/integration]   ❗  ::error::DEMO_API_TOKEN is not set. The integration job needs this secret
[CI/integration]   | and cannot do its work without it (it exists only on GitHub).
[CI/integration]   ❌  Failure - Main Integration smoke test [66.19125ms]
[CI/integration] exitcode '1': failure
[CI/integration] 🏁  Job failed
Error: Job 'integration' failed
```

act gives no warning about the missing secret; it passes an empty string. In
the output this is an ordinary failed step, the same shape as `broken-test`.

With the secret supplied, `act pull_request -j integration -s DEMO_API_TOKEN=local-dummy`:
exit code 0, `[CI/integration] 🏁  Job succeeded`.

### Other observations

- **No platform mapping, no terminal.** Without `.actrc` and without `-P`,
  `act pull_request` asks "Please choose the default image you want to use
  with act", then ends with `level=fatal msg=EOF`, exit code 1, after 0.2 s.
  No job starts.
- **Default pull.** Without `--pull=false`, act contacts the registry for
  every job (`docker pull image=python:3.12-slim ... forcePull=true`), using
  the user's Docker credentials. It works, but it is a network call per job.
- **Linked worktree.** `act pull_request -j test-python` in a
  `git worktree add --detach` checkout works, exit code 0.
- **Clash, merged.** On `develop` + `clash-a` + `clash-b`: exit code 1,
  `AssertionError: '#getting_started' != '#getting-started'`,
  `Error: Job 'test-python' failed`.
- **`actions/checkout`** is not executed; act copies the working directory
  into the container. The repo was clean after every run.
- The order of job lines differs from run to run; the jobs of a stage run in
  parallel.

## Design weaknesses to know about

1. **The gate is the load-bearing part.** The ok branches are only green if
   the tool treats a job that is skipped by its own `if:` as not applicable. A
   preflight that marks every `macos-latest` job and every job that mentions
   `secrets.*` as unknown, without looking at `if:`, makes all branches
   unknown. At the normal log level act leaves no trace of such a job, so
   "job missing from the output" must not be read as "act skipped it" either.
   The `-v` line above is the only positive evidence.
2. **The secret job looks red.** Only preflight (the workflow mentions a
   secret the machine does not have) can turn it into unknown. A classifier
   that reads output alone will hold `needs-github` as red.
3. **The macOS skip looks green by exit code.** Exit 0 and no failure line.
4. **Which branch is dropped or named depends on pool order.** With
   `conflict-a` before `conflict-b`, b is dropped; with `clash-a` before
   `clash-b`, bisect names b. Tests should assert "exactly one of the pair".
5. **After `needs-github` lands in `develop`**, `macos/` and `integration/`
   exist there and every later branch is unknown. That is open question 1 made
   real, and a way to exercise the skip list; regenerate to get back.
6. **`.git-land.toml` is a heredoc in the generator.** Unknown keys are an
   error, so when a config key is renamed the generator has to follow
   (`demo/e2e-local.sh` fails at its first `git land init` if it does not).
   Changing the heredoc changes every SHA in the table above.
7. **Parallel act runs.** With `act.concurrency = 2` the checks are prepared
   in parallel, but `act.machine_lock = true` lets only one `act` run at a
   time on the machine; that is what `e2e-local.sh` exercises. Runs without
   the lock were not tried on this repo (act's container names would
   collide: all workflows here are called `CI`).
