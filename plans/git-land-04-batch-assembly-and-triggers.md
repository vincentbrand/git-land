# git land — 04 Batch assembly and triggers

## Goal

Green branches collect in a pool. When a trigger fires, the pool is merged locally into one integration branch, checked once more, and marked ready for handoff. Nothing is pushed in this plan.

## Depends on

01, 02, 03.

## Scope

### Batch pool

Every entry in state `green` is in the pool, ordered by when it turned green.

### Triggers

All triggers are live at once. Whichever hits first closes the batch.

| Trigger | Setting | Default | Counts |
|---|---|---|---|
| Commits | `batch.max_commits` | 20 | Commits in pooled branches not yet in `develop` |
| Lines | `batch.max_lines` | 500 | Added plus deleted lines of pooled branches against `develop` |
| Time | `batch.max_age_hours` | 6 | Age of the oldest pooled entry |
| Manual | `git land go` | — | Closes the batch now |

- A trigger set to `0` is off.
- An empty pool never closes a batch.
- `git land status` shows progress toward each trigger.
- A time-of-day option ("once a day at 18:00") can be added as a fourth setting if the interval is not enough.

### Assembly

1. Fetch the target branch (`origin/develop`).
2. Create the integration branch `land/batch-<id>` from it, in a scratch worktree.
3. Merge the pooled branches in pool order, each with a merge commit.
4. If a merge conflicts: abort that merge, drop that branch from this batch, mark it `conflict` (held and reported like red, the agent rebases and re-queues). Continue with the rest.
5. Run the verdict engine on the merged result. This is the final local run.

A pooled branch whose base is far behind `develop` is still merged as is. Each branch was green on its own commit; the final run is what proves the combination.

### Final run outcome

| Final run | Action |
|---|---|
| Green | Batch is `ready`. Entries move to `batched`. Plan 05 takes over. |
| Red | Bisect. |
| Unknown | Retry once. If still unknown, discard the integration branch, leave the pool intact, report. Jobs already known as unknown (when `unknown_joins_batch` is on) do not count here. |

### Bisect

Every branch was green alone, so a red final run means two or more branches break each other, or a branch breaks against the new `develop`.

1. Split the batch in half, in order.
2. Assemble and check the first half.
3. Green → the problem needs something from the second half; add branches from the second half until it turns red. Red → recurse into the first half.
4. The branch whose addition turns the run red is the culprit. Mark it `red` with the reason "fails in combination", and name the branches it was combined with.
5. Reassemble without it and run the final check again.

Limits: a maximum number of bisect rounds per batch. When the limit is hit, hand off the largest green subset and hold the rest.

Verdicts for intermediate combinations are cached by the merged tree, so repeated combinations cost nothing.

### Dry run

`git land go --dry-run` does everything above and stops: it prints what the batch would contain, the final verdict and what would be dropped. The integration branch is kept locally for inspection and nothing is pushed.

## Out of scope

Pushing, PRs, the hook, background scheduling of trigger checks (plan 06 calls the trigger evaluation on a timer; here it runs on `add`, on a finished check and on `go`).

## Steps

1. Pool view and trigger evaluation, shown in `status`.
2. Integration branch assembly with conflict handling.
3. Final run and outcome handling.
4. Bisect with caching and limits.
5. `go` and `go --dry-run`.

## Testing

Throwaway repos and the stand-in, with scenarios keyed on the merged content:

- Each trigger fires alone at its threshold; with all three set, the first one wins.
- Five green branches, clean merge, final green → batch ready.
- One conflicting branch → dropped, the other four form the batch.
- Two branches green alone and red together → bisect names one, the batch continues without it.
- Final run unknown twice → pool intact, nothing lost.
- `--dry-run` leaves remotes untouched.

## Reality check (optional)

After this plan, `git land go --dry-run` on an existing repo shows a real batch being assembled and checked without anything leaving the machine.

## Done when

- A pool of green branches turns into one verified integration branch on any of the triggers.
- A failing combination is isolated automatically and the rest of the batch survives.
