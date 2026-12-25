#!/usr/bin/env bash
# e2e-local.sh - plan 07's end-to-end runs against REAL act and REAL Docker,
# on freshly generated demo repos. Everything except real GitHub: the remote is
# a bare repository on disk and `gh` is the stand-in from tests/standins/gh.
#
#   demo/e2e-local.sh [--runner] [--only <n>[,<n>...]] <work-dir>
#
#   <work-dir>   scratch directory; one demo repo per scenario is generated
#                below it (and regenerated on every invocation)
#   --runner     also execute run 7 (`git land run` as a background child
#                process, never as a service)
#   --only       execute only these sections: 1 2 3 4 5 6 7 8 9 r
#                (r = robustness; 9 needs nothing else, it replays its own flow)
#
# Environment:
#   GIT_LAND_BIN   binary to test (default: the newer of target/release/git-land and
#                  target/debug/git-land of this checkout). It is COPIED to
#                  <work-dir>/bin first, so a rebuild during the run is harmless.
#
# Needs: git, python3, act 0.2.89, a running Docker daemon with the images
# python:3.12-slim and node:22-trixie-slim already pulled.
#
# Never pushes to a network remote, never calls the real gh, never touches
# global git config (GIT_CONFIG_GLOBAL=/dev/null for everything it starts).
#
# Output: one PASS/FAIL line per expectation. The first FAIL prints the output
# of the last command and exits 1. XFAIL marks an expectation that is known not
# to hold yet (an open defect, see notes/e2e-results.md); XPASS means the defect
# is gone and the marker should be removed. Neither fails the script.

set -uo pipefail

usage() { sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'; }

RUNNER=0
ONLY=""
WORK=""
while [ $# -gt 0 ]; do
    case "$1" in
        --runner) RUNNER=1 ;;
        --only)
            shift
            ONLY=",${1:-},"
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        -*)
            echo "error: unknown option: $1" >&2
            exit 2
            ;;
        *) WORK=$1 ;;
    esac
    shift
done
[ -n "$WORK" ] || {
    usage >&2
    exit 2
}

HERE=$(cd "$(dirname "$0")" && pwd -P)
PROJECT=$(cd "$HERE/.." && pwd -P)
GH="$PROJECT/tests/standins/gh"

for tool in git python3 act docker; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "error: $tool not found on PATH" >&2
        exit 1
    }
done
docker info >/dev/null 2>&1 || {
    echo "error: the Docker daemon is not reachable" >&2
    exit 1
}
for image in python:3.12-slim node:22-trixie-slim; do
    docker image inspect "$image" >/dev/null 2>&1 || {
        echo "error: image $image is not present; docker pull $image" >&2
        exit 1
    }
done
[ -x "$GH" ] || {
    echo "error: gh stand-in not found at $GH" >&2
    exit 1
}

BIN=${GIT_LAND_BIN:-}
if [ -z "$BIN" ]; then
    # The newest build wins: a stale release binary must never be tested
    # in place of a newer debug build (that happened once).
    for candidate in "$PROJECT/target/release/git-land" "$PROJECT/target/debug/git-land"; do
        [ -x "$candidate" ] || continue
        if [ -z "$BIN" ] || [ "$candidate" -nt "$BIN" ]; then BIN=$candidate; fi
    done
fi
echo "testing binary: $BIN ($(date -r "$BIN" '+%Y-%m-%d %H:%M:%S'))"
[ -n "$BIN" ] && [ -x "$BIN" ] || {
    echo "error: no git-land binary; run cargo build or set GIT_LAND_BIN" >&2
    exit 1
}

