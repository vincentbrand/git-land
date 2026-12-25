#!/usr/bin/env bash
# Self-test for the act stand-in. Needs bash, git and python3 (3.9+). No Docker, no act.
#   tests/standins/selftest.sh
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
ACT="$HERE/act"
FIX="$(cd "$HERE/../fixtures/act" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/act-standin-selftest.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
unset ACT_STANDIN_RULES ACT_STANDIN_SCENARIO ACT_STANDIN_LOG ACT_STANDIN_VERSION \
      ACT_STANDIN_SLEEP ACT_STANDIN_SLEEP_AT ACT_STANDIN_DOCKER_DOWN ACT_STANDIN_FIXTURES \
      ACT_STANDIN_ON_SIGTERM
pass=0; fail=0
ok()   { pass=$((pass+1)); printf '  ok    %s\n' "$1"; }
bad()  { fail=$((fail+1)); printf '  FAIL  %s\n' "$1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

BASE=(pull_request --json --rm --pull=false -P ubuntu-latest=node:22-trixie-slim -s GITHUB_TOKEN=
      --action-offline-mode -e /dev/null --artifact-server-path "$TMP/art" --artifact-server-port 34999)

# newrepo <name> <spike case to take workflows from>
newrepo() {
  local d="$TMP/$1"; mkdir -p "$d/.github/workflows"
  cp "$FIX/$2/workflow/"*.yml "$d/.github/workflows/"
  ( cd "$d" && git init -q . && git add -A &&
    git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false commit -q -m init )
  echo "$d"
}
# run <dir> [VAR=val ...] -- <act args>   -> $TMP/out $TMP/err $TMP/code
run() {
  local d="$1"; shift; local envs=()
  while [ "$1" != "--" ]; do envs+=("$1"); shift; done; shift
  ( cd "$d" && env ${envs[@]+"${envs[@]}"} "$ACT" "$@" >"$TMP/out" 2>"$TMP/err"; echo $? >"$TMP/code" )
}
same_as_fixture() { # same_as_fixture <fixture>
  cmp -s "$TMP/out" "$FIX/$1/stdout" && cmp -s "$TMP/err" "$FIX/$1/stderr" &&
  [ "$(cat "$TMP/code")" = "$(cat "$FIX/$1/exit_code")" ]
}

echo "version"
check "--version prints an act-like line" '[ "$("$ACT" --version)" = "act version 0.2.89" ]'
check "ACT_STANDIN_VERSION overrides it" '[ "$(ACT_STANDIN_VERSION=0.3.1 "$ACT" --version)" = "act version 0.3.1" ]'
check "real fixture has the same shape" 'grep -Eq "^act version [0-9.]+$" "$FIX/version/stdout"'

echo "replay is byte-identical to the recorded fixture"
R="$(newrepo replay pass)"
for s in pass test-fails mixed runs-on-macos secret-missing-silent matrix-one-fails needs-upstream-fails \
         docker-down image-pull-fails-notfound invalid-yaml no-event-match hang-sigterm dryrun-mixed \
         action-not-downloadable reusable-fails; do
  run "$R" ACT_STANDIN_SCENARIO=$s -- "${BASE[@]}"
  check "replay $s (stdout, stderr, exit code)" "same_as_fixture $s"
done

echo "scenario selection priority"
run "$R" -- "${BASE[@]}";                         check "default scenario is pass" "same_as_fixture pass"
run "$R" ACT_STANDIN_SCENARIO=test-fails -- "${BASE[@]}"; check "env selects" "same_as_fixture test-fails"
echo "runs-on-macos" > "$R/.act-scenario"
run "$R" ACT_STANDIN_SCENARIO=test-fails -- "${BASE[@]}"; check ".act-scenario beats env" "same_as_fixture runs-on-macos"
cat > "$TMP/rules.json" <<'EOF'
{"rules": [
  {"when": {"all": [{"file_exists": "clash-a.txt"}, {"file_exists": "clash-b.txt"}]}, "scenario": "test-fails"},
  {"when": {"file_contains": {"path": "src/app.txt", "text": "BROKEN"}}, "scenario": "docker-down"},
  {"when": {"file_exists": "per-job.txt"}, "scenario": "mixed",
   "per_job": {"lint": "pass", "special": {"jobs": {"special": "failure"}, "discover": false}}},
  {"when": {"file_absent": "tracked-marker.txt", "file_exists": "needs-marker.txt"}, "scenario": "needs-upstream-fails"}
]}
EOF
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}"
check "no rule matches -> falls through to .act-scenario" "same_as_fixture runs-on-macos"
touch "$R/clash-a.txt"
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}"
check "all-of with one file missing does not match" "same_as_fixture runs-on-macos"
touch "$R/clash-b.txt"
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}"
check "rule on merged content (both files present) beats .act-scenario" "same_as_fixture test-fails"
rm "$R/clash-a.txt"; mkdir -p "$R/src"; echo "all fine" > "$R/src/app.txt"
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}"
check "file_contains without the text does not match" "same_as_fixture runs-on-macos"
echo "this is BROKEN" > "$R/src/app.txt"
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}"
check "file_contains matches" "same_as_fixture docker-down"
rm -r "$R/src"; touch "$R/needs-marker.txt"
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}"
check "file_absent + file_exists in one condition" "same_as_fixture needs-upstream-fails"
rm "$R/needs-marker.txt"; touch "$R/per-job.txt"
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}"
check "rule scenario without -j" "same_as_fixture mixed"
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}" -j lint
check "per_job override for -j lint (a recorded scenario, filtered: no such job in it)" \
  'grep -q "Could not find any stages to run" "$TMP/err" && [ "$(cat "$TMP/code")" = 1 ]'
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}" -j special
check "per_job override with an inline synthetic spec" \
  'grep -q "\"jobID\":\"special\",\"jobResult\":\"failure\"" "$TMP/out" && [ "$(cat "$TMP/code")" = 1 ]'
