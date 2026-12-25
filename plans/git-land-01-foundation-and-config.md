# git land — 01 Foundation and config

## Goal

A Rust binary called `git-land` that Git picks up as `git land`, with the full command surface stubbed, a config file that is loaded and validated, and a place to keep state. No real checking yet.

## Depends on

Nothing.

## Scope

### The binary

- One Rust crate, one binary: `git-land`. On the PATH it is available as `git land`.
- Argument parsing with `clap`, errors with clear one-line messages and non-zero exit codes.
- All Git work goes through the `git` CLI (not a Git library), so behaviour matches what the user and the agents see.
- Works from any worktree of the repo. State lives under the shared Git directory (`git rev-parse --git-common-dir`), in `land/`, so every worktree sees the same queue.

### Commands

| Command | Purpose | Implemented in |
|---|---|---|
| `git land init` | Write a default config, create the state directory, install the hook | 01 (hook in 05) |
| `git land doctor` | Check that `git`, `docker` and `act` are present and usable, print versions | 01 |
| `git land config` | Print the effective config after defaults and overrides | 01 |
| `git land check [<branch>]` | Run the local check on one branch and print the verdict | 02 |
| `git land add [<branch>]` | Put a branch in the queue | 03 |
| `git land status` | Show queue, verdicts, batch pool and trigger progress | 03, 04 |
| `git land go` | Close the batch now | 04 |
| `git land run` | Background runner | 06 |
| `git land report` | Savings and reliability report | 06 |

In this plan the later commands exist, parse their arguments and answer "not implemented yet".

### Config file

`.git-land.toml` in the repo root, committed, so every agent and worktree uses the same rules. An optional local override in the state directory for machine-specific settings (for example the path to `act`).

```toml
[target]
remote = "origin"
branch = "develop"

[act]
binary = "act"            # tests point this at the stand-in
event = "pull_request"
workflows = ".github/workflows"
timeout_minutes = 30
concurrency = 2

[batch]
max_commits = 20          # whichever trigger hits first closes the batch
max_lines = 500
max_age_hours = 6
unknown_joins_batch = false

[handoff]
batch_branch_prefix = "land/batch-"
auto_merge = false

[watch]
branches = ["agent/*"]    # branches picked up automatically (plan 06)
```

- Every key has a default. A missing file means defaults.
- Unknown keys are an error, so typos do not silently change behaviour.
- A trigger set to `0` is switched off.

### State directory

`<git-common-dir>/land/` with:

- `state.db` — queue, verdicts, batches, learning data (SQLite)
- `logs/` — full `act` output per check
- `worktrees/` — scratch worktrees (plan 03)
- `lock` — one writer at a time

## Out of scope

Running `act`, queueing, batching, pushing.

## Steps

1. Crate skeleton, `clap` command tree, shared error type.
2. Repo discovery: find the repo root and the common Git directory from any worktree.
3. Config: types, defaults, load, merge local override, validate.
4. State directory creation and locking.
5. `init`, `doctor`, `config`.
6. Test helper that builds a throwaway git repo with branches and worktrees. Every later plan reuses it.

## Testing

- Unit tests for config parsing, defaults, validation errors.
- Integration tests against throwaway repos: `init` from the main checkout and from a linked worktree gives the same state directory.
- `doctor` with tools present and missing.

## Done when

- `git land` shows help, `git land init` produces a valid config, `git land doctor` reports the toolchain.
- Running from two different worktrees of the same repo uses one shared state directory.
- CI for the tool itself is green (and, fittingly, cheap).
