#!/usr/bin/env bash
# verify-demo-repo.sh - assert that the demo repo behaves as designed,
# WITHOUT git-land, act or Docker.
#
#   demo/verify-demo-repo.sh <target-dir>
#
# <target-dir> is the directory given to create-demo-repo.sh. Every check runs
# in a throwaway clone, with the lint/test commands of the CI workflow run
# natively (python3, node). The demo repo itself is only read: its refs and
# working tree are compared before and after.
#
# Exit code 0 when every assertion holds, 1 otherwise.

set -uo pipefail

if [ $# -ne 1 ]; then
    echo "usage: verify-demo-repo.sh <target-dir>" >&2
    exit 2
fi
TARGET=$(cd "$1" 2>/dev/null && pwd -P) || {
    echo "error: $1 is not a directory" >&2
    exit 2
}
REPO="$TARGET/repo"
ORIGIN="$TARGET/origin.git"
[ -d "$REPO/.git" ] && [ -d "$ORIGIN" ] || {
    echo "error: $TARGET does not contain repo/ and origin.git/ (run create-demo-repo.sh first)" >&2
    exit 2
}
for tool in git python3 node; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "error: $tool not found on PATH" >&2
        exit 2
    }
done

export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_SYSTEM=/dev/null
export GIT_CONFIG_NOSYSTEM=1
export GIT_TERMINAL_PROMPT=0
export GIT_AUTHOR_NAME="Demo Verifier" GIT_AUTHOR_EMAIL="verify@git-land.invalid"
export GIT_COMMITTER_NAME="Demo Verifier" GIT_COMMITTER_EMAIL="verify@git-land.invalid"
export PYTHONDONTWRITEBYTECODE=1
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE DEMO_API_TOKEN 2>/dev/null || true

WORK=$(mktemp -d "${TMPDIR:-/tmp}/git-land-demo-verify.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
CLONE="$WORK/clone"
LOG="$WORK/job.log"

PASSED=0
FAILED=0
ok() {
    PASSED=$((PASSED + 1))
    echo "  ok    $1"
}
bad() {
    FAILED=$((FAILED + 1))
    echo "  FAIL  $1"
}
# check <description> <command...>: the command must succeed.
check() {
    local what=$1
    shift
    if "$@" >/dev/null 2>&1; then ok "$what"; else bad "$what"; fi
}
# check_fails <description> <command...>: the command must fail.
check_fails() {
    local what=$1
    shift
    if "$@" >/dev/null 2>&1; then bad "$what"; else ok "$what"; fi
}
section() {
    echo
    echo "== $1"
}

JOBS="lint-python test-python lint-node test-node"
ALL_PASS="pass pass pass pass"

# run_job <job>: run one CI job natively in the clone; output goes to $LOG.
run_job() {
    case "$1" in
        lint-python) (cd "$CLONE/pylib" && python3 tools/lint.py) ;;
        test-python) (cd "$CLONE/pylib" && python3 -m unittest discover -s tests -v) ;;
        lint-node) (cd "$CLONE/nodelib" && node tools/lint.mjs) ;;
        test-node) (cd "$CLONE/nodelib" && node --test) ;;
        *) return 99 ;;
    esac >"$LOG" 2>&1
}

# expect_jobs <label> "<lint-python> <test-python> <lint-node> <test-node>"
# Each expectation is pass or fail. Checks the tree currently in the clone.
expect_jobs() {
    local label=$1 job want got
    # shellcheck disable=SC2086 # word splitting of the expectation list is intended
    set -- $2
    for job in $JOBS; do
        want=$1
        shift
        if run_job "$job"; then got=pass; else got=fail; fi
        if [ "$got" = "$want" ]; then
            ok "$label: $job ${got}es"
        else
            bad "$label: $job ${got}es, expected $want"
            sed 's/^/        | /' "$LOG" | tail -n 15
        fi
    done
}

