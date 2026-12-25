# End-to-end results, local (plan 07, runs 1 to 9)

What happened when the finished tool met real `act` and real Docker on the
demo repo. Recorded on 2026-12-24.

**Update 2026-12-25:** all defects below are fixed, the suite was run again
and the tool was tried against real GitHub. See the next section; the rest
of this file is the record of the first session, kept as it was except for
the status column of the defects.

## Update of 2026-12-25

### Local suite, on the merged code

Every section passed, with no expected failures, but in two invocations:

- Full run: 216 expectations held in runs 1 to 4 and part of run 5. It then
  stopped at the timing check in run 5: the report's branch check time was
  375.3 s for 360.3 s of `act`, about 1.9 s of overhead per check where
  1.5 s is allowed. The host was saturated and the GitHub test below ran
  `act` at the same time.
- `--only 5,6,7,8,9,r`, without that second test: 127 expectations held,
  0 failures. The same check: 93.2 s for 84.3 s of `act`, 1.1 s each.

### Real GitHub

Repository `vincentbrand/git-land-demo`, `gh` 2.106.0, standard runners.

| What | Result |
|---|---|
| Gate | a direct `git push` of an agent branch was refused, nothing sent |
| Batch 1 (PR 1) | four branches, one PR, one `pull_request` run, green; merged by hand; the next step marked all four landed |
| Runner, nobody touching it (PR 4) | a fix committed in a linked worktree was picked up and checked; `clash-b` was named by the bisect and held; the batch of two was sent, waited for and merged with `auto_merge = true` |
| Conflict pair (PR 5) | `git land go`: `conflict-a` merged, `conflict-b` marked `conflict` with the files named; the batch of one was green on GitHub and merged automatically |
| Unknown (PR 2) | sent as a regular PR with the label; the secret-dependent job passed on GitHub |
| Report | 11 branches processed, 3 runs started, 8 avoided; the same 3 runs are in GitHub's list |

Seen on the way:

- **Pull requests started no runs at first.** GitHub refused jobs with
  "recent account payments have failed or your spending limit needs to be
  increased". After that, opening and reopening PRs still started nothing
  until a new commit was pushed to a branch of that repository. Not
  something git-land causes; it shows as "waiting for checks".
- **`test-macos` never ran.** Twice GitHub gave up after 15 minutes: "The
  job was not acquired by Runner of type hosted". PR 2 is therefore
  `failed`, which is what GitHub says.
- The default `report.price_per_minute` was GitHub's old Linux rate; it is
  0.006 now.

### After the hardening, private repository on Ubicloud

Two reviews before the first release found false greens, unsafe merges and
a way to lose local branches; all are fixed with regression tests. The
combined code was then run again.

- **Linux:** the tests with real `act` and the whole `e2e-local.sh --runner`
  pass on GitHub's Ubuntu runners, and do so for every change
  (`.github/workflows/e2e.yml`). One uncached check of the demo takes 2 s
  there.
- **`vincentbrand/git-land-demo-private`**, private, GitHub Free, every job
  on `ubicloud-standard-2`, `auto_merge = true`:

| What | Result |
|---|---|
| Batch of four | one PR, one run, merged, landed |
| A test that fails only on GitHub | batch held, nothing merged, drift recorded |
| `retry` after a fix | new batch and PR, old PR closed with a pointer, landed |
| `split` | two regular PRs; the good one landed, the bad one stayed open |
| Second drift of one job | demoted: its local green is no longer believed |
| Background runner | a fix from a linked worktree and three more branches: two batches landed, a conflict was held, one batch was rebuilt because the target had moved |
| SIGTERM to the runner | clean stop in 1 s; every local branch and the git config unchanged |