mkdir -p "$WORK"
WORK=$(cd "$WORK" && pwd -P)
case "$WORK" in
    "$PROJECT" | "$PROJECT"/*)
        echo "error: the work directory must be outside the project checkout" >&2
        exit 1
        ;;
esac
mkdir -p "$WORK/bin"
if [ "$BIN" != "$WORK/bin/git-land" ]; then
    cp "$BIN" "$WORK/bin/git-land.new" && mv -f "$WORK/bin/git-land.new" "$WORK/bin/git-land"
fi
export PATH="$WORK/bin:$PATH"

# Hermetic git: the user's and the machine's config are neither read nor written.
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_TERMINAL_PROMPT=0
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_LAND_NOW GIT_LAND_NOW_FILE 2>/dev/null || true

# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------

PASSES=0
XFAILS=0
XPASSES=0
OUT=""
RC=0
D=""
TIMINGS="$WORK/timings.txt"
: >"$TIMINGS"

now() { python3 -c 'import time; print("%.3f" % time.time())'; }
since() { python3 -c 'import sys, time; print("%.1f" % (time.time() - float(sys.argv[1])))' "$1"; }
timing() { printf '%-52s %7ss\n' "$1" "$2" | tee -a "$TIMINGS" | sed 's/^/  TIME  /'; }

pass() {
    PASSES=$((PASSES + 1))
    echo "  PASS  $1"
}
fail() {
    echo "  FAIL  $1"
    echo "------ last command: exit $RC, output:"
    printf '%s\n' "$OUT" | tail -60
    echo "------ demo repo: $D"
    echo
    echo "RESULT: FAILED after $PASSES passed expectations"
    exit 1
}
# xfail <defect> <description> <command...>: an expectation an open defect breaks.
xfail() {
    local defect=$1 text=$2
    shift 2
    if "$@" >/dev/null 2>&1; then
        XPASSES=$((XPASSES + 1))
        echo "  XPASS $text  (defect $defect seems fixed: turn this into a plain check)"
    else
        XFAILS=$((XFAILS + 1))
        echo "  XFAIL $text  (open defect $defect)"
    fi
}

in_demo() {
    case "$PWD" in
        "$WORK"/*) ;;
        *)
            echo "internal error: not inside the work directory: $PWD" >&2
            exit 1
            ;;
    esac
}
# run <command...>: output into OUT (stdout+stderr), exit code into RC.
run() {
    in_demo
    OUT=$("$@" 2>&1)
    RC=$?
}
# run_out: like run, but stderr is dropped (for --json).
run_out() {
    in_demo
    OUT=$("$@" 2>/dev/null)
    RC=$?
}
gl() { git-land "$@"; }

expect_rc() { [ "$RC" -eq "$1" ] && pass "$2 (exit $1)" || fail "$2: expected exit $1, got $RC"; }
expect_has() { case "$OUT" in *"$1"*) pass "$2" ;; *) fail "$2: output lacks \`$1\`" ;; esac }
expect_lacks() { case "$OUT" in *"$1"*) fail "$2: output contains \`$1\`" ;; *) pass "$2" ;; esac }
# check <description> <command...>
check() {
    local text=$1
    shift
    if "$@" >/dev/null 2>&1; then pass "$text"; else
        OUT="(check command: $*)"
        fail "$text"
    fi
}
# py <expression over d> : evaluate against the JSON in OUT; exit 0 when truthy.
py() {
    printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
sys.exit(0 if eval(sys.argv[1]) else 1)' "$1"
}
# pyv <expression>: print the value.
pyv() {
    printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
print(eval(sys.argv[1]))' "$1"
}
expect_json() { py "$1" && pass "$2" || fail "$2: JSON does not satisfy \`$1\`"; }

JOBS5="detect lint-python test-python lint-node test-node"
JOBS7="$JOBS5 test-macos integration"
# poll <failing job or ''> <jobs...>: one poll of `gh pr checks`, as real GitHub
# reports this workflow (check name = job name, workflow = "CI").
poll() {
    local failing=$1 out="" job state
    shift
    for job in "$@"; do
        state=SUCCESS
        [ "$job" = "$failing" ] && state=FAILURE
        out="$out${out:+,}{\"name\":\"$job\",\"state\":\"$state\",\"workflow\":\"CI\",\"seconds\":60}"
    done
    printf '[%s]' "$out"
}
# gh_script <rules JSON array>
gh_script() {
    printf '{"repo":"demo/awkward","remote":"%s","rules":%s}\n' "$D/origin.git" "$1" \
        >"$GH_STANDIN_DIR/script.json"
}
gh_green() {
    gh_script "[{\"head\":\"agent/needs-github\",\"checks\":[$(poll '' $JOBS7)]},{\"head\":\"*\",\"checks\":[$(poll '' $JOBS5)]}]"
}
# local_config <toml>: the machine-local override; always points gh at the stand-in.
local_config() {
    printf '%s\n\n[handoff]\ngh_binary = "%s"\n%s\n' "${1:-}" "$GH" "${2:-}" \
        >"$D/repo/.git/land/config.local.toml"
}
# fresh <name> [<toml before [handoff]>] [<handoff keys>]: new demo repo, cd into it.
fresh() {
    D="$WORK/$1"
    if [ -d "$D" ]; then
        find "$D" -mindepth 1 -maxdepth 1 ! -name origin.git ! -name repo ! -name .git-land-demo \
            -exec rm -rf {} +
    fi
    "$HERE/create-demo-repo.sh" --force "$D" >/dev/null || {
        echo "error: cannot generate the demo repo in $D" >&2
        exit 1
    }
    export GH_STANDIN_DIR="$D/gh"
    mkdir -p "$GH_STANDIN_DIR" "$D/repo/.git/land"
    gh_green
    local_config "${2:-}" "${3:-}"
    cd "$D/repo" || exit 1
    in_demo
    run gl init
    [ "$RC" -eq 0 ] || fail "git land init in $D"
}
gh_calls() { # <python expr over argv list a> -> number of matching calls
    [ -f "$GH_STANDIN_DIR/calls.jsonl" ] || {
        echo 0
        return
    }
    python3 -c '
import json, sys
n = 0
for line in open(sys.argv[1]):
    a = json.loads(line)["argv"]
    if eval(sys.argv[2]):
        n += 1
print(n)' "$GH_STANDIN_DIR/calls.jsonl" "$1"
}
pr_field() { # <head branch> <python expr over p>
    python3 -c '
import json, sys
s = json.load(open(sys.argv[1]))
for p in s["prs"]:
    if p["head"] == sys.argv[2]:
        print(eval(sys.argv[3]))
        break' "$GH_STANDIN_DIR/state.json" "$1" "$2"
}
origin_refs() { git -C "$D/origin.git" for-each-ref --format='%(objectname) %(refname)'; }
local_refs() { git for-each-ref --format='%(objectname) %(refname)' refs/heads refs/remotes; }
origin_has() { git -C "$D/origin.git" rev-parse -q --verify "refs/heads/$1" >/dev/null 2>&1; }
landed_in_develop() { git -C "$D/origin.git" merge-base --is-ancestor "$(git rev-parse "$1")" develop; }
act_logs() { find .git/land/logs -name 'check-*.log' 2>/dev/null | wc -l | tr -d ' '; }
entry() { # <branch> <field>
    gl status --json 2>/dev/null | python3 -c '
import json, sys
for e in json.load(sys.stdin)["entries"]:
    if e["branch"] == sys.argv[1]:
        print(e[sys.argv[2]])' "$1" "$2"
}
batch_field() { # <id> <field>
    gl status --json 2>/dev/null | python3 -c '
import json, sys
for b in json.load(sys.stdin)["batches"]:
    if str(b["id"]) == sys.argv[1]:
        print(b[sys.argv[2]])' "$1" "$2"
}
expect_entry() { # <branch> <field> <value> [<text>]
    local got
    got=$(entry "$1" "$2")
    [ "$got" = "$3" ] && pass "${4:-$1: $2 = $3}" || {
        OUT=$(gl status 2>&1)
        fail "${4:-$1: $2}: expected \`$3\`, got \`$got\`"
    }
}
our_containers() { docker ps -a --format '{{.Names}}' | grep -c '^act-CI-' || true; }
our_act() { pgrep -f "[a]ct pull_request.*$D/repo" | wc -l | tr -d ' '; }
scratch_dirs() { find .git/land/worktrees/ -mindepth 1 -maxdepth 1 2>/dev/null | wc -l | tr -d ' '; }
wants() { [ -z "$ONLY" ] || case "$ONLY" in *",$1,"*) return 0 ;; *) return 1 ;; esac }
section() {
    echo
    echo "== $1"
}
TRIGGERS_OFF='[batch]
max_commits = 0
max_lines = 0
max_age_hours = 0'

echo "git-land e2e, local: $(git-land --version), $(act --version), docker $(docker version --format '{{.Server.Version}}')"
echo "work directory: $WORK"
T_ALL=$(now)

# ---------------------------------------------------------------------------
# Run 1: verdicts
# ---------------------------------------------------------------------------
if wants 1; then
    section "Run 1: verdicts of every prepared branch (real act)"
    fresh run1
    run gl doctor
    expect_rc 0 "doctor on the fresh demo repo"
    expect_has "stand-in" "doctor talks to the gh stand-in, not the real gh"
    refs_before=$(local_refs)
    origin_before=$(origin_refs)

    # verdict <branch> <verdict> <exit>
    verdict() {
        local branch=$1 want=$2 code=$3 t first_log
        t=$(now)
        run gl check "$branch"
        timing "check $branch (uncached)" "$(since "$t")"
        expect_rc "$code" "check $branch is $want"
        expect_has "$branch (" "check $branch prints the branch line"
        run_out gl check "$branch" --json
        [ "$RC" -eq "$code" ] || fail "check $branch --json: exit $RC, expected $code"
        expect_json "d['verdict'] == '$want' and d['branch'] == '$branch' and len(d['jobs']) == 7" \
            "check $branch --json: verdict $want, 7 jobs"
        expect_json "d['cached'] is True" "second check of $branch is a cache hit (act not started)"
        first_log=$(pyv "d['log_path']")
        check "the log of the check of $branch exists" test -s "$first_log"
    }
    logs0=$(act_logs)
    for b in agent/ok-1 agent/ok-2 agent/ok-3 agent/ok-4 agent/conflict-a agent/conflict-b \
        agent/clash-a agent/clash-b develop; do
        verdict "$b" green 0
        expect_json "sorted(j['status'] for j in d['jobs']) == ['green'] * 5 + ['skipped'] * 2" \
            "$b: five jobs green, the two gated jobs skipped"
        expect_json "all(j['reason_code'] == 'not-applicable' for j in d['jobs'] if j['status'] == 'skipped')" \
            "$b: the skipped jobs are not-applicable (their if: is false)"
    done
    verdict agent/broken-test red 1
    expect_json "[(j['job_id'], j['failed_step']) for j in d['jobs'] if j['status'] == 'red'] == [('ci.yml/test-python', 'Test pylib')]" \
        "broken-test: exactly test-python is red, at step Test pylib"
    check "broken-test: the log holds the assertion message" \
        grep -q "AssertionError: 'hello...' != 'hello wo...'" "$(pyv "d['log_path']")"
    verdict agent/needs-github unknown 2
    expect_json "{j['job_id']: j['reason_code'] for j in d['jobs'] if j['status'] == 'unknown'} == {'ci.yml/test-macos': 'unsupported-runner', 'ci.yml/integration': 'missing-secret'}" \
        "needs-github: test-macos unsupported-runner, integration missing-secret"
    expect_json "sum(1 for j in d['jobs'] if j['status'] == 'green') == 5" \
        "needs-github: the five runnable jobs are green"
    expect_json "not any(j['infrastructure'] for j in d['jobs'])" "needs-github: no reason is infrastructure"

    [ "$(($(act_logs) - logs0))" -eq 11 ] && pass "11 real act runs for 11 branches (22 checks)" ||
        fail "expected 11 act logs, found $(($(act_logs) - logs0))"
    [ "$(local_refs)" = "$refs_before" ] && pass "local branches and remote-tracking refs unchanged" ||
        fail "refs changed during the checks"
    [ "$(origin_refs)" = "$origin_before" ] && pass "the remote is unchanged" || fail "the remote changed"
    check "the checkout is clean and still on develop" \
        sh -c '[ -z "$(git status --porcelain)" ] && [ "$(git branch --show-current)" = develop ]'
    [ "$(git worktree list | wc -l | tr -d ' ')" -eq 1 ] && pass "no linked worktree left behind" ||
        fail "worktrees left behind"
    [ "$(scratch_dirs)" -eq 0 ] && pass "no scratch checkout left behind" || fail "scratch checkouts left"
    [ "$(gh_calls 'a[:1] != ["--version"] and a[:1] != ["auth"]')" -eq 0 ] &&
        pass "check and doctor made no pull-request call" || fail "gh was called during run 1"

    # The demo's gate depends on act.if_skipped: with the default every branch is unknown.
    local_config '[act]
if_skipped = "unknown"'
    run gl check agent/ok-1
    expect_rc 2 "with if_skipped = \"unknown\" (the default) even ok-1 is unknown"
    expect_has "unsupported-runner" "... because the gated jobs then count with their preflight reason (unsupported-runner)"
fi

# ---------------------------------------------------------------------------
# Run 2: batch, every trigger
# ---------------------------------------------------------------------------
queue_ok() {
    local b
    for b in agent/ok-1 agent/ok-2 agent/ok-3 agent/ok-4; do
        run gl add "$b"
        [ "$RC" -eq 0 ] || fail "add $b"
    done
}
expect_ok_landed() { # <text>
    local b
    for b in agent/ok-1 agent/ok-2 agent/ok-3 agent/ok-4; do
        [ "$(entry "$b" state)" = landed ] || {
            OUT=$(gl status 2>&1)
            fail "$1: $b is not landed"
        }
        landed_in_develop "$b" || fail "$1: $b is not contained in the remote's develop"
    done
    pass "$1: ok-1..4 are landed and contained in the remote's develop"
    check "$1: develop's tip on the remote is a merge commit of the PR" \
        sh -c "git -C '$D/origin.git' log -1 --format=%s develop | grep -q '^Merge pull request #'"
}
if wants 2; then
    section "Run 2a: batch by manual go (dry run first, then real, a person merges)"
    fresh run2-manual "$TRIGGERS_OFF"
    queue_ok
    t=$(now)
    run gl work
    timing "4 branch checks via work (concurrency 2, lock)" "$(since "$t")"
    expect_rc 0 "work"
    expect_has "checked 4: 4 green, 0 red, 0 unknown" "work checked 4 branches, all green"
    run_out gl status --json
    expect_json "len(d['pool']) == 4 and d['triggers']['fired'] is None" "pool holds 4 branches, no trigger fired (all off)"
    origin_before=$(origin_refs)
    status_before=$(gl status --json | python3 -c 'import json,sys; d=json.load(sys.stdin); print([(e["branch"], e["state"], e["commit"]) for e in d["entries"]], d["pool"])')
    t=$(now)
    run gl go --dry-run
    timing "go --dry-run: merge 4 + final act run" "$(since "$t")"
    expect_rc 0 "go --dry-run"
    expect_has "final run: green" "dry run: final run green"
    expect_has "would be ready: 4 branches" "dry run: 4 branches would be ready"
    [ "$(origin_refs)" = "$origin_before" ] && pass "dry run: the remote is untouched" || fail "dry run changed the remote"
    status_after=$(gl status --json | python3 -c 'import json,sys; d=json.load(sys.stdin); print([(e["branch"], e["state"], e["commit"]) for e in d["entries"]], d["pool"])')
    [ "$status_before" = "$status_after" ] && pass "dry run: queue and pool are untouched" || fail "dry run changed the queue"
    [ "$(gh_calls 'a[0] == "pr"')" -eq 0 ] && pass "dry run: no gh pr call" || fail "dry run called gh pr"
    t=$(now)
    run gl go
    timing "go: merge 4 + final act run + push + PR" "$(since "$t")"
    expect_rc 0 "go"
    expect_has "ready: 4 branches merged and verified green" "go: 4 branches merged, final real act run green"
    expect_has "waiting for a person to merge" "go: PR is green on GitHub and waits (auto_merge = false)"
    batch=$(gl status --json | python3 -c 'import json,sys; print([b["id"] for b in json.load(sys.stdin)["batches"] if not b["dry_run"]][0])')
    check "one integration branch land/batch-$batch on the remote" origin_has "land/batch-$batch"
    [ "$(origin_refs | grep -c 'refs/heads/land/')" -eq 1 ] && pass "exactly one land/ branch was pushed" || fail "more than one land/ branch on the remote"
    [ "$(origin_refs | grep -c 'refs/heads/agent/')" -eq 0 ] && pass "no agent branch was pushed" || fail "an agent branch was pushed"
    [ "$(gh_calls 'a[:2] == ["pr", "create"]')" -eq 1 ] && pass "exactly one PR was created" || fail "expected one pr create"
    [ "$(pr_field "land/batch-$batch" 'p["base"]')" = develop ] && pass "the PR targets develop" || fail "PR base is not develop"
    body=$(pr_field "land/batch-$batch" 'p["body"]')
    OUT=$body
    for b in ok-1 ok-2 ok-3 ok-4; do expect_has "\`agent/$b\`" "PR body lists agent/$b"; done
    # D3 (fixed): jobs their own condition skipped are listed apart from the
    # ones that could not be judged, and counted as skipped. On this repo that
    # is test-macos and integration.
    expect_has "**Not verified locally:** nothing" "PR body: the two gated jobs are not listed as not verified locally"
    expect_has "## Skipped locally by their own condition" "PR body: the two gated jobs have their own list"
    expect_has "- \`CI / test-macos\`: \`\` not-applicable:" "PR body: test-macos with the reason not-applicable"
    expect_has "- \`CI / integration\`: \`\` not-applicable:" "PR body: integration with the reason not-applicable"
    expect_has "**Final local run:** 5 green, 2 skipped" "PR body counts the two not-applicable jobs as skipped, not as unknown"
    expect_entry agent/ok-1 state batched
    run "$GH" pr merge 1 --merge
    expect_rc 0 "a person merges the PR (stand-in: real merge commit in the bare remote)"
    run gl go
    expect_rc 0 "go with an empty pool that notices the merge exits 0"
    expect_has "nothing new to batch; sent what was waiting:" "... and says that it only moved what was waiting"
    expect_has "batch $batch: merged" "the merge is noticed"
    expect_ok_landed "manual"
    [ "$(batch_field "$batch" state)" = landed ] && pass "batch $batch is landed" || fail "batch state"
    [ "$(batch_field "$batch" trigger)" = manual ] && pass "batch $batch was closed by the manual trigger" || fail "trigger"

    # trigger_run <name> <batch toml> : the trigger fires inside `work`
    trigger_run() {
        section "Run 2 ($1 trigger)"
        fresh "run2-$1" "[batch]
$2" "auto_merge = true"
        queue_ok
        t=$(now)
        run gl work
        timing "$1 trigger: 4 checks + batch assembly + final run" "$(since "$t")"
        expect_rc 0 "work"
        expect_has "trigger reached ($1 " "the $1 trigger fired when the pool reached the limit"
        expect_has "batch 1 is ready: land/batch-1 with 4 branches" "batch 1 assembled and verified by a real act run"
        [ "$(batch_field 1 trigger)" = "$1" ] && pass "batch 1 records the $1 trigger" || fail "batch trigger is $(batch_field 1 trigger)"
        [ "$(gh_calls 'a[0] == "pr"')" -eq 0 ] && pass "work alone hands nothing off" || fail "work called gh"
        run gl go
        expect_has "sent batch 1" "handoff step: batch 1 pushed, PR opened"
        expect_has "batch 1: merged" "green on GitHub, merged (auto_merge = true)"
        [ "$(gh_calls 'a[:2] == ["pr", "create"]')" -eq 1 ] && pass "exactly one PR" || fail "expected one pr create"
        expect_ok_landed "$1"
    }
    trigger_run commits 'max_commits = 6
max_lines = 0
max_age_hours = 0'
    trigger_run lines 'max_commits = 0
max_lines = 200
max_age_hours = 0'

    section "Run 2 (time trigger, clock pinned with GIT_LAND_NOW)"
    fresh run2-time '[batch]
max_commits = 0
max_lines = 0
max_age_hours = 1
[watch]
branches = []' "auto_merge = true"
    T0=1800000000
    export GIT_LAND_NOW=$T0
    queue_ok
    run gl work
    expect_has "checked 4: 4 green" "4 branches green at T"
    run_out gl status --json
    expect_json "len(d['pool']) == 4 and d['triggers']['fired'] is None and d['batches'] == []" "T: pooled, nothing fired"
    export GIT_LAND_NOW=$((T0 + 3500))
    run gl run --once
    expect_rc 0 "run --once at T+58m"
    run_out gl status --json
    expect_json "len(d['pool']) == 4 and d['batches'] == []" "T+58m: still pooled, no batch"
    export GIT_LAND_NOW=$((T0 + 3700))
    t=$(now)
    run gl run --once
    timing "time trigger: assembly + final run + handoff" "$(since "$t")"
    expect_rc 0 "run --once at T+1h1m"
    expect_has "trigger reached (age " "T+1h1m: the time trigger fired"
    [ "$(batch_field 1 trigger)" = time ] && pass "batch 1 records the time trigger" || fail "batch trigger is $(batch_field 1 trigger)"
    [ "$(gh_calls 'a[:2] == ["pr", "create"]')" -eq 1 ] && pass "exactly one PR" || fail "expected one pr create"
    expect_ok_landed "time"
    unset GIT_LAND_NOW
fi

# ---------------------------------------------------------------------------
# Run 3: red
# ---------------------------------------------------------------------------
apply_broken_fix() {
    git worktree add -q "$D/wt-broken" agent/broken-test || return 1
    python3 - "$D/wt-broken/pylib/tests/test_wrap_width.py" <<'PY' || return 1
import sys
path = sys.argv[1]
text = open(path).read()
assert text.count('"hello wo..."') == 1, "the documented fix no longer applies"
open(path, "w").write(text.replace('"hello wo..."', '"hello..."'))
PY
    git -C "$D/wt-broken" commit -qam "Expect the real truncate result"
}
run3_flow() { # shared by run 3 and run 9
    fresh "$1" "$TRIGGERS_OFF" "auto_merge = true"
    run gl add agent/broken-test
    run gl add agent/ok-1
    run gl work
    expect_has "checked 2: 1 green, 1 red, 0 unknown" "work: ok-1 green, broken-test red"
    run gl go
    expect_rc 0 "go"
    expect_has "landed agent/ok-1" "the batch with ok-1 lands"
}
if wants 3; then
    section "Run 3: red never leaves the machine, the report is enough to fix it"
    run3_flow run3
    expect_lacks "broken-test" "go does not mention broken-test"
    expect_entry agent/broken-test state red
    check "broken-test was not pushed" sh -c "! git -C '$D/origin.git' for-each-ref | grep -q broken-test"
    [ "$(gh_calls '"broken-test" in " ".join(a)')" -eq 0 ] && pass "no gh call names broken-test" || fail "gh was called for broken-test"
    check "the batch PR body does not name broken-test" \
        sh -c "! grep -q broken-test '$GH_STANDIN_DIR/state.json'"
    run_out gl status agent/broken-test --json
    expect_rc 0 "status agent/broken-test --json"
    expect_json "d['state'] == 'red' and d['verdict'] == 'red'" "status: state red, verdict red"
    expect_json "d['failing_job'] == 'ci.yml/test-python' and d['failing_step'] == 'Test pylib'" "status names the failing job and step"
    expect_json "'git land add agent/broken-test' in d['hint']" "status says what to do next"
    log=$(pyv "d['log_path']")
    check "the log path exists" test -s "$log"
    check "the log holds the failing test's name" grep -q "FAIL: test_truncate_keeps_width_characters_of_the_text" "$log"
    check "the log holds the assertion message" grep -q "AssertionError: 'hello...' != 'hello wo...'" "$log"
    apply_broken_fix || fail "cannot apply the documented fix"
    pass "the documented fix is committed on agent/broken-test from a linked worktree"
    run gl add agent/broken-test
    expect_has "was red at" "add: re-queued at the new commit"
    run gl work
    expect_has "1 green, 0 red" "the fixed branch is green"
    run gl go
    expect_has "landed agent/broken-test" "it joins the next batch and lands"
    check "the fix is contained in the remote's develop" landed_in_develop agent/broken-test
    [ "$(gh_calls 'a[:2] == ["pr", "create"]')" -eq 2 ] && pass "two PRs in total (two batches)" || fail "expected two pr create"
fi

# ---------------------------------------------------------------------------
# Run 4: unknown
# ---------------------------------------------------------------------------
if wants 4; then
    section "Run 4a: unknown goes out as a regular PR"
    fresh run4-regular "$TRIGGERS_OFF" "auto_merge = true"
    run gl add agent/needs-github
    run gl work
    expect_has "0 green, 0 red, 1 unknown" "needs-github is unknown"
    run gl go
    expect_has "sent agent/needs-github" "needs-github is sent on its own"
    check "the branch itself is on the remote" origin_has agent/needs-github
    [ "$(origin_refs | grep -c 'refs/heads/land/')" -eq 0 ] && pass "no batch branch was pushed" || fail "a land/ branch exists"
    [ "$(gh_calls 'a[:2] == ["pr", "create"] and "agent/needs-github" in a and "land:unverified-locally" in a')" -eq 1 ] &&
        pass "one PR, head agent/needs-github, label land:unverified-locally" || fail "regular PR call not found"
    [ "$(gh_calls 'a[:2] == ["label", "create"]')" -ge 1 ] && pass "the label is created first" || fail "label create missing"
    OUT=$(pr_field agent/needs-github 'p["body"]')
    expect_has "unsupported-runner: runs-on label \`macos-latest\`" "PR body: reason for test-macos"
    expect_has "missing-secret: secrets.DEMO_API_TOKEN" "PR body: reason for integration"
    expect_has "## Not judged locally" "PR body: section Not judged locally"
    run gl go
    expect_entry agent/needs-github state landed "GitHub green for all 7 checks: merged, entry landed"
    check "needs-github is contained in the remote's develop" landed_in_develop agent/needs-github

    section "Run 4b: unknown_joins_batch = true"
    fresh run4-joins "$TRIGGERS_OFF
unknown_joins_batch = true" "auto_merge = true"
    gh_script "[{\"head\":\"*\",\"checks\":[$(poll '' $JOBS7)]}]"
    run gl add agent/needs-github
    run gl add agent/ok-1
    run gl work
    expect_has "1 green, 0 red, 1 unknown" "ok-1 green, needs-github unknown"
    run_out gl status --json
    expect_json "sorted(p['branch'] for p in d['pool']) == ['agent/needs-github', 'agent/ok-1']" "both are in the pool"
    run gl go
    expect_rc 0 "go"
    expect_has "not verified locally: CI / test-macos, CI / integration" "go names the jobs not verified locally"
    [ "$(gh_calls 'a[:2] == ["pr", "create"]')" -eq 1 ] && pass "one PR for both" || fail "expected one pr create"
    check "no agent branch was pushed" sh -c "! git -C '$D/origin.git' for-each-ref | grep -q refs/heads/agent/"
    OUT=$(pr_field land/batch-1 'p["body"]')
    expect_has "**Not verified locally:** 2 jobs" "PR body: 2 jobs not verified locally"
    expect_has "GitHub's run is the only check for these jobs" "PR body: says GitHub is the only check"
    expect_has "\`CI / test-macos\`: \`\` unsupported-runner" "PR body: test-macos with its reason"
    expect_has "\`CI / integration\`: \`missing-secret" "PR body: integration with its reason"
    expect_has "locally unknown" "PR body: needs-github is marked locally unknown"
    expect_entry agent/needs-github state landed
    expect_entry agent/ok-1 state landed
fi

# ---------------------------------------------------------------------------
# Run 5: conflict and clash
# ---------------------------------------------------------------------------
if wants 5; then
    section "Run 5: conflict pair and clash pair in one batch"
    fresh run5 "$TRIGGERS_OFF" "auto_merge = true"
    for b in ok-1 ok-2 ok-3 ok-4 conflict-a conflict-b clash-a clash-b; do
        run gl add "agent/$b"
    done
    t=$(now)
    run gl work
    work_wall=$(since "$t")
    timing "8 branch checks via work" "$work_wall"
    expect_has "checked 8: 8 green" "all eight are green alone"
    act_seconds=$(cat .git/land/logs/check-*.log | sed -n 's/^# duration: \([0-9.]*\)s$/\1/p' | python3 -c 'import sys; print("%.1f" % sum(float(x) for x in sys.stdin))')
    logs0=$(act_logs)
    t=$(now)
    run gl go
    timing "go: merge 8, conflict, final run, bisect, handoff" "$(since "$t")"
    expect_rc 0 "go"
    go_out=$OUT
    runs=$(($(act_logs) - logs0))
    rounds=$(printf '%s\n' "$go_out" | sed -n 's/^bisect: *\([0-9]*\) rounds*$/\1/p')
    [ -n "$rounds" ] && [ "$rounds" -le 8 ] && pass "bisect took $rounds rounds (limit 8)" || fail "bisect rounds: \`$rounds\`"
    [ "$runs" -le 6 ] && pass "$runs real act runs for final run + bisect of 7 merged branches (<= 6)" || fail "$runs act runs during go"
    timing "  (act runs during that go: $runs)" 0
    states=$(for b in conflict-a conflict-b; do entry "agent/$b" state; done | sort | tr '\n' ' ')
    [ "$states" = "conflict landed " ] && pass "exactly one of the conflict pair is dropped as conflict, the other landed" || fail "conflict pair states: $states"
    states=$(for b in clash-a clash-b; do entry "agent/$b" state; done | sort | tr '\n' ' ')
    [ "$states" = "landed red " ] && pass "exactly one of the clash pair is named by bisect, the other landed" || fail "clash pair states: $states"
    for pair in conflict clash; do
        for x in a b; do
            if [ "$(entry "agent/$pair-$x" state)" != landed ]; then
                other=a
                [ "$x" = a ] && other=b
                reason=$(entry "agent/$pair-$x" reason)
                case "$reason" in
                    *"agent/$pair-$other"*) pass "the reason of agent/$pair-$x names its partner agent/$pair-$other" ;;
                    *)
                        OUT=$reason
                        fail "the reason of agent/$pair-$x does not name agent/$pair-$other"
                        ;;
                esac
                case "$pair:$reason" in
                    conflict:*"merge conflict"* | clash:*"fails in combination"*"green alone"*) pass "... and says what happened" ;;
                    *)
                        OUT=$reason
                        fail "reason of agent/$pair-$x"
                        ;;
                esac
            fi
        done
    done
    expect_ok_landed "run 5"
    [ "$(gh_calls 'a[:2] == ["pr", "create"]')" -eq 1 ] && pass "one PR for the six that land" || fail "expected one pr create"
    OUT=$(pr_field land/batch-1 'p["body"]')
    expect_has "## Dropped from this batch" "PR body has the dropped section"
    expect_has "conflict" "PR body mentions the conflict"
    run gl report --json
    expect_json "d['branches']['processed'] == 8 and d['branches']['green'] == 8 and d['batches']['sent'] == 1 and d['github_runs'] == {'would_have_started': 8, 'started': 1, 'batch_prs': 1, 'regular_prs': 0, 'avoided': 7}" \
        "report: 8 branches, 1 batch, 1 GitHub run started, 7 avoided"
    expect_json "d['reds']['in_combination'] == 1" "report: one red found only in combination"
    # Eight checks, one act run at a time: what the report calls compute time
    # must be about the act time, not act time plus the wait for the machine lock.
    expect_json "0 < d['local']['branch_check_seconds'] <= $act_seconds + 8 * 1.5" \
        "report: branch check time ($(pyv "d['local']['branch_check_seconds']")s) is the act time of the 8 runs (${act_seconds}s) plus at most 1.5s each, lock waits not counted (wall ${work_wall}s)"
fi

# ---------------------------------------------------------------------------
# Run 6: gate
# ---------------------------------------------------------------------------
if wants 6; then
    section "Run 6: the pre-push gate"
    fresh run6 "$TRIGGERS_OFF" "auto_merge = true"
    run git push origin agent/ok-1
    expect_rc 1 "a direct git push of an agent branch is refused"
    expect_has "blocked by the pre-push gate" "the message says who blocked it"
    expect_has "git land add agent/ok-1" "the message says what to do instead"
    check "nothing reached the remote" sh -c "! git -C '$D/origin.git' for-each-ref | grep -q refs/heads/agent/"
    run gl add agent/ok-1
    run gl work
    run gl go
    expect_has "landed agent/ok-1" "the tool's own push passes the gate (batch pushed and landed)"
    run gl add agent/needs-github
    run gl work
    run gl go
    check "the tool's regular-path push passes the gate too" origin_has agent/needs-github
    run git push origin agent/ok-2
    expect_rc 1 "a direct push is still refused afterwards"
    run git push --no-verify origin agent/ok-2
    expect_rc 0 "git push --no-verify bypasses the hook (documented: a guard rail, the lock is server-side)"
    check "... and the branch is on the remote" origin_has agent/ok-2
fi

# ---------------------------------------------------------------------------
# Run 8: learning
# ---------------------------------------------------------------------------
if wants 8; then
    section "Run 8a: does the unrunnable job reach the skip list?"
    fresh run8-skips "$TRIGGERS_OFF" "auto_merge = true"
    git worktree add -q "$D/wt-ng" agent/needs-github
    for n in 1 2 3; do
        # A new commit for the second and third check; the branch must not
        # move after the last one, or the queue checks it once more.
        if [ "$n" -gt 1 ]; then
            echo "note $n" >>"$D/wt-ng/README.md"
            git -C "$D/wt-ng" commit -qam "note $n"
        fi
        run gl add agent/needs-github
        run gl work
        expect_has "1 unknown" "check $n of needs-github (new commit each time): unknown"
    done
    run_out gl skips --json
    expect_rc 0 "skips --json"
    expect_json "d['skips'] == []" "after 3 unknown checks the skip list is EMPTY: preflight-decided reasons are not listed (by design)"
    expect_json "sorted(p['job_id'] for p in d['preflight']) == ['ci.yml/integration', 'ci.yml/test-macos']" \
        "skips shows both jobs under 'preflight' instead"
    run gl add agent/ok-1
    run gl work
    run_out gl skips --json
    expect_json "sorted(p['job_id'] for p in d['preflight']) == ['ci.yml/integration', 'ci.yml/test-macos']" \
        "the preflight list is stable: still both jobs after a check of a branch where they do not apply"
    expect_json "all(p.get('last_seen') for p in d['preflight'])" "each preflight entry says when it was last seen"

    section "Run 8b: drift (green locally, red on GitHub, twice)"
    fresh run8-drift "$TRIGGERS_OFF" "auto_merge = true"
    gh_script "[{\"head\":\"land/batch-*\",\"checks\":[$(poll test-python $JOBS5)]}]"
    run gl check agent/ok-3
    expect_rc 0 "ok-3 is green before any drift (and now cached)"
    run gl add agent/ok-1
    run gl add agent/ok-2
    run gl work
    run gl go
    expect_has "batch 1 failed on GitHub (test-python)" "batch 1: locally green, scripted GitHub failure of test-python"
    expect_has "drift: job \`test-python\` was green locally and failed on GitHub" "drift event 1 is reported"
    expect_entry agent/ok-1 held True "the members are held"
    check "nothing was merged" sh -c "[ \"\$(git -C '$D/origin.git' rev-parse develop)\" = \"\$(git rev-parse develop)\" ]"
    run_out gl skips --json
    expect_json "d['demoted'] == []" "one drift event does not demote (drift_limit = 2)"
    run gl retry 1
    expect_rc 0 "retry 1"
    expect_has "batch 2 replaces batch 1" "retry: batch 2 replaces batch 1"
    expect_has "batch 2 failed on GitHub (test-python)" "batch 2 fails on GitHub the same way"
    [ "$(pr_field land/batch-1 'p["state"]')" = CLOSED ] && pass "the PR of batch 1 was closed" || fail "PR 1 is $(pr_field land/batch-1 'p["state"]')"
    run_out gl skips --json
    expect_json "[(x['job_id'], x['events']) for x in d['demoted']] == [('ci.yml/test-python', 2)]" "test-python is demoted after 2 drift events"
    run gl skips
    expect_has "ci.yml/test-python  drift" "skips (text) shows the demotion"
    run_out gl check agent/ok-3 --json
    expect_rc 2 "ok-3 is unknown on the next check"
    expect_json "d['cached'] is True" "... although the answer came from the cache"
    expect_json "[j['reason_code'] for j in d['jobs'] if j['job_id'] == 'ci.yml/test-python'] == ['preflight-override']" "... because test-python is no longer trusted (preflight-override)"
    logs0=$(act_logs)
    run gl check agent/ok-4
    expect_rc 2 "a fresh check (ok-4) is unknown too"
    [ "$(($(act_logs) - logs0))" -eq 1 ] && pass "note: act still ran for that check (a mixed check saves no Docker time)" || fail "expected one act run"
    run gl skips clear test-python
    expect_rc 0 "skips clear test-python"
    run_out gl skips --json
    expect_json "d['demoted'] == []" "the demotion is lifted"
    run_out gl check agent/ok-3 --json
    expect_rc 0 "ok-3 is green again (trust restored)"
    expect_json "d['cached'] is True" "... from the cache, without a new run"
    run gl report --json
    expect_json "d['drift']['events'] == 2 and d['drift']['unmatched'] == 0 and d['drift']['demoted_jobs'] == []" "report: 2 drift events, no unmatched GitHub failure, nothing demoted any more"
fi

# ---------------------------------------------------------------------------
# Run 9: report, counted by hand
# ---------------------------------------------------------------------------
if wants 9; then
    section "Run 9: report against a hand count"
    # Done by hand below: 3 queue checks at first (ok-1 green, broken-test red,
    # needs-github unknown), batch 1 = {ok-1}, regular PR for needs-github
    # (GitHub keeps checking it: test-macos stays in progress), fix
    # broken-test -> 4th check green, batch 2 = {broken-test}.
    # => 4 checks: 2 green, 1 red, 1 unknown; 2 batch PRs + 1 regular PR = 3
    #    GitHub runs instead of 4; 1 red caught locally.
    fresh run9 "$TRIGGERS_OFF" "auto_merge = true"
    pending=$(poll '' $JOBS7 | sed 's/"name":"test-macos","state":"SUCCESS"/"name":"test-macos","state":"IN_PROGRESS"/')
    gh_script "[{\"head\":\"agent/needs-github\",\"checks\":[$pending]},{\"head\":\"*\",\"checks\":[$(poll '' $JOBS5)]}]"
    for b in ok-1 broken-test needs-github; do run gl add "agent/$b"; done
    run gl work
    expect_has "checked 3: 1 green, 1 red, 1 unknown" "three checks: green, red, unknown"
    run gl go
    expect_has "sent agent/needs-github" "the regular PR for needs-github is open"
    apply_broken_fix || fail "cannot apply the documented fix"
    run gl add agent/broken-test
    run gl work
    run gl go
    expect_entry agent/ok-1 state landed
    expect_entry agent/broken-test state landed
    expect_entry agent/needs-github state regular "needs-github: its PR is still being checked on GitHub (state regular)"
    run gl check agent/ok-1
    run_out gl report --json
    expect_rc 0 "report --json"
    expect_json "(d['branches']['checks'], d['branches']['green'], d['branches']['red'], d['branches']['unknown']) == (4, 2, 1, 1)" "report: 4 checks = 2 green + 1 red + 1 unknown"
    expect_json "d['branches']['cached_checks'] == 0" "report: no queue check came from the cache"
    expect_json "d['batches']['sent'] == 2 and d['batches']['branches'] == 2 and d['batches']['triggers']['manual'] == 2" "report: 2 batches, 2 branches, both manual"
    expect_json "d['github_runs'] == {'would_have_started': 4, 'started': 3, 'batch_prs': 2, 'regular_prs': 1, 'avoided': 1}" "report: 4 runs would have started, 3 started (2 batch + 1 regular), 1 avoided"
    expect_json "d['reds']['caught_locally'] == 1 and d['reds']['in_combination'] == 0" "report: 1 red caught locally"
    expect_json "d['savings']['avg_run_source'] == 'measured' and abs(d['savings']['minutes_saved'] - d['savings']['avg_run_minutes'] * 1) < 0.01" "report: minutes saved = avoided runs x measured minutes per run"
    expect_json "{j['job_id']: (j['checks'], j['unknown']) for j in d['jobs']}['ci.yml/test-macos'] == (1, 1)" "report: test-macos judged once, unknown once (skipped checks are not counted)"
    expect_json "{j['job_id']: (j['checks'], j['red']) for j in d['jobs']}['ci.yml/test-python'] == (5, 1)" "report: test-python 5 runs (4 branch checks + 1 uncached batch final run), 1 red"
    expect_json "d['local']['batch_runs'] == 2" "report: 2 batch final runs"
    run gl report
    expect_rc 0 "report (text)"
    expect_has "avoided                     1" "report text: 1 avoided"

    # Design weakness 5 of demo/README.md made real: needs-github lands, so
    # develop now holds macos/ and integration/. ok-2 was branched before that.
    gh_green
    run gl go
    expect_entry agent/needs-github state landed "GitHub turns green for needs-github: merged and landed"
    run gl add agent/ok-2
    run gl work
    expect_has "1 green, 0 red, 0 unknown" "ok-2 alone is still green (its own tree has no macos/)"
    run gl go
    expect_rc 2 "go: the batch's final run is unknown, no batch"
    expect_has "the final run could not be judged" "go says why: the merged result has jobs act cannot judge"
    # D5 (fixed): that is about the jobs, not the machine, so ok-2 travels alone.
    expect_has "the branches go to GitHub as regular PRs" "go: retrying cannot help, the branch goes the regular way"
    expect_has "alone is unknown for the same jobs" "go names the cause: develop itself cannot be judged locally (consider unknown_joins_batch)"
    expect_has "sent agent/ok-2" "a green branch whose merged result cannot be judged reaches GitHub as a regular PR"
    check "no integration branch was pushed for it" sh -c "! git -C '$D/origin.git' for-each-ref | grep -q 'land/batch-3'"
    state=$(entry agent/ok-2 state)
    case "$state" in regular | landed) pass "agent/ok-2 left the pool ($state)" ;; *) fail "agent/ok-2 is still \`$state\`" ;; esac
    OUT=$(pr_field agent/ok-2 'p["body"]')
    expect_has "this branch is green on its own; the merge with \`develop\` at" "regular PR body: green on its own, the merge could not be judged"
    expect_has "\`CI / test-macos\`" "regular PR body names the job that could not be judged"
fi

# ---------------------------------------------------------------------------
# Robustness
# ---------------------------------------------------------------------------
if wants r; then
    section "Robustness: Docker down, two checks at once, an interrupted check"
    fresh robust "$TRIGGERS_OFF"
    DOCKER_HOST=unix:///nonexistent run_out gl check agent/ok-2 --json
    expect_rc 2 "Docker down: check is unknown"
    expect_json "all(j['reason_code'] == 'infra-docker-unavailable' and j['infrastructure'] for j in d['jobs'][:5])" "Docker down: the five runnable jobs are infra-docker-unavailable"
    DOCKER_HOST=unix:///nonexistent run gl doctor
    expect_rc 1 "Docker down: doctor fails"
    expect_has "FAIL  docker" "Docker down: doctor names docker"
    run_out gl check agent/ok-2 --json
    expect_rc 0 "Docker back: the same commit is green"
    expect_json "d['cached'] is False" "... from a real run: the infrastructure unknown was not cached"

    t=$(now)
    (gl check agent/ok-3 --json >"$D/c3.json" 2>/dev/null; echo $? >"$D/c3.rc") &
    (gl check agent/ok-4 --json >"$D/c4.json" 2>/dev/null; echo $? >"$D/c4.rc") &
    wait
    timing "two checks at once (serialised by the machine lock)" "$(since "$t")"
    for n in 3 4; do
        OUT=$(cat "$D/c$n.json")
        RC=$(cat "$D/c$n.rc")
        expect_rc 0 "parallel check of ok-$n"
        expect_json "d['verdict'] == 'green' and d['cached'] is False and d['branch'] == 'agent/ok-$n'" "parallel check of ok-$n: green, real run, right branch"
    done
    check "the two runs did not overlap (machine lock)" python3 - "$D/c3.json" "$D/c4.json" <<'PY'
import json, re, sys
spans = []
for path in sys.argv[1:]:
    log = json.load(open(path))["log_path"]
    times = sorted(set(re.findall(r'"time":"([^"]+)"', open(log).read())))
    spans.append((times[0], times[-1]))
spans.sort()
sys.exit(0 if spans[0][1] <= spans[1][0] else 1)
PY

    # A slow job, interrupted with SIGINT (what Ctrl-C delivers to git-land).
    git worktree add -q -b agent/slow "$D/wt-slow" develop
    printf 'import time, unittest\n\n\nclass Slow(unittest.TestCase):\n    def test_slow(self):\n        time.sleep(20)\n' \
        >"$D/wt-slow/pylib/tests/test_slow.py"
    git -C "$D/wt-slow" add -A
    git -C "$D/wt-slow" commit -qm "A slow test"
    python3 - git-land check agent/slow <<'PY'
import signal, subprocess, sys, time
p = subprocess.Popen(sys.argv[1:], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                     preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
for _ in range(300):
    names = subprocess.run(["docker", "ps", "--format", "{{.Names}}"], capture_output=True, text=True).stdout
    if "act-CI-test-python" in names:
        break
    time.sleep(0.2)
time.sleep(2)
p.send_signal(signal.SIGINT)
p.wait()
time.sleep(1)
PY
    check "SIGINT during \`git land check\`: act is stopped with it" sh -c "[ \"\$(pgrep -f '[a]ct pull_request.*$D/repo' | wc -l)\" -eq 0 ]"
    check "SIGINT during \`git land check\`: no container is left running" sh -c "! docker ps --format '{{.Names}}' | grep -q '^act-CI-'"
    check "SIGINT during \`git land check\`: the scratch checkout is removed" sh -c "[ \"\$(find .git/land/worktrees/ -mindepth 1 -maxdepth 1 | wc -l)\" -eq 0 ]"
    # Let the orphaned act (if any) finish, so nothing of this script outlives it.
    for _ in $(seq 1 60); do
        [ "$(our_act)" -eq 0 ] && break
        sleep 1
    done
    [ "$(our_act)" -eq 0 ] && pass "no act process of this repo is left at the end" || fail "an act process is still running"
    run gl check agent/slow
    expect_rc 0 "the interrupted commit is checked for real afterwards: green (nothing was cached)"
fi

# ---------------------------------------------------------------------------
# Run 7: the background runner (only with --runner)
# ---------------------------------------------------------------------------
if [ "$RUNNER" -eq 1 ] && wants 7; then
    section "Run 7: git land run as a background child process"
    fresh run7 '[watch]
branches = ["agent/auto-*"]
settle_seconds = 3
poll_seconds = 2
[batch]
max_commits = 3
max_lines = 0
max_age_hours = 0' "auto_merge = true"
    git-land run >"$D/run.out" 2>&1 &
    RUNNER_PID=$!
    trap 'kill -TERM $RUNNER_PID 2>/dev/null' EXIT
    sleep 2
    kill -0 "$RUNNER_PID" 2>/dev/null && pass "the runner is up (pid $RUNNER_PID, plain child process)" || {
        OUT=$(cat "$D/run.out")
        fail "the runner did not start"
    }
    run gl run --once
    expect_rc 4 "a second runner for the same repository is refused"
    expect_has "already running" "... with a message that names the first"
    t=$(now)
    for n in 1 2 3; do
        git worktree add -q -b "agent/auto-$n" "$D/wt-auto-$n" develop
        echo "auto $n" >"$D/wt-auto-$n/auto-$n.txt"
        git -C "$D/wt-auto-$n" add -A
        git -C "$D/wt-auto-$n" commit -qm "Automatic change $n"
    done
    pass "three commits on three agent branches, each from its own linked worktree; nothing else is touched"
    for _ in $(seq 1 300); do
        [ "$(entry agent/auto-3 state)" = landed ] && [ "$(entry agent/auto-1 state)" = landed ] && break
        sleep 1
    done
    timing "runner: commit -> pickup -> 3 checks -> batch -> PR -> landed" "$(since "$t")"
    for n in 1 2 3; do
        expect_entry "agent/auto-$n" state landed
        check "agent/auto-$n is contained in the remote's develop" landed_in_develop "agent/auto-$n"
    done
    [ "$(batch_field 1 trigger)" = commits ] && pass "the batch was closed by the commits trigger (3/3)" || fail "trigger: $(batch_field 1 trigger)"
    [ "$(gh_calls 'a[:2] == ["pr", "create"]')" -eq 1 ] && pass "exactly one PR" || fail "expected one pr create"
    check "the main checkout is clean and on develop" \
        sh -c '[ -z "$(git status --porcelain)" ] && [ "$(git branch --show-current)" = develop ]'
    [ "$(entry agent/ok-1 state)" = "" ] && pass "branches outside watch.branches were not picked up" || fail "agent/ok-1 was picked up"

    # A slow check, and SIGTERM in the middle of it.
    git worktree add -q -b agent/auto-slow "$D/wt-auto-slow" develop
    printf 'import time, unittest\n\n\nclass Slow(unittest.TestCase):\n    def test_slow(self):\n        time.sleep(40)\n' \
        >"$D/wt-auto-slow/pylib/tests/test_slow.py"
    git -C "$D/wt-auto-slow" add -A
    git -C "$D/wt-auto-slow" commit -qm "A slow test"
    for _ in $(seq 1 150); do
        docker ps --format '{{.Names}}' | grep -q '^act-CI-test-python' && [ "$(entry agent/auto-slow state)" = checking ] && break
        sleep 0.2
    done
    sleep 2
    expect_entry agent/auto-slow state checking "the slow branch is being checked"
    t=$(now)
    kill -TERM "$RUNNER_PID"
    wait "$RUNNER_PID"
    RC=$?
    trap - EXIT
    timing "runner: SIGTERM during a check -> exit" "$(since "$t")"
    OUT=$(cat "$D/run.out")
    expect_rc 0 "SIGTERM: the runner exits 0"
    [ "$(our_act)" -eq 0 ] && pass "no act process is left" || fail "act is still running"
    [ "$(our_containers)" -eq 0 ] && pass "no act-CI-* container is left (docker ps -a)" || {
        OUT=$(docker ps -a --filter name=act-)
        fail "containers left behind"
    }
    [ "$(scratch_dirs)" -eq 0 ] && pass "no scratch checkout is left" || fail "scratch checkouts left behind"
    expect_entry agent/auto-slow state queued "the interrupted branch is back in line"
    OUT=$(cat .git/land/logs/runner.log)
    expect_has "stopping signal=SIGTERM" "runner.log: the stop is logged"
    expect_has "requeue branch=agent/auto-slow" "runner.log: the requeue is logged"
    expect_has "stop reason=SIGTERM act_stopped=1 requeued=1" "runner.log: one act stopped, one entry requeued"
    expect_lacks " error " "runner.log has no error event"
    expect_lacks "panicked" "runner.log has no panic"
    check "the runner printed no error" sh -c "! grep -qi 'error\|panic' '$D/run.out'"
elif wants 7 && [ -n "$ONLY" ]; then
    echo
    echo "== Run 7 skipped: pass --runner"
fi

echo
echo "== Timings"
cat "$TIMINGS"
echo
echo "RESULT: PASSED, $PASSES expectations held, $XFAILS expected failures (open defects), $XPASSES unexpected passes, $(since "$T_ALL")s"
[ "$RUNNER" -eq 1 ] || echo "(run 7, the background runner, was not executed: pass --runner)"
exit 0