# at <branch>: put the clone on that branch, discarding whatever was there.
at() {
    git -C "$CLONE" merge --abort >/dev/null 2>&1
    git -C "$CLONE" checkout -q -f --detach "origin/$1" && git -C "$CLONE" clean -qfdx
}
# merge_in <branch>...: merge the branches in order with merge commits, the
# way git land assembles a batch. Stops with 1 at the first conflict (which is
# aborted, leaving the clone at the last good merge).
merge_in() {
    local branch
    for branch in "$@"; do
        if ! git -C "$CLONE" merge -q --no-ff --no-edit "origin/$branch" >/dev/null 2>&1; then
            git -C "$CLONE" merge --abort >/dev/null 2>&1
            return 1
        fi
    done
}
# merged <branch>...: develop plus the given branches, merged in order.
merged() {
    at develop && merge_in "$@"
}
tree() {
    git -C "$CLONE" rev-parse 'HEAD^{tree}'
}
# merged_tree <branch>...: the same merges as merged, but only in the object
# database (git merge-tree, no checkout), which is much faster. Prints the
# resulting tree; returns 1 at the first conflict.
merged_tree() {
    local current result branch
    current=$(git -C "$CLONE" rev-parse origin/develop)
    for branch in "$@"; do
        result=$(git -C "$CLONE" merge-tree --write-tree "$current" "origin/$branch" 2>/dev/null) ||
            return 1
        current=$(git -C "$CLONE" commit-tree "$result" -p "$current" -p "origin/$branch" -m merge)
    done
    git -C "$CLONE" rev-parse "$current^{tree}"
}
repo_fingerprint() {
    git -C "$REPO" for-each-ref --format='%(objectname) %(refname)'
    git -C "$REPO" symbolic-ref HEAD
    git -C "$REPO" status --porcelain --untracked-files=all --ignored
    git -C "$REPO" worktree list --porcelain
    git -C "$ORIGIN" for-each-ref --format='%(objectname) %(refname)'
}

OK_BRANCHES="agent/ok-1 agent/ok-2 agent/ok-3 agent/ok-4"
AGENT_BRANCHES="$OK_BRANCHES agent/broken-test agent/needs-github agent/conflict-a
agent/conflict-b agent/clash-a agent/clash-b"

BEFORE=$(repo_fingerprint)
git clone -q "$REPO" "$CLONE" || {
    echo "error: could not clone $REPO" >&2
    exit 1
}

# ------------------------------------------------------------------------------
section "layout"

check "working clone is on develop" test "$(git -C "$REPO" symbolic-ref --short HEAD)" = develop
check "working tree is clean" test -z "$(git -C "$REPO" status --porcelain --untracked-files=all)"
check "origin is the local bare repo" \
    test "$(cd "$(git -C "$REPO" remote get-url origin)" && pwd -P)" = "$ORIGIN"
check "remote has exactly main, staging, develop" test \
    "$(git -C "$ORIGIN" for-each-ref --format='%(refname:short)' refs/heads | sort | tr '\n' ' ')" \
    = "develop main staging "
for branch in main staging develop; do
    check "$branch is pushed and in sync" test \
        "$(git -C "$REPO" rev-parse "$branch")" = "$(git -C "$ORIGIN" rev-parse "$branch")"
done
check "remote default branch is develop" test \
    "$(git -C "$ORIGIN" symbolic-ref --short HEAD)" = develop
check "repo-local identity is set" git -C "$REPO" config --local user.email
check ".git-land.toml is committed on develop" git -C "$REPO" cat-file -e develop:.git-land.toml
check "CI workflow is committed on develop" \
    git -C "$REPO" cat-file -e develop:.github/workflows/ci.yml
check ".actrc is committed on develop" git -C "$REPO" cat-file -e develop:.actrc
DEVELOP=$(git -C "$REPO" rev-parse develop)
for branch in $AGENT_BRANCHES; do
    check "$branch exists and starts at the tip of develop" test \
        "$(git -C "$REPO" merge-base develop "$branch" 2>/dev/null)" = "$DEVELOP"
    check_fails "$branch is not on the remote" \
        git -C "$ORIGIN" rev-parse --verify -q "refs/heads/$branch"
done
check "at least one ok branch has two or more commits" test \
    "$(git -C "$REPO" rev-list --count develop..agent/ok-2)" -ge 2

# ------------------------------------------------------------------------------
section "each branch alone"

for branch in main staging develop $OK_BRANCHES agent/needs-github \
    agent/conflict-a agent/conflict-b agent/clash-a agent/clash-b; do
    at "$branch"
    expect_jobs "$branch" "$ALL_PASS"
done

at agent/broken-test
expect_jobs "agent/broken-test" "pass fail pass pass"
run_job test-python
check "agent/broken-test: the failing test is the intended one" \
    grep -q "FAIL: test_truncate_keeps_width_characters_of_the_text" "$LOG"
