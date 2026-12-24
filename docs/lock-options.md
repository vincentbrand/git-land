# The push gate and the two real locks

`git land init` installs a `pre-push` hook. It lets a push through only when git land has recorded it as a handoff: a batch branch, or a regular-path branch, at that exact commit. Everything else is refused with a message that points to `git land add`.

## Why the hook alone is not a lock

- `git push --no-verify` skips every pre-push hook. Coding agents use that flag.
- The hook is a file in the local repository. Whoever can push can also delete or edit it, set `core.hooksPath` to an empty directory, or push from a fresh clone that has no hook.
- The records the hook trusts live in the same repository (`<git-common-dir>/land/state.db`). Whoever can write there can record a handoff.

So the hook stops honest mistakes, quickly and with a clear message. It does not stop anything that wants to get past it. For that, pick one of the two locks below, or both. Keep the hook in either case.

## What the hook allows

| Push | Result |
|---|---|
| A branch to the target remote, recorded as a handoff at that commit, handoff still open | allowed |
| The same branch at any other commit ("the branch moved") | blocked |
| Any branch without a record, under any local name or refspec | blocked |
| The target branch itself (`develop`) | blocked, always |
| Deleting a branch or tag | blocked |
| A new tag whose commit is already on the remote (as last fetched) | allowed |
| A tag on a commit that is not on the remote, or moving a tag | blocked |
| Any other ref (`refs/notes/*`, ...) | blocked |
| Anything to another remote | blocked, unless exempted |

"Target remote" is `target.remote` from `.git-land.toml`, recognised by name or by URL. A second remote with the same URL, or `git push <url>`, is the target remote too.

A remote that is not a road to GitHub (a backup, a personal mirror) is exempted with

```sh
git config --add land.allowRemote backup
```

One bad ref blocks the whole push. Any error while judging (unreadable state, broken config, git-land not found) blocks the push as well.

### An existing pre-push hook

`git land init` never overwrites, renames or edits a pre-push hook it did not write (husky, lefthook, a team script). It stops with an error and the gate is not active. Add this line to the existing hook, before anything else that reads the hook's input, and run `git land init` again:

```sh
git-land hook pre-push "$@" || exit 1
```

`git land doctor` shows whether the gate is installed, outdated, chained or missing. With a relative `core.hooksPath` (for example `.husky`) the hook covers one worktree only; doctor warns about that.

## Lock 1: agents have no push credentials

Only the `git land` process can push. Strongest option; nothing on GitHub has to change.

1. Create a credential that can push and open PRs, used by nothing else: a fine-grained personal access token or a GitHub App installation token limited to this repository, with **Contents: read and write** and **Pull requests: read and write**. Add **Workflows: read and write** only if batches may change files under `.github/workflows`.
2. Give it to the `git land run` process only, for example in the service's environment:

   ```sh
   export GH_TOKEN=github_pat_...   # read by gh
   gh auth setup-git                # makes git use gh's credential for github.com
   ```

   Run the service under its own user account, or at least with its own `HOME`, so its `gh` login and credential helper are not the agents'.
3. Take push access away from the agents' environment. Any one of these, checked with `git push --dry-run origin HEAD:refs/heads/lock-test` from an agent's shell (it must fail to authenticate):
   - no `GH_TOKEN` / `GITHUB_TOKEN`, no `gh auth login`, no credential helper and no SSH key that GitHub accepts for writing; or
   - a **read-only** credential: a deploy key without write access, or a fine-grained token with **Contents: read-only**.
4. Agents keep full local access: they commit in their worktrees and run `git land add`. They never need the network to hand work over.

Trade-off: the agents' environment has to be set up this way and kept this way. An agent that can read the service's token (same user, same keychain, same `HOME`) has the token.

## Lock 2: a GitHub ruleset

GitHub refuses the pushes server-side, whatever happens locally. Needs admin rights on the repository; rulesets on private repositories need a paid plan.

Use a dedicated identity for git land (a machine user or a GitHub App). Then, under **Settings → Rules → Rulesets**:

1. **Ruleset "only git land creates branches"**
   - Target: all branches (`~ALL`), excluding `develop`, `staging` and `main` (a merged PR is an update of its base branch, and those are covered by the second ruleset).
   - Rules: **Restrict creations**, **Restrict updates**, **Restrict deletions**.
   - Bypass list: the git land identity only (and repository admins, if people must still be able to act by hand).

   Agents share no bypass, so no agent push creates or moves any branch, whether it is `agent/*`, `land/batch-*` or anything else. The regular path pushes branches under their own names, which is why this is done with a bypass actor and not with a name pattern.
2. **Ruleset "target branches take PRs only"**
   - Target: `develop`, `staging`, `main`.
   - Rules: **Require a pull request before merging**, **Require status checks to pass** (name the jobs of your CI workflow), **Block force pushes**, **Restrict deletions**.
   - No bypass for the git land identity: it merges through PRs like everyone else.

   Required status checks are also what makes `handoff.auto_merge = true` work: GitHub only accepts auto-merge on a branch that requires something, and "Allow auto-merge" has to be switched on in the repository settings.
3. If tags start workflows in your repository, add a tag ruleset with **Restrict creations** as well.

Check it from an agent's shell: `git push --no-verify origin HEAD:refs/heads/agent/lock-test` must be rejected by GitHub ("push declined due to repository rule violations").

Trade-off: depends on the plan and on admin permissions; people who push by hand need a bypass or have to go through git land too.

## Both

Lock 1 keeps agents from pushing at all; lock 2 covers the day a token leaks into an agent's environment. With either lock in place, the hook remains what tells an agent, in one line and without a round trip to GitHub, what to do instead.

## Workflow triggers

The locks stop extra pushes. Extra runs are a different matter: a workflow with `on: push` for every branch plus `on: pull_request` runs twice for each batch. `git land doctor` reads the workflow files and warns about that. The usual fix:

```yaml
on:
  pull_request:
  push:
    branches: [develop, staging, main]
```