run "$R" ACT_STANDIN_RULES="$TMP/rules.json" -- "${BASE[@]}" -j test
check "-j without a per_job entry uses the rule's scenario (recorded -j fixture)" "same_as_fixture mixed-j-test"
rm "$R/per-job.txt" "$R/.act-scenario" "$R/clash-b.txt"
echo '{"jobs": {"build": "failure"}}' > "$R/.act-scenario.json"
run "$R" ACT_STANDIN_SCENARIO=pass -- "${BASE[@]}"
check ".act-scenario.json (synthetic spec) beats env" 'grep -q "\"jobResult\":\"failure\"" "$TMP/out"'
rm "$R/.act-scenario.json"

echo "-j on recorded scenarios behaves like real act"
for j in lint test mac deploy skipped after-test after-lint docs nosuchjob; do
  run "$R" ACT_STANDIN_SCENARIO=mixed -- "${BASE[@]}" -j $j
  check "mixed -j $j equals the recorded per-job run" "same_as_fixture mixed-j-$j"
done
python3 - "$FIX" "$ACT" "$R" "$TMP" <<'EOF' && ok "filtering (no recorded -j fixture) keeps the job and its needs, like real act" || bad "-j filtering"
import json, os, subprocess, sys
fix, act, repo, tmp = sys.argv[1:]
def ids(text):
    return sorted({json.loads(l)["jobID"] for l in text.splitlines()})
env = dict(os.environ, ACT_STANDIN_SCENARIO="needs-upstream-fails", ACT_STANDIN_FIXTURES=os.path.join(tmp, "fx"))
os.makedirs(env["ACT_STANDIN_FIXTURES"], exist_ok=True)
dst = os.path.join(env["ACT_STANDIN_FIXTURES"], "needs-upstream-fails")
if not os.path.exists(dst):
    subprocess.check_call(["cp", "-R", os.path.join(fix, "needs-upstream-fails"), dst])