check "agent/broken-test: exactly one test fails" grep -q "FAILED (failures=1)" "$LOG"
# The fix an agent is expected to make (end-to-end run 3) really turns it green.
python3 - "$CLONE/pylib/tests/test_wrap_width.py" <<'EOF'
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
path.write_text(path.read_text().replace('"hello wo..."', '"hello..."'))
EOF
expect_jobs "agent/broken-test after the documented fix" "$ALL_PASS"

# ------------------------------------------------------------------------------
section "GitHub-only jobs (gated by the detect job on macos/ and integration/)"

for branch in develop $OK_BRANCHES agent/broken-test agent/conflict-a agent/conflict-b \
    agent/clash-a agent/clash-b; do
    at "$branch"
    check_fails "$branch: no macos/ suite, test-macos does not apply" test -d "$CLONE/macos"
    check_fails "$branch: no integration/ suite, integration does not apply" \
        test -d "$CLONE/integration"
done
at agent/needs-github
check "agent/needs-github: macos/ suite present, test-macos applies" test -d "$CLONE/macos"
check "agent/needs-github: integration/ suite present, integration applies" \
    test -d "$CLONE/integration"
check_fails "agent/needs-github: integration fails without DEMO_API_TOKEN" \
    python3 "$CLONE/integration/smoke.py"
check "agent/needs-github: integration passes with DEMO_API_TOKEN" \
    env DEMO_API_TOKEN=dummy python3 "$CLONE/integration/smoke.py"
if [ "$(uname -s)" = Darwin ]; then
    check "agent/needs-github: macOS suite passes on this macOS host" \
        python3 -m unittest discover -s "$CLONE/macos"
else
    check_fails "agent/needs-github: macOS suite fails off macOS" \
        python3 -m unittest discover -s "$CLONE/macos"
fi
at agent/needs-github
git -C "$CLONE" checkout -q --detach HEAD~1
check "agent/needs-github~1: only the macOS suite (one unknown source per commit)" \
    test -d "$CLONE/macos" -a ! -d "$CLONE/integration"
for job in detect lint-python test-python lint-node test-node test-macos integration; do
    check "workflow defines job $job" \
        grep -q "^  $job:\$" "$CLONE/.github/workflows/ci.yml"
done
check "workflow has a macos-latest job" grep -q "runs-on: macos-latest" \
    "$CLONE/.github/workflows/ci.yml"
check "workflow uses secrets.DEMO_API_TOKEN" grep -q "secrets.DEMO_API_TOKEN" \
    "$CLONE/.github/workflows/ci.yml"
check_fails "workflow has no push trigger (a batch push must start one run)" \
    grep -Eq "^  push:" "$CLONE/.github/workflows/ci.yml"

# ------------------------------------------------------------------------------
section "conflict-a + conflict-b"

check_fails "develop + conflict-a + conflict-b conflicts" merged agent/conflict-a agent/conflict-b
check "the failed merge was aborted cleanly" test -z "$(git -C "$CLONE" status --porcelain)"
check_fails "develop + conflict-b + conflict-a conflicts" merged agent/conflict-b agent/conflict-a
at agent/conflict-a
git -C "$CLONE" merge --no-commit --no-ff origin/agent/conflict-b >/dev/null 2>&1
check "the conflict is in nodelib/src/greeting.js" test -n \
    "$(git -C "$CLONE" diff --name-only --diff-filter=U | grep -x nodelib/src/greeting.js)"
git -C "$CLONE" merge --abort >/dev/null 2>&1

# ------------------------------------------------------------------------------
section "clash-a + clash-b (clean merge, broken together)"

for order in "agent/clash-a agent/clash-b" "agent/clash-b agent/clash-a"; do
    # shellcheck disable=SC2086 # the order is a list of branch names
    check "develop + $order merges without conflict" merged $order
    expect_jobs "develop + $order" "pass fail pass pass"
    run_job test-python
    check "develop + $order: the failing test is the clash" \
        grep -q "FAIL: test_anchor_uses_dashes_like_github" "$LOG"
done

# ------------------------------------------------------------------------------
section "ok branches merged in every order, plus one clash branch"

