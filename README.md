<div align="center">

# 🛬 git land

**Check every branch locally. Send GitHub one PR per batch, not one per branch.**

[**Manual**](https://vincentbrand.github.io/git-land/) ·
[Get started](https://vincentbrand.github.io/git-land/getting-started.html) ·
[Step by step](https://vincentbrand.github.io/git-land/workflow.html) ·
[Known limits](https://vincentbrand.github.io/git-land/limitations.html)

![License: MIT](https://img.shields.io/badge/license-MIT-blue)
![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange)
![macOS | Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey)

</div>

```sh
brew trust --formula vincentbrand/tap/git-land   # once: Homebrew asks you to trust taps outside its own
brew install vincentbrand/tap/git-land
```

---

## What is it?

`git land` is a git subcommand that cuts your paid CI minutes when many
small pull requests each start their own run (think: a fleet of coding
agents opening a PR every few minutes).

Instead of `git push` + "open PR" for every branch, you queue branches with
`git land add`. git-land then:

1. **checks** each branch on your own machine with [`act`](https://github.com/nektos/act), in Docker;
2. **merges** the green ones into one batch and checks that batch once more;
3. **sends one PR** to your target branch (`develop` by default), so GitHub's runners run once per batch.

Every local check ends as **green**, **red** or **unknown**. *Unknown* means
`act` could not give a trustworthy answer; that work goes to GitHub the
regular way, as its own PR. Nothing is ever reported green unless it really
ran and passed.

📖 **The full manual lives at <https://vincentbrand.github.io/git-land/>**:
what it is, setup, daily use, configuration, architecture and known limits
(source in [`docs/`](docs/index.html); the design is in
[`plans/`](plans/git-land-00-overview.md)).

```
 feature/a ─┐   act ✅
 feature/b ─┼─▶ act ✅ ─▶ batch ─▶ act ✅ ─▶ 1 PR ─▶ GitHub CI runs once
 feature/c ─┤   act ❌  → fix and `git land add` again
 feature/d ─┘   act ❔  → its own regular PR
```

## Install

### Homebrew (macOS or Linux)

The formula lives in the tap
[vincentbrand/homebrew-tap](https://github.com/vincentbrand/homebrew-tap). It
builds the latest release from source and also installs `act` and `gh`. Then
give it a Docker daemon and a GitHub login:

```sh
brew trust --formula vincentbrand/tap/git-land   # once: allow this tap's formula
brew install vincentbrand/tap/git-land
brew install --cask docker-desktop && open -a Docker   # or: brew install colima docker && colima start
gh auth login
```

Update with `brew update && brew upgrade git-land`.

### Cargo

Rust 1.89+; install `act`, `gh` and Docker yourself:

```sh
cargo install --locked --git https://github.com/vincentbrand/git-land   # puts git-land in ~/.cargo/bin
# or from a checkout of the source:
cargo install --locked --path .
```

### Set up a repository

Git runs any program called `git-land` on the `PATH` as `git land`:

```sh
git land init      # default .git-land.toml, state directory, pre-push gate
git land doctor    # are git, docker, act and gh usable?
git land -h        # (git intercepts --help; use -h or `git-land --help`)
```

It works from any worktree of a repository; all worktrees share one state
directory, `<git-common-dir>/land/`.

## Daily use in 30 seconds

`git land` does not replace `git add` or `git commit`; it replaces
`git push` plus opening a pull request. No tags, no special branch names:

```sh
git switch -c feature/login-fix develop
# … edit …
git add -A && git commit -m "Fix login redirect"   # as always
git land add          # "this branch is ready": queue it (instead of git push)
git land work         # check the queue now (skip when `git land run` is up)
git land status       # green / red / unknown, the pool, batches, PRs
git land go           # send the green branches as one PR
```

- 🔴 **Red:** fix, commit, `git land add` again.
- ❔ **Unknown:** it goes to GitHub as its own PR.
- 🤖 **Hands-off:** with `git land run` running, branches matching
  `watch.branches` (`agent/*` by default) need no command at all.

A walkthrough, every command with when to use it, and scenarios are in
[Step by step & scenarios](https://vincentbrand.github.io/git-land/workflow.html).

## Commands

| Command | Purpose |
|---|---|
| `git land init` | Write a default config, create the state directory, install the pre-push gate. From then on a plain `git push` to the target remote is refused: branches reach GitHub through `git land` |
| `git land doctor` | Check that `git`, `docker`, `act` and `gh` are present and usable, that the gate is installed, and that the workflows start one run per batch |
| `git land config` | Print the effective config after defaults and overrides |
| `git land check [<branch>] [--json]` | Run the local check on one branch; exit 0 green, 1 red, 2 unknown |
| `git land add [<branch>]` | Put a branch in the queue |
| `git land remove <branch>` | Take a branch out of the queue |
| `git land status [<branch>] [--json]` | Queue, verdicts, batch pool, trigger progress, batches and their PRs |
| `git land work [--once] [--max <n>]` | Check what is queued, once. Hidden from `-h`; `git land run` does this continuously |
| `git land go [--dry-run] [--json]` | Close the batch now and hand it to GitHub: one push, one PR. Without `--dry-run` it also runs one handoff step (sends what is ready, follows open PRs). Needs `git land init` (the pre-push gate) and a logged-in `gh`. With `handoff.auto_merge` one batch is on GitHub at a time: while one is undecided the branches stay in the pool |
| `git land retry <batch>` | A batch that failed on GitHub (or whose PR was closed) is given up; its branches are checked again where they moved, assembled into a new batch with a new PR, and the old PR is closed with a pointer to it |
| `git land split <batch>` | A batch that failed on GitHub is given up; each branch goes to GitHub as its own PR (labelled `handoff.regular_label`) and the batch PR is closed with a list of them |
| `git land run [--once \| --max-iterations <n>] [--poll-ms <ms>]` | Background runner: picks up `watch.branches`, checks, batches, hands off and follows the PRs, until stopped (SIGTERM / Ctrl-C). One per repository. `--once` does one full round and exits |
| `git land run --install` / `--uninstall` | Install or remove the runner as a user service (launchd on macOS, systemd user unit on Linux) |
| `git land skips [list] [--json]` | Jobs not judged locally: the skip list (kept coming back unknown), jobs demoted for drift (green locally, red on GitHub), jobs preflight marks unknown |
| `git land skips clear <job> \| --all` | Take a job off the skip list and lift its drift demotion: tried and trusted locally again. `<job>` is `ci.yml/test`, or `test` when unambiguous |
| `git land report [--since <date>] [--json]` | Savings and reliability report: branches, batches, GitHub runs avoided, minutes and cost saved, local compute, unknown rate per job, skip list, drift |

**Exit codes:** `0` success (for `check`: green; for `go`: a batch is ready),
`1` red / no batch / doctor found a problem / push refused by the gate,
`2` unknown, `4` error, `64` bad command line.

## Running in the background

```sh
git land init          # once: config, state directory, the pre-push gate
git land run           # in a terminal, until Ctrl-C
git land run --install # or as a service that survives logout and restart
```

`git land run` is one long-running process per repository (a second one
exits with an error that names the first one's pid). It does everything by
itself:

1. **Pickup.** Local branches matching `watch.branches` (for example
   `agent/*`) are queued once their tip has been the same commit for
   `watch.settle_seconds`, so half-finished work is not checked while an
   agent is still committing. A queued branch that moves waits the same
   time again; `git land add` does not wait. Never the target branch, never
   `land/*`. A branch whose commit was already handled (green, red, landed,
   sent as a regular PR) is not queued again until it moves; a branch whose
   tip is already contained in the target is not queued at all. A deleted
   branch leaves the queue. A branch taken out with `git land remove` stays
   out until it moves to another commit or is added by hand.
2. **Check.** Queued entries are checked with `act`, `act.concurrency` at a
   time, each in its own scratch checkout. While Docker is not running
   nothing is checked and everything stays queued; it goes on by itself
   when Docker is back.
3. **Trigger.** The batch triggers are evaluated on every change and on
   every tick, so `batch.max_age_hours` fires even when nothing happens.
4. **Handoff.** Ready batches and unknown branches get their PR; open PRs
   are looked at once a minute until GitHub has answered, and every five
   minutes when only a person can move them. When GitHub refuses because
   of too many requests it is left alone for 15 minutes or more.
5. **Recovery.** On start it removes leftover scratch checkouts, ends `act`
   processes a killed runner left running, re-queues interrupted checks,
   discards half-assembled batches and resumes open PRs. It can be killed
   at any moment; no entry is lost and no batch gets a second PR.

Settings are read again on every tick: an edit of `.git-land.toml` or
`config.local.toml` applies without a restart (a file that does not parse
is logged and the previous settings stay in use, and so do they when an
old branch without `.git-land.toml` is checked out). `git land status`,
`add`, `go` and the other commands work while the runner is up.

On SIGTERM or Ctrl-C it stops cleanly: the running `act` is ended, the
interrupted branch goes back in line (the interruption does not count
against it), scratch checkouts are removed, exit code 0.

<details>
<summary><b>Log, service files and instant pickup</b></summary>

**Log.** One file, `<git-common-dir>/land/logs/runner.log`, one line per
event (`<time> <event> key=value ...`): `pickup`, `entry` (every state
change of a branch, so `state=green`, `state=red`, `state=landed`),
`batch` (`state=ready`, with the trigger that closed it), `handoff`
(`status=pr_open`, `status=merged`, with the PR's URL), `error` /
`recovered`, `start` / `stop`. A check that has been in flight for two
minutes with no `act` running gets a `waiting stage=check` line: usually
another git-land on the machine, or the leftover `act` of one that was
killed, holds the machine-wide act lock. An error that repeats is logged at
its 1st, 2nd, 4th, 8th ... occurrence and retried with a growing pause (up
to five minutes). At 5 MiB the file is renamed to `runner.log.1` and a new
one is started. The full output of every check is next to it (`check-*.log`)
for 14 days, and longer while `git land status` still points to it.

**Service.** `git land run --install` writes
`~/Library/LaunchAgents/com.git-land.<repo>.<hash>.plist` (macOS) or
`~/.config/systemd/user/git-land-<hash>.service` (Linux), one per
repository, and loads it; `--uninstall` stops and removes it. The service
runs the binary by its absolute path in the repository's main checkout,
is restarted when it fails, and gets a `PATH` with the directories where
`git`, `docker`, `act` and `gh` were found at install time; install it
again after moving one of them or the binary. What the service manager
captures of stdout and stderr is in `~/Library/Logs/git-land/<hash>/`
(macOS) or in `<git-common-dir>/land/logs/` (Linux). `--install` warns
about folders macOS protects and about variables such as `GH_TOKEN` that a
service does not get. `git land status` says whether a runner is alive.
With `GIT_LAND_SERVICE_DIR=<dir>` the file is written there and nothing is
loaded; `GIT_LAND_SERVICE_NO_LOAD=1` writes to the usual place without
calling `launchctl` / `systemctl`. Both print the command that loads it.

**Instant pickup (optional).** The runner notices a commit within
`watch.poll_seconds` plus the settle time. To queue a commit at once
instead, add a `post-commit` hook by hand; `git land init` does not
install one, because it must never slow down or fail a commit and many
repositories already have their own:

```sh
#!/bin/sh
# .git/hooks/post-commit
(git land add >/dev/null 2>&1 &)
exit 0
```

It queues the current branch whatever `watch.branches` says and without
the settle time; the watcher stays the safety net.

</details>

## Configuration

`.git-land.toml` in the repository root, committed. `git land init` writes
one with every key, its default and a comment. Every key is optional,
unknown keys are errors, and a batch trigger set to `0` is off.

Machine-specific settings go in `<git-common-dir>/land/config.local.toml`
(same format, only the keys that differ), for example:

```toml
[act]
binary = "/opt/homebrew/bin/act"
```

Every key is explained in the
[configuration chapter](https://vincentbrand.github.io/git-land/configuration.html).

## Limits of the local check

The local check is `act` in the images you configured, not GitHub. Green
means "act ran every job and it passed there". What the tool does about
the differences it knows of:

<details>
<summary><b>Show the known differences</b></summary>

- **Context that differs locally.** The check runs a generated
  `pull_request` event. Only a few `github.*` values are the same as in
  the batch's pull request on GitHub: `event_name`, `base_ref`, `ref`,
  `workflow`, `job`, `event.pull_request.base.ref` and `.draft`, and, when
  the URL of the target remote names the repository (`owner/name`),
  `repository`, `repository_owner`, `event.repository.full_name` and
  `event.pull_request.{head,base}.repo.full_name` / `head.repo.fork`. A
  job with a step `if:` on anything else (`github.actor`, labels,
  `head_ref`, ...), or that reads a `github.event.*` field the local event
  lacks, is **unknown** (`untrusted-context`), never green. So is a job
  that reads the branch name (`head_ref`, `ref_name`), that has a step
  `if:` on `env.ACT`, `runner.arch` or an `env` entry computed from such a
  value, or whose local composite action does any of this. A program or a
  script file that reads `$GITHUB_ACTOR`, `$ACT` or the event file itself
  cannot be seen.
- **History.** GitHub checks out one commit unless a job asks for
  `fetch-depth: 0`; locally the whole history is there, but no remote and
  no tags. A job whose steps run `git fetch`, `git describe`,
  `git diff HEAD^`, or read older commits without `fetch-depth: 0`, is
  unknown. Git commands inside script files are not seen.
- **Processor.** On Apple silicon jobs run on arm64 Linux, on GitHub and
  most other runners on x64. Green here does not show that x64-only code
  or images work.
- **Results belong to the tree, not the commit.** A result is kept per
  tree and settings and reused for any commit with the same content. A job
  whose steps read the history (`git log`, a diff against the base
  branch) is not kept. When a script file or a tool does the reading
  (commit-message lint, DCO), git-land cannot see it: set
  `[act] cache = false` in a repository with such jobs.
- **Flaky jobs.** When two real runs of the same tree disagree (red, then
  green, or the reverse), nothing is kept for that tree any more: every
  later check runs, and a green job that was red before is marked `flaky`.
- **One act at a time.** With `act.machine_lock` (default) checks on one
  machine wait for each other; a check that waits longer than twice the
  act timeout plus a minute gives up as unknown
  (`infra-machine-lock-timeout`) and says who holds the lock.

</details>

More in [Status & known limits](https://vincentbrand.github.io/git-land/limitations.html).

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Tests use throwaway repositories and scripted stand-ins for `act` and `gh`;
they need no network access and never touch your git config. The cache tests
ask the local Docker daemon for image ids, so Docker must be running; the
tests against real `act` are ignored by default and run with
`cargo test --test engine_real_act -- --ignored real_act`.
Setting `GIT_LAND_NOW` (unix seconds or RFC 3339) pins the tool's clock.
A long-running `git land run` reads the time from the file named by
`GIT_LAND_NOW_FILE` on every tick instead, so a test can let time pass.

## Licence

MIT, see [`LICENSE`](LICENSE).