for job in ("a", "b", "c", "cleanup"):
    p = subprocess.run([act, "pull_request", "--json", "-j", job], cwd=repo, env=env,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    real = open(os.path.join(fix, "needs-j-" + job, "stdout")).read()
    assert ids(p.stdout.decode()) == ids(real), (job, ids(p.stdout.decode()), ids(real))
    assert p.returncode == int(open(os.path.join(fix, "needs-j-" + job, "exit_code")).read()), job
    assert b"Error: Job 'a' failed" in p.stderr, job
EOF

echo "synthetic output has the structure of real act output"
M="$(newrepo synth mixed)"
SPEC='{"jobs": {"test": "failure", "mac": "skipped-unsupported-runner", "deploy": "missing-secret", "skipped": "skipped"}}'
run "$M" "ACT_STANDIN_SCENARIO=$SPEC" -- "${BASE[@]}"
cp "$TMP/out" "$TMP/synth-mixed.out"; cp "$TMP/err" "$TMP/synth-mixed.err"
python3 - "$TMP/synth-mixed.out" "$FIX/mixed/stdout" "$TMP/synth-mixed.err" "$FIX/mixed/stderr" "$(cat "$TMP/code")" "$(cat "$FIX/mixed/exit_code")" <<'EOF' && ok "mixed: same jobs, labels, JSON keys, marker lines and result fields as the real run" || bad "synthetic mixed differs structurally from the real run"
import json, re, sys
synth, real, serr, rerr, scode, rcode = sys.argv[1:]
def shape(path):
    out = {}
    for l in open(path, encoding="utf-8"):
        d = json.loads(l)
        if d.get("raw_output"):
            continue                      # the steps' own output is not act's format
        msg = re.sub(r"\[[0-9.]+m?s\]", "[T]", d["msg"])
        out.setdefault(d["jobID"], []).append(
            (tuple(sorted(d)), d["job"], d["level"], msg, d.get("stepResult"), d.get("jobResult"),
             d.get("stage"), d.get("step"), tuple(d.get("stepID", d.get("stepid", []))), d["dryrun"], d["matrix"]))
    return out
a, b = shape(synth), shape(real)
assert sorted(a) == sorted(b), ("jobs", sorted(a), sorted(b))
for job in b:
    assert a[job] == b[job], (job, [x for x in zip(a[job], b[job]) if x[0] != x[1]][:1])
assert scode == rcode == "1"
kind = lambda p: sorted({re.sub(r"'.*'", "'X'", l.strip()) for l in open(p) if l.startswith("Error:")})
assert kind(serr) == kind(rerr), (kind(serr), kind(rerr))
EOF
run "$M" "ACT_STANDIN_SCENARIO=$SPEC" -- "${BASE[@]}" -j after-test
check "synthetic -j after-test: runs the needed job, prints nothing for after-test (as real act)" \
  '[ "$(python3 -c "import json,sys; print(sorted({json.loads(l)[\"jobID\"] for l in open(sys.argv[1])}))" "$TMP/out")" = "['"'"'test'"'"']" ] && [ "$(cat "$TMP/code")" = 1 ]'
run "$M" "ACT_STANDIN_SCENARIO=$SPEC" -- "${BASE[@]}" -j nosuchjob
check "synthetic -j <unknown job>: act's 'no stages' error, exit 1" 'grep -q "Could not find any stages to run" "$TMP/err" && [ ! -s "$TMP/out" ] && [ "$(cat "$TMP/code")" = 1 ]'
run "$M" "ACT_STANDIN_SCENARIO=$SPEC" -- "${BASE[@]}" -j skipped
check "synthetic -j <skipped job>: exit 0 and empty stdout (as real act)" '[ ! -s "$TMP/out" ] && [ "$(cat "$TMP/code")" = 0 ]'
run "$M" ACT_STANDIN_SCENARIO=auto-pass -- "${BASE[@]}"
check "auto-pass: every job of the working tree's workflows succeeds, exit 0" \
  '[ "$(grep -c "\"jobResult\":\"success\"" "$TMP/out")" = 8 ] && ! grep -q "\"jobResult\":\"failure\"" "$TMP/out" && [ "$(cat "$TMP/code")" = 0 ]'
run "$M" ACT_STANDIN_SCENARIO=auto-pass -- "${BASE[@]}" -n
check "dry run marks every line dryrun:true (and, like real act, says success)" \
  '! grep -q "\"dryrun\":false" "$TMP/out" && grep -q "\"dryrun\":true.*\"jobResult\":\"success\"" "$TMP/out"'
X="$(newrepo matrix matrix-one-fails)"
run "$X" 'ACT_STANDIN_SCENARIO={"jobs": {"test": {"result": "failure", "matrix": [{"version": 18}, {"version": 20}, {"version": 22}], "failing_legs": [1]}}}' -- "${BASE[@]}"
check "matrix: one failing leg, all legs print jobResult failure (as real act)" \
  '[ "$(grep -c "\"jobResult\":\"failure\"" "$TMP/out")" = 3 ] && [ "$(grep -c "\"stepResult\":\"failure\"" "$TMP/out")" = 1 ] && grep -q "\"matrix\":{\"version\":20}" "$TMP/out"'
run "$M" -- pull_request --list
check "--list prints the table real act prints (rows in any order)" \
  'diff <(sort "$TMP/out") <(sort "$FIX/list-mixed/stdout") >/dev/null && [ "$(cat "$TMP/code")" = 0 ]'

echo "controls"
run "$M" ACT_STANDIN_SCENARIO=garbage -- "${BASE[@]}"
check "garbage: unparsable stdout, exit 0" '[ -s "$TMP/out" ] && ! python3 -c "import json,sys; [json.loads(l) for l in open(sys.argv[1], errors=\"replace\")]" "$TMP/out" 2>/dev/null && [ "$(cat "$TMP/code")" = 0 ]'
run "$M" ACT_STANDIN_SCENARIO=auto-pass ACT_STANDIN_DOCKER_DOWN=1 -- "${BASE[@]}"
check "ACT_STANDIN_DOCKER_DOWN: every started job fails in 'Set up job', exit 1" \
  'grep -q "failed to connect to the docker API" "$TMP/out" && grep -q "\"stepResult\":\"failure\",\"stepid\":\[\"--setup-job\"\]" "$TMP/out" && ! grep -q "\"stage\":\"Main\"" "$TMP/out" && [ "$(cat "$TMP/code")" = 1 ]'
run "$M" 'ACT_STANDIN_SCENARIO={"scenario": "pass", "exit_code": 7}' -- "${BASE[@]}"
check "exit_code override on a recorded scenario" 'cmp -s "$TMP/out" "$FIX/pass/stdout" && [ "$(cat "$TMP/code")" = 7 ]'
run "$M" -- pull_request --json --no-such-flag
check "unknown flag: exit 1 with act's error text" 'grep -q "^Error: unknown flag: --no-such-flag" "$TMP/err" && [ "$(cat "$TMP/code")" = 1 ]'

echo "hanging and being killed"
python3 - "$ACT" "$M" "$TMP" <<'EOF' && ok "sleep_seconds hangs; SIGTERM and SIGKILL to the process group end it at once; the invocation is logged" || bad "hang/kill"
import json, os, signal, subprocess, sys, time
act, repo, tmp = sys.argv[1:]
log = os.path.join(tmp, "hang.log")
for sig, spec in ((signal.SIGTERM, '{"scenario": "pass", "sleep_seconds": 60}'),
                  (signal.SIGKILL, '{"scenario": "pass", "sleep_seconds": 60, "sleep_at": "mid"}'),
                  (signal.SIGTERM, "auto-hang")):
    env = dict(os.environ, ACT_STANDIN_SCENARIO=spec, ACT_STANDIN_LOG=log)
    p = subprocess.Popen([act, "pull_request", "--json"], cwd=repo, env=env, start_new_session=True,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    time.sleep(1.0)
    assert p.poll() is None, "should still be sleeping"
    t0 = time.time()
    os.killpg(p.pid, sig)
    out, _ = p.communicate(timeout=5)
    assert time.time() - t0 < 2, "did not die promptly"
    assert p.returncode == -sig, p.returncode
    if spec == "auto-hang":
        assert out and b"jobResult" not in out, "auto-hang prints the start of each job and no result"
    if "mid" in spec:
        assert out and b"jobResult" not in out, "sleep_at=mid prints the first half only"
env = dict(os.environ, ACT_STANDIN_SCENARIO="pass", ACT_STANDIN_SLEEP="60", ACT_STANDIN_ON_SIGTERM="cancel", ACT_STANDIN_LOG=log)
p = subprocess.Popen([act, "pull_request", "--json"], cwd=repo, env=env, start_new_session=True,
                     stdout=subprocess.PIPE, stderr=subprocess.PIPE)
time.sleep(1.0); os.killpg(p.pid, signal.SIGTERM)
_, err = p.communicate(timeout=5)
assert p.returncode == 1 and b"Error: context canceled" in err, (p.returncode, err)
recs = [json.loads(l) for l in open(log)]
assert len(recs) == 4 and all(r["kind"] == "run" for r in recs), recs
EOF

echo "invocation log"
LOG="$TMP/inv.log"
H="$(git -C "$M" rev-parse HEAD)"
run "$M" ACT_STANDIN_LOG="$LOG" ACT_STANDIN_SCENARIO=auto-pass -- "${BASE[@]}" -j lint
run "$M" ACT_STANDIN_LOG="$LOG" -- --version
run "$M" ACT_STANDIN_LOG="$LOG" -- pull_request --list
python3 - "$LOG" "$M" "$H" <<'EOF' && ok "one JSON line per invocation with argv, cwd, HEAD, scenario, timestamp" || bad "log content"
import json, os, sys
log, repo, head = sys.argv[1:]
r = [json.loads(l) for l in open(log)]
assert [x["kind"] for x in r] == ["run", "version", "list"], r
run = r[0]
assert run["argv"][0] == "pull_request" and run["argv"][-2:] == ["-j", "lint"], run["argv"]
assert os.path.realpath(run["cwd"]) == os.path.realpath(repo)
assert run["head"] == head and run["scenario"] == "auto-pass" and run["source"] == "env"
assert run["job"] == "lint" and run["event"] == "pull_request" and run["exit_code"] == 0
assert run["ts"] and isinstance(run["epoch"], float)
EOF
check "no ACT_STANDIN_LOG, no log file" '( cd "$M" && "$ACT" --version >/dev/null ) && [ "$(wc -l < "$LOG" | tr -d " ")" = 3 ]'
CL="$TMP/concurrent.log"
for i in $(seq 1 60); do ( cd "$M" && ACT_STANDIN_LOG="$CL" ACT_STANDIN_SCENARIO=auto-pass "$ACT" "${BASE[@]}" -j "job-$i" >/dev/null 2>&1 ) & done; wait
check "60 concurrent invocations -> 60 intact JSON lines" \
  '[ "$(python3 -c "import json,sys; print(len({json.loads(l)[\"job\"] for l in open(sys.argv[1])}))" "$CL")" = 60 ] && [ "$(wc -l < "$CL" | tr -d " ")" = 60 ]'

echo
echo "$pass passed, $fail failed (python: $(python3 -c 'import sys; print(sys.version.split()[0])'))"
[ "$fail" -eq 0 ]