# shellcheck disable=SC2086 # list of branch names
PERMUTATIONS=$(python3 -c '
import itertools, sys
for p in itertools.permutations(sys.argv[1:]):
    print(" ".join(p))
' $OK_BRANCHES)

for extra in "" agent/clash-a agent/clash-b; do
    label="ok-1..4${extra:+ + $extra}"
    first_tree=""
    clean=0
    same=1
    total=0
    while IFS= read -r order; do
        total=$((total + 1))
        # shellcheck disable=SC2086 # the order is a list of branch names
        if this_tree=$(merged_tree $order $extra); then
            clean=$((clean + 1))
            [ -n "$first_tree" ] || first_tree=$this_tree
            [ "$this_tree" = "$first_tree" ] || same=0
        fi
    done <<EOF
$PERMUTATIONS
EOF
    check "$label: all $total merge orders are conflict-free" test "$clean" -eq "$total"
    check "$label: every order gives the same tree" test "$same" -eq 1
    # One real merge with a checkout, to run the jobs on that tree.
    # shellcheck disable=SC2086 # list of branch names
    check "$label: a real git merge gives that tree too" merged $OK_BRANCHES $extra
    check "$label: tree matches" test "$(tree)" = "$first_tree"
    expect_jobs "$label" "$ALL_PASS"
done

# A clash branch merged before the ok branches must work too.
for extra in agent/clash-a agent/clash-b agent/conflict-a agent/conflict-b; do
    # shellcheck disable=SC2086 # list of branch names
    check "$extra first, then ok-1..4, merges without conflict" merged $extra $OK_BRANCHES
    expect_jobs "$extra + ok-1..4" "$ALL_PASS"
done

# ------------------------------------------------------------------------------
section "the full pool, as git land would assemble it"

# Pool order: every branch that is green alone. needs-github (unknown) and
# broken-test (red) never reach the pool.
# shellcheck disable=SC2086 # list of branch names
check "ok-1..4 + conflict-a merge cleanly" merged $OK_BRANCHES agent/conflict-a
check_fails "conflict-b is then dropped as a conflict" merge_in agent/conflict-b
check "clash-a and clash-b then merge cleanly" merge_in agent/clash-a agent/clash-b
expect_jobs "final run of the full pool" "pass fail pass pass"
# Bisect: the first half of the pool is green, so is everything up to clash-a.
# shellcheck disable=SC2086 # list of branch names
merged $OK_BRANCHES
expect_jobs "bisect, first half (ok-1..4)" "$ALL_PASS"
# shellcheck disable=SC2086 # list of branch names
merged $OK_BRANCHES agent/conflict-a agent/clash-a
expect_jobs "bisect, up to clash-a (batch without the culprit clash-b)" "$ALL_PASS"
# The mirrored pool order names the other branch.
# shellcheck disable=SC2086 # list of branch names
merged $OK_BRANCHES agent/conflict-b agent/clash-b
expect_jobs "mirrored order, batch without the culprit clash-a" "$ALL_PASS"
# With unknown_joins_batch = true, needs-github joins as well.
# shellcheck disable=SC2086 # list of branch names
check "needs-github merges cleanly into the batch" \
    merged $OK_BRANCHES agent/conflict-a agent/clash-a agent/needs-github
expect_jobs "batch including needs-github" "$ALL_PASS"

# ------------------------------------------------------------------------------
section "the demo repo was not touched"

AFTER=$(repo_fingerprint)
check "refs, HEAD, working tree and worktree list are unchanged" test "$BEFORE" = "$AFTER"

# ------------------------------------------------------------------------------
section "branches"

printf '  %-20s %-40s %7s %6s\n' branch sha commits lines
for branch in main staging develop $AGENT_BRANCHES; do
    base=develop
    case "$branch" in main | staging | develop) base=$branch ;; esac
    commits=$(git -C "$REPO" rev-list --count "$base..$branch")
    lines=$(git -C "$REPO" diff --numstat "$base...$branch" |
        awk '{ total += $1 + $2 } END { print total + 0 }')
    printf '  %-20s %-40s %7s %6s\n' "$branch" "$(git -C "$REPO" rev-parse "$branch")" \
        "$commits" "$lines"
done
echo "  (commits and lines are relative to develop: what the batch triggers count)"

echo
if [ "$FAILED" -eq 0 ]; then
    echo "verify: all $PASSED assertions hold"
    exit 0
fi
echo "verify: $FAILED of $((PASSED + FAILED)) assertions FAILED"
exit 1
