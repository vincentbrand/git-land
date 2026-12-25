# git land — 03 Queue and isolation

## Goal

Many branches from many agents get checked, in order, without touching any agent's worktree. Each branch ends with a stored verdict.

## Depends on

01, 02.

## Scope

### Queue

`git land add [<branch>]` records a branch at its current commit.

Entry states:

```
queued ──► checking ──► green ──► batched ──► landed
                    ├─► red      (held, reported)
                    └─► unknown  (regular path, plan 05)
```

Rules:

- An entry is tied to a commit SHA. If the branch moves, the old verdict is stale and the entry goes back to `queued` at the new commit.
- Adding a branch that is already queued at the same commit does nothing.
- Red entries stay in the queue as held. When the agent pushes a fix to the branch and re-adds it, it is checked again.
- `git land remove <branch>` takes an entry out.
- `git land status` lists entries with state, verdict, reason and age.

### Isolation

Agents keep working while their branch is checked, so the check must never run in their worktree.

- For each check, create a scratch worktree under `land/worktrees/` at the exact commit (`git worktree add --detach`).
- Run the verdict engine there.
- Remove the scratch worktree afterwards, also after a crash (clean up leftovers at start).
- No checkout, stash or reset ever happens in a worktree the tool did not create.
- The tool never changes an agent's branch. It only reads the commit.

### Worker

- `git land work` (internal, used by the runner in plan 06) takes the next queued entry, checks it, stores the verdict.
- Up to `act.concurrency` checks in parallel. Each gets its own scratch worktree, and its own container names so parallel `act` runs do not collide.
- One state lock so several agents calling `git land add` at the same time cannot corrupt the queue.

### Reporting red

A red branch is not pushed. The verdict, failing job, failing step and the path to the log are stored and shown by `git land status <branch>`, with `--json` so the owning agent can read it and fix the branch.

## Out of scope

Triggers, merging, pushing, automatic pickup of branches (plan 06).

## Steps

1. Queue tables and state transitions.
2. `add`, `remove`, `status`.
3. Scratch worktree lifecycle and crash cleanup.
4. Worker loop with concurrency limit.
5. Stale detection when a branch moves.
6. Red report output.

## Testing

All with throwaway repos and the stand-in for `act`:

- Ten branches queued, mixed scenarios, each ends in the expected state.
- A file edited and uncommitted in an agent worktree is untouched after its branch is checked.
- Branch moves during a check: the result is discarded, the entry is re-queued.
- Two `add` calls at the same moment produce one consistent queue.
- Kill the worker mid-check: next start cleans the scratch worktree and re-queues the entry.

## Done when

- Many branches can be queued and checked in parallel with correct stored verdicts.
- No test can detect any change in an agent worktree or branch.