Local verdicts for real private projects are compared with GitHub's in the
same way: a documentation site (three commits) and a Python package agreed.
Another Python package was red locally for two reasons outside the code:
tests that start their own database container (`act.not_local`) and a
dependency that exists for x64 only (see "A Mac with Apple silicon runs
arm64" in the manual).

### Still not validated

- The server-side lock (a ruleset or agents without credentials).
- `git land run --install`: the service files are tested, a loaded service
  is not.
- A real project over weeks (plan 07, stages 1 to 4) and the before and
  after minutes.

## Summary

| Run | What | Verdict |
|---|---|---|
| 1 | Verdicts of all prepared branches | pass |
| 2 | Batch, all four triggers, dry run | pass |
| 3 | Red stays local, fix, joins next batch | pass |
| 4 | Unknown: regular PR; `unknown_joins_batch` | pass |
| 5 | Conflict and clash, bisect | pass |
| 6 | Gate | pass, with the known caveat (`--no-verify`) |
| 7 | Background runner | pass |
| 8 | Learning: skip list, drift | pass with caveat: the unrunnable jobs never reach the skip list (by design), drift works |
| 9 | Report against a hand count | pass after one fix (D2); one open design gap found on the way (D5) |
| – | Robustness | pass with caveat: `check`, `work` and `go` do not handle signals (D1) |

No verdict rule had to change: where real `act` could be compared with
`notes/act-findings.md`, the classification was right. The differences that
were seen are listed under "Real act against the findings note".

## Defects

The descriptions below are from before the fixes.

| # | Severity | Status | What |
|---|---|---|---|
| D1 | medium | fixed | `git land check`, `work` and `go` die on SIGINT/SIGTERM without stopping `act` |
| D2 | low | fixed | A check's duration included the wait for the machine lock; the report's local compute time was more than twice the real `act` time |
| D3 | low | fixed | Jobs that are not applicable are called "unknown" in the PR body and in `git land status <branch>` |
| D4 | low | fixed | `git land status` says a PR is "green, waiting for a merge" while the handoff step says "GitHub is still checking" |
| D5 | medium | fixed: such a branch goes out as a regular PR | A green branch whose merged result is unknown stays in the pool for good, without a word in `runner.log` |
| D6 | low | fixed | `git land skips` lists a preflight-unknown job only while its newest recorded check was unknown |

### D1: check, work and go do not handle signals

Only `git land run` installs a signal handler (`src/daemon/mod.rs`,
`mod signals`). The other commands that start `act` do not.

Repro (asserted as XFAIL in `demo/e2e-local.sh`, section "Robustness"):

1. On a branch with a test that sleeps 20 s, run `git-land check agent/slow`.
2. When `docker ps` shows `act-CI-test-python-…`, send SIGINT (Ctrl-C) or
   SIGTERM to `git-land`.

Observed: `git-land` ends at once by the signal (exit status 130/143 in a
shell). `act` runs in its own process group, gets no signal and keeps
running with its containers until the job is over (at worst
`act.timeout_minutes`). The scratch checkout stays in
`.git/land/worktrees/`. With `git land work` the entry also stays `checking`
until the next `git land work` or `git land run` says "recovered …: its
check was interrupted, queued again" and removes the scratch checkout.
`git land go` during the final run or a bisect behaves the same.

What limits the damage: the machine lock is `act`'s stdin, so the orphaned
`act` still holds it and the next check waits for it instead of colliding
with its containers. Nothing is cached and no verdict is stored for the
interrupted run. So this costs time and leaves litter, it does not produce a
wrong verdict.

Expected: what `git land run` does (verified in run 7): SIGTERM to `act`'s
process group, containers gone within seconds, scratch checkout removed,
entry back to `queued`.

Suspected place: `src/engine/runner.rs` (the wait loop only knows the
timeout), and no handler in `src/commands/check.rs`, `work.rs`, `go.rs`.
Moving `signals` out of the daemon and letting the wait loop look at the
stop flag would cover all three.

### D2: duration included the wait for the machine lock (fixed)

With `act.concurrency = 2` and `act.machine_lock = true` the second worker
waits for the first one's `act` run. `CheckResult.duration_ms` was measured
from the start of the check, wait included. Seen in run 5: eight checks,
`act` ran 35.4 s in total (the `# duration:` lines of the logs), 55 s wall
time, and `git land report` said "branch checks 1m 29s".

Fix: `src/engine/mod.rs`, `check_commit_with` subtracts the time spent in
`runner::run` outside of `act` itself. Test:
`tests/e2e_regress_duration.rs`
(`time_spent_waiting_for_the_machine_lock_is_not_part_of_the_check_duration`).
After the fix the same run reports 14.2 s for 13.6 s of `act`; asserted in
run 5 of the script.

### D3: "unknown" where "skipped" is meant

`git land check` and `git land go` print `skipped  not-applicable: its if:
(…) is false for this commit` and count "5 green, 2 skipped". The PR body
says `**Final local run:** 5 green, 2 unknown` and lists the two jobs as
`unknown` in the job table. `git land status <branch>` prints
`unknown  not-applicable: …` in its job table too. In `--json` such a job
has `"status": "skipped"` and `"verdict": "unknown"`.

The body changed during the validation (`src/handoff/orchestrate.rs`, about
16:40): jobs that were skipped in the final local run are now also listed
under "Not verified locally … GitHub's run is the only check for these
jobs". Before, that section said "Nothing: every job ran locally", which was
wrong in the other direction. The new text is honest, but on a repo like the
demo it puts "Not verified locally: 2 jobs" on every batch PR for two jobs
GitHub will skip as well, and a reader cannot tell that case from run 4b,
where the two jobs really apply and really were not judged. The reason text
(`not-applicable: its if: … is false for this commit`) is the only hint.

Repro: any batch of ok branches on the demo repo; read the PR body
(`state.json` of the stand-in) and `git land status agent/ok-1`.

Expected: the word `skipped` (or "not applicable") wherever a person reads
it, and the two cases told apart in the body. Suspected place:
`src/handoff/body.rs`, `JobLine::from(&JobResult)` copies `job.verdict`;
the job table of `src/commands/status.rs` does the same. The count line is
asserted as XFAIL in run 2a; the current "2 jobs" wording is asserted as it
is.

### D4: status and the handoff step disagree about a waiting PR

Repro: `agent/needs-github` goes out as a regular PR; the stand-in reports
the five runnable checks as SUCCESS and nothing for `test-macos` and
`integration`. `git land go` prints `agent/needs-github: GitHub is still
checking https://…/pull/2` (correct: it waits for the two jobs it could not
judge). `git land status` prints `agent/needs-github  PR …/pull/2 (green,
waiting for a merge)` at the same moment.

Place: `src/handoff/orchestrate.rs`, the function that fills
`github` for `status` (around line 2630) looks only at the recorded checks
("none pending and one success" is "green, waiting for a merge"); the step
uses `rollup_expecting(expected_jobs)`. Expected: the same rule in both.

### D5: a branch that is green alone and unknown when merged never leaves

This is design weakness 5 of `demo/README.md` and open question 5 of the
overview, made real.

Repro (asserted as XFAIL at the end of run 9):

1. `agent/needs-github` lands in `develop` (regular PR, merged). `develop`
   now contains `macos/` and `integration/`.
2. `git land add agent/ok-2`, `git land work`: green, because the branch's
   own tree is older than that merge and the two gated jobs do not apply.
3. `git land go`: exit 2, `no batch: the final run could not be judged,
   twice (job CI / test-macos: unsupported-runner …); the pool is
   unchanged`. The batch is `failed-local`.

Observed: the entry stays `green` in the pool. Every further `go` repeats
the same failed assembly. `git land run` with the commit trigger above its
limit (`commits 2/1`) did nothing in six iterations and wrote nothing to
`runner.log`: no retry (good, no loop that burns Docker time), but also no
event that says a branch is stuck. Nothing reaches GitHub.

Expected: the plan's rule for unknown ("goes to GitHub the regular way")
applied to this case too, or at least a hold with a reason on the entry and
an event in `runner.log`. With `unknown_joins_batch = true` the batch goes
out (run 4b), so the switch is a workaround. Suspected place:
`src/batch/assemble.rs`, the "final run unknown twice" branch, and what the
orchestration does with its members.

### D6: the preflight list of `git land skips`

`preflight_unknowns` (`src/learning/mod.rs`) shows a job when its newest row
in `learning_job_outcomes` is a preflight unknown. On the demo repo that
flips with every branch: after a check of `needs-github` both jobs are
listed, after a check of any other branch (where they are skipped) the list
is empty again. Asserted as the current behaviour in run 8a. Related:
`git land check` (the direct command) is not recorded at all, only checks
that went through the queue are; the report and `skips` do not see them.

## Expectations that changed with the fix rounds

The script was written against the binary of 16:05 and run again from
scratch against the one of 17:33. Three expectations had to follow; in each
case the tool's new behaviour is the intended one.

| Expectation of the first version | Now | Who was wrong |
|---|---|---|
| Batch PR body of four ok branches says "Not verified locally: nothing" | lists `test-macos` and `integration` (skipped locally) as not verified locally | the old text; the new one is honest, see D3 for what is still unclear in it |
| After the third check of `needs-github` the branch may get one more commit without consequences | `git land work` checks a queued branch again when it moved | the script (it committed after the last check) |
| `doctor` is all `ok` | one `warn`: "the URL of remote `origin` does not name a repository (owner/name): jobs that read github.repository in a condition are unknown" | nobody: a bare repo on disk has no owner/name; the demo workflow reads no repository context, so no verdict changed |

Everything else held unchanged: verdicts, triggers, the gate (the hook is
installed by the same copied binary that runs the commands, as the new
precondition `HookStatus::installed()` requires), auto-merge (the stand-in
is scripted with the real job names and workflow `CI`), bisect, drift,
report.

## Run 1: verdicts

Done: `git land init`, `git land doctor`, then `git land check <branch>` and
`git land check <branch> --json` for the ten prepared branches and
`develop`.

| Branch | Expected | Observed | Exit |
|---|---|---|---|
| `ok-1` … `ok-4`, `conflict-a/b`, `clash-a/b`, `develop` | green | green: 5 jobs green, `test-macos` and `integration` skipped (not-applicable) | 0 |
| `broken-test` | red | red: `CI / test-python`, step `Test pylib` | 1 |
| `needs-github` | unknown | unknown: `test-macos` unsupported-runner, `integration` missing-secret, the other five green | 2 |

Also asserted: the second call is a cache hit (`"cached": true`, same log,
11 `act` logs for 22 checks); local refs, the remote, HEAD, the working tree
and the worktree list are unchanged; no scratch checkout is left; no `gh pr`
call. The log of `broken-test` contains
`AssertionError: 'hello...' != 'hello wo...'`.

Things worth knowing:

- With the default `act.if_skipped = "unknown"` every branch is unknown
  (asserted). The demo config sets `"not-applicable"`.
- For that setting the engine starts `act` with `-v`, because the debug line
  `Skipping job 'test-macos' due to '…'` is the only evidence of the skip.
  A check log is 230 to 270 kB.
- `git land doctor` with the default config calls the real `gh` (`--version`
  and the local auth state). The script sets `handoff.gh_binary` before the
  first command.

## Run 2: batch

Done, each in a fresh repo: (a) triggers off, `add` ok-1..4, `work`,
`go --dry-run`, `go`, merge by hand through the stand-in, `go`;
(b) commits trigger; (c) lines trigger; (d) time trigger with
`GIT_LAND_NOW` at T, T+58 min, T+1 h 1 min.

Observed, all asserted:

- Dry run: final real `act` run green, "would be ready: 4 branches", the
  remote's refs identical before and after, queue and pool identical, no
  `gh pr` call. It leaves the local branch `land/batch-<n>` and a `dry-run`
  line in `status` (as its output says).
- `go`: one `land/batch-<n>` branch on the remote, no agent branch, exactly
  one `gh pr create` (base `develop`), body lists the four branches (and
  the two gated jobs as "not verified locally", see D3). With
  `auto_merge = false`: "green on GitHub, waiting for a person to merge";
  after `gh pr merge` the next step lands the four entries. `develop` on
  the remote is a merge commit that contains all four branch tips.
- Commits trigger fires inside `git land work` at 7/6, lines at 215/200; the
  batch is assembled and verified there, `work` hands nothing off, the next
  `go` (or `run --once`) sends it. Time trigger: nothing at T+58 min, fires
  at T+1 h 1 min in `git land run --once`.
- `git land go` with an empty pool exits 1 ("nothing to batch") and still
  runs the handoff step. That is documented; scripts must not read the 1 as
  a failure.

## Run 3: red

Done: `add broken-test` and `ok-1`, `work`, `go`; read
`git land status agent/broken-test --json`; apply the documented fix from a
linked worktree; `add`, `work`, `go`.

Observed, asserted: `broken-test` is red and held; the batch contains only
`ok-1`; nothing named `broken-test` is on the remote, in any `gh` call or in
the PR body. The status JSON has `failing_job: ci.yml/test-python`,
`failing_step: Test pylib`, `log_path`, and a `hint` with the next command.
After the fix the branch is re-queued ("was red at …"), green, and lands in
batch 2.

Is the report good enough for an agent? Yes, with one more step than
necessary. The JSON names job, step and log, not the failure itself. The
log does contain it (`FAIL: test_truncate_keeps_width_characters_of_the_text`
and the `AssertionError` line), but as one JSON line among about 850 in a
230 kB file; an agent has to `grep` for the step name or for `raw_output`.
An excerpt of the failing step's output in the status JSON would save that.
Not a defect, a suggestion.

## Run 4: unknown

(a) Default: `needs-github` is pushed under its own name, one PR with the
label `land:unverified-locally` (the label is created first), the body has
"Not judged locally" with both reasons. The tool waits until GitHub has
answered for all seven jobs; then merged and landed (`auto_merge = true`).

(b) `unknown_joins_batch = true`: `needs-github` and `ok-1` are pooled
together, one PR from `land/batch-1`, no agent branch pushed. `go` prints
"not verified locally: CI / test-macos, CI / integration"; the body says
"Not verified locally: 2 jobs", "GitHub's run is the only check for these
jobs", lists both with reason and marks the branch "locally unknown".

Caveat for the stand-in script: when it does not report the two unjudged
jobs, the PR stays "GitHub is still checking" for ever. That is the right
behaviour and an easy mistake in a script.

## Run 5: conflict and clash

Done: all eight green branches queued, `work`, `go`.

Observed, asserted: `conflict-b` dropped as conflict ("merge conflict when
merged after …, agent/conflict-a, …" with the two files), `clash-b` named
by bisect ("fails in combination with …, agent/clash-a: green alone, red
when merged after them", job and step), the other six land in one PR, the
PR body has the "Dropped from this batch" section. Which of each pair is
hit depends on pool order, as the demo README says; the script asserts
"exactly one, and its reason names the partner".

Bisect cost: 5 real `act` runs for 7 merged branches: the final run (red),
three halving rounds (3, 5, 6 branches, all green), one run that confirms
the full set is still red (not from the cache, on purpose), then the
6-branch result is reused for the new batch. `bisect: 4 rounds`, limit 8.

## Run 6: gate

After `git land init`: `git push origin agent/ok-1` exits 1 with

```
git-land: push to `origin` blocked by the pre-push gate. Nothing was sent.
  refs/heads/agent/ok-1 (03e4e00): no handoff is recorded for this branch; run `git land add agent/ok-1` and let git land check and send it
```

Nothing reaches the remote. The tool's own pushes (batch branch, regular
branch) pass the hook. `git push --no-verify origin agent/ok-2` gets
through: the hook is a guard rail, the lock is on the server and cannot be
tested with a bare repository.

## Run 7: automation

Done (`demo/e2e-local.sh --runner`): `git land run` as a child process with
`watch.branches = ["agent/auto-*"]`, `settle_seconds = 3`,
`poll_seconds = 2`, `max_commits = 3`. Three commits on three new branches,
each from its own linked worktree. Then a fourth branch with a 40 s test
and SIGTERM in the middle of its check.

Observed, asserted: pickup after the settle time, two checks at a time
prepared, batch closed by the commits trigger, one PR, merged, three entries
landed, 22 s after the last commit on a quiet machine (124 s in the final
run under load). The main
checkout stays clean on `develop`; branches outside the pattern are not
touched; a second `git land run` is refused with the first one's pid.
SIGTERM during the slow check: exit 0 after 3 s, no `act` process, no
`act-CI-*` container in `docker ps -a`, no scratch checkout, the entry is
`queued` again. `runner.log` has `stopping signal=SIGTERM`, `requeue …
reason="the runner was stopped during its check"`, `stop reason=SIGTERM
act_stopped=1 requeued=1`, and no error line.

Not done: `git land run --install` (no service was installed or loaded).

Note: with the demo's own `watch.branches = ["agent/*"]` the runner picks up
all ten prepared branches at once. That works, but `needs-github` then
lands and changes `develop` (see D5), so the script uses its own pattern.

## Run 8: learning

**Does the unrunnable job reach the skip list?** No, and that is what the
code says it should do. `test-macos` (no image for the label) and
`integration` (secret not provided) are decided by preflight from the
workflow file; they never reach `act`, so there is no Docker time to save
and `src/learning/skips.rs` does not count them. After three unknown checks
of `needs-github` at three commits the skip list is empty (asserted);
`git land skips` shows both jobs under "preflight" instead, until a branch
is checked on which they do not apply (D6). The other report of the
learning engineer also holds: when one job of a check is known to be
unknown and others still have to run, `act` is started for the whole check
(asserted in 8b: a fresh check with `test-python` demoted still makes one
`act` run). Only a check in which every job is unknown beforehand skips
Docker.

A job would reach the skip list only when `act` really runs it and it comes
back unknown for a reason about the job (an act limitation, for example the
artifact actions). The demo repo has no such job, so the path "listed after
`skip_after` observations" was not exercised with real `act`.

**Drift.** Done: batch of ok-1 and ok-2 locally green, the stand-in answers
`test-python: FAILURE` on the batch PR; `git land retry 1`; same answer.

Observed, asserted: "drift: job `test-python` was green locally and failed
on GitHub (batch 1)", members held, nothing merged; no demotion after one
event; after the second, `git land skips` shows
`ci.yml/test-python  drift  green locally but red on GitHub 2 times (batches
1, 2)`; the next check of `ok-3` is unknown (exit 2) **from the cache**,
with `preflight-override` on `test-python`; a fresh check of `ok-4` too;
`git land skips clear test-python` lifts it and `ok-3` is green again from
the cache. The report then counts 2 drift events, 0 unmatched.

Caveat for scripts: the stand-in's default workflow name is `ci`, this
repo's is `CI`. With the default the failure is "unmatched", no drift is
recorded and no agreement either. Real `gh` reports the workflow's `name:`.

## Run 9: report

Done by hand, then compared (all asserted): three queued checks (`ok-1`
green, `broken-test` red, `needs-github` unknown), batch 1 with `ok-1`, a
regular PR for `needs-github`, the fix, a fourth check (green), batch 2.

| Figure | By hand | Report |
|---|---|---|
| checks / green / red / unknown | 4 / 2 / 1 / 1 | 4 / 2 / 1 / 1 |
| batches sent, branches in them | 2, 2 | 2, 2 (both manual) |
| GitHub runs that would have started | 4 | 4 |
| started | 2 batch PRs + 1 regular PR | 3 |
| avoided | 1 | 1 |
| reds caught locally | 1 | 1 |
| minutes saved | 1 run × 5 min (5 scripted checks of 60 s) | 5.0 |
| `test-macos`: judged / unknown | 1 / 1 | 1 / 1 |
| `test-python`: checks / red | 4 / 1 | 4 / 1 |

The numbers add up. What the report does not count, by its own
documentation: direct `git land check` calls; the `act` time of bisect and
confirmation runs ("plus N batch runs without a stored duration"). Before
D2 was fixed, "branch checks" was more than twice the real `act` time.

"Matches GitHub's usage page" cannot be checked locally.

## Robustness

| Probe | Observed |
|---|---|
| `DOCKER_HOST=unix:///nonexistent git land check` | unknown, exit 2, the five runnable jobs `infra-docker-unavailable` with `infrastructure: true`; `doctor` fails on docker; the next check with Docker back runs for real (not cached). Asserted. |
| Two `git land check` at once, different branches | both green, each from a real run, the two `act` runs do not overlap in time (machine lock). Asserted. |
| SIGTERM to `git land run` during a check | clean, see run 7. |
| SIGINT / SIGTERM to `git land check`, `work` | D1. |
| A provided secret and `-v` | `act.secrets_file` with `DEMO_API_TOKEN`: `integration` runs and is green; the value does not appear in the 266 kB log (one probe, this job only). |
| `git land doctor` on the demo repo | exit 0. `ok`: git, docker, act, image for `ubuntu-latest`, token blanked, gh, hook, "1 workflow file(s); a batch starts at most one run per workflow". One `warn`: the remote's URL names no repository (a path on disk). |
| First push after `git land init` | Stalled for 10 to 55 s on this host: `/bin/sh .git/hooks/pre-push` sat in `_dyld_start` before running a single line (sampled), the second execution took 0.04 s. That is macOS assessing a newly written executable while the host was saturated, not the tool; it explains single `go` timings of about a minute in some runs. |

## Timings

The host was shared with a full `cargo test` run of another engineer for
most of the session (load average 30 to 60 on 18 cores). The "quiet" column
is from the minutes when it was below 10.

| Stage | Best seen (load below 10) | Final scripted run (load 15 to 40) | Worst seen (load above 40) |
|---|---|---|---|
| one `act` run of the five jobs (log header) | 1.3 s | 2 to 4 s | 8 s |
| `git land check <branch>`, uncached | 2.0 s | 3 to 27 s | 40 s |
| `git land check <branch>`, cached | 0.2 s | – | – |
| 4 branches through `git land work` | – | 14.8 s | 25 s |
| 4 checks + batch assembly + final run (trigger inside `work`) | 7.9 s | 19 to 22 s | 28 s |
| `go --dry-run`, 4 branches, one final run | 3.1 s | 6.2 s | 11.7 s |
| `go`, 4 branches: final run (cached after the dry run), push, PR | 8.9 s | 11.4 s | 60 s (hook stall, see Robustness) |
| 8 branches through `git land work` | 11.8 s | 11.8 s | 55 s |
| `go`, 8 branches: conflict, red final run, bisect (5 `act` runs), PR, merge | 27 s | 48 s | 65 s |
| two `check` at once | 3.5 s | 3.5 s | 43 s |
| runner: last commit → landed (3 branches, settle 3 s, poll 2 s) | 22 s | 124 s | – |
| runner: SIGTERM during a check → exit | 1.1 s | 7.5 s | – |

The spread is the host, not the tool: the same stage differs by a factor of
ten between a quiet minute and a saturated one, and the machine lock makes
this repo wait for `act` runs of other repositories on the same machine.

Of the 27 s of the bisect `go`, about 10 s are `act` (five runs of about
2 s); the rest is scratch checkouts, merges, the push and five `gh` calls
(the stand-in is a Python script).

"Fast enough" on this repo, on a machine that is not saturated, therefore
means: a branch has its verdict 2 to 3 s after it is picked up, a batch of
four leaves the machine in under 10 s, and a clash among seven branches
costs half a minute.

## Real act against the findings note

No classification differed from `notes/act-findings.md`. Differences in the
surroundings:

1. **`-v` is in use.** The note says "not `-v`". The engine adds it when
   `if_skipped = "not-applicable"` and a job has an `if:`, because the debug
   line is the only evidence that `act` skipped the job. Cost: six times the
   log size. The open point of the note ("whether `-v` prints secret
   values") was probed once: it did not.
2. **Docker down.** The message now starts with `unable to determine if
   image already exists for image 'python:3.12-slim' ():` before `failed to
   connect to the docker API at …`. The substring rule still matches.
3. **`act` whose parent dies** keeps running to the end of its jobs and
   removes its containers then (`--rm`). The note only covers SIGTERM and
   SIGKILL to `act` itself. This is what makes D1 visible.
4. **The collision is machine-wide in practice.** During the session
   another process on the host ran `act` for another repository
   (`act-RGreview-…` containers), and the machine lock
   (`~/Library/Caches/git-land/act.lock`) made checks of this repo wait for
   checks of other repos. That is the intended behaviour and the main
   source of the spread in the timings.
5. **Real jobs instead of `echo`.** Five jobs with real Python and Node
   test suites in `container:` images take 1.3 to 3.4 s per invocation; the
   note measured 1.9 s for eight trivial jobs.
6. **A missing secret, provided.** With `act.secrets_file` the `integration`
   job is no longer preflight-unknown, runs and passes; as the demo README
   observed with plain `act -s`.

## Not validated locally, and why

- Real GitHub: that one batch push starts exactly one run, branch
  protection and auto-merge as GitHub implements them, the label on a real
  PR, rate limits, real `gh` output formats (the stand-in mirrors gh 2.x).
- The server-side lock (run 6, second half): a bare repository has neither
  credentials nor rulesets.
- The report against GitHub's usage page (run 9).
- Drift caused by a real difference between `act` and a GitHub runner; here
  it was scripted.
- The skip list's path for a job that `act` really runs and cannot judge
  (no such job in the demo repo).
- `git land run --install` (no service may be installed here).
- `git land split` was not part of the nine runs; `retry` was used once, in
  run 8.
- Linux hosts, other `act` versions, a large repository, long-running jobs
  beyond a 40 s sleep.
- Timings on an idle machine for every stage: the host was busy most of the
  time.

## Final output of `demo/e2e-local.sh --runner`

PASS lines are left out (313 of them); per section:

| Section | Expectations held |
|---|---|
| Run 1: verdicts of every prepared branch (real act) | 89 |
| Run 2a: batch by manual go (dry run first, then real, a person merges) | 32 |
| Run 2 (commits trigger) | 10 |
| Run 2 (lines trigger) | 10 |
| Run 2 (time trigger, clock pinned with GIT_LAND_NOW) | 10 |
| Run 3: red never leaves the machine, the report is enough to fix it | 21 |
| Run 4a: unknown goes out as a regular PR | 11 |
| Run 4b: unknown_joins_batch = true | 13 |
| Run 5: conflict pair and clash pair in one batch | 18 |
| Run 6: the pre-push gate | 9 |
| Run 8a: does the unrunnable job reach the skip list? | 7 |
| Run 8b: drift (green locally, red on GitHub, twice) | 22 |
| Run 9: report against a hand count | 22 |
| Robustness: Docker down, two checks at once, an interrupted check | 13 |
| Run 7: git land run as a background child process | 26 |

```
git-land e2e, local: git-land 0.1.0, act version 0.2.89, docker 29.10.2
work directory: <scratch>

== Run 1: verdicts of every prepared branch (real act)
  TIME  check agent/ok-1 (uncached)                             15.0s
  TIME  check agent/ok-2 (uncached)                             27.0s
  TIME  check agent/ok-3 (uncached)                             24.2s
  TIME  check agent/ok-4 (uncached)                             21.8s
  TIME  check agent/conflict-a (uncached)                       21.8s
  TIME  check agent/conflict-b (uncached)                       22.0s
  TIME  check agent/clash-a (uncached)                          10.6s
  TIME  check agent/clash-b (uncached)                           4.1s
  TIME  check develop (uncached)                                 3.1s
  TIME  check agent/broken-test (uncached)                       4.1s
  TIME  check agent/needs-github (uncached)                      9.0s

== Run 2a: batch by manual go (dry run first, then real, a person merges)
  TIME  4 branch checks via work (concurrency 2, lock)          14.8s
  TIME  go --dry-run: merge 4 + final act run                    6.2s
  TIME  go: merge 4 + final act run + push + PR                 11.4s
  XFAIL PR body counts the two not-applicable jobs as skipped, not as unknown  (open defect D3)

== Run 2 (commits trigger)
  TIME  commits trigger: 4 checks + batch assembly + final run    21.7s

== Run 2 (lines trigger)
  TIME  lines trigger: 4 checks + batch assembly + final run    18.6s

== Run 2 (time trigger, clock pinned with GIT_LAND_NOW)
  TIME  time trigger: assembly + final run + handoff            10.3s

== Run 3: red never leaves the machine, the report is enough to fix it

== Run 4a: unknown goes out as a regular PR

== Run 4b: unknown_joins_batch = true

== Run 5: conflict pair and clash pair in one batch
  TIME  8 branch checks via work                                11.8s
  TIME  go: merge 8, conflict, final run, bisect, handoff       48.0s
  TIME    (act runs during that go: 5)                             0s

== Run 6: the pre-push gate

== Run 8a: does the unrunnable job reach the skip list?

== Run 8b: drift (green locally, red on GitHub, twice)

== Run 9: report against a hand count
  XFAIL a green branch whose merged result cannot be judged still reaches GitHub (regular PR) instead of staying in the pool for good  (open defect D5)

== Robustness: Docker down, two checks at once, an interrupted check
  TIME  two checks at once (serialised by the machine lock)      3.5s
  XFAIL SIGINT during `git land check`: act is stopped with it  (open defect D1)
  XFAIL SIGINT during `git land check`: no container is left running  (open defect D1)
  XFAIL SIGINT during `git land check`: the scratch checkout is removed  (open defect D1)

== Run 7: git land run as a background child process
  TIME  runner: commit -> pickup -> 3 checks -> batch -> PR -> landed   123.7s
  TIME  runner: SIGTERM during a check -> exit                   7.5s

== Timings
check agent/ok-1 (uncached)                             15.0s
check agent/ok-2 (uncached)                             27.0s
check agent/ok-3 (uncached)                             24.2s
check agent/ok-4 (uncached)                             21.8s
check agent/conflict-a (uncached)                       21.8s
check agent/conflict-b (uncached)                       22.0s
check agent/clash-a (uncached)                          10.6s
check agent/clash-b (uncached)                           4.1s
check develop (uncached)                                 3.1s
check agent/broken-test (uncached)                       4.1s
check agent/needs-github (uncached)                      9.0s
4 branch checks via work (concurrency 2, lock)          14.8s
go --dry-run: merge 4 + final act run                    6.2s
go: merge 4 + final act run + push + PR                 11.4s
commits trigger: 4 checks + batch assembly + final run    21.7s
lines trigger: 4 checks + batch assembly + final run    18.6s
time trigger: assembly + final run + handoff            10.3s
8 branch checks via work                                11.8s
go: merge 8, conflict, final run, bisect, handoff       48.0s
  (act runs during that go: 5)                             0s
two checks at once (serialised by the machine lock)      3.5s
runner: commit -> pickup -> 3 checks -> batch -> PR -> landed   123.7s
runner: SIGTERM during a check -> exit                   7.5s

RESULT: PASSED, 313 expectations held, 5 expected failures (open defects), 0 unexpected passes, 881.8s
```
