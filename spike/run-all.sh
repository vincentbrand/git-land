#!/usr/bin/env bash
# Re-records every fixture under tests/fixtures/act/ by running real act.
# Needs: act (0.2.89 was used), a running Docker daemon, python3, network access
# (to clone actions/cache, actions/upload-artifact, actions/download-artifact).
# Images used: node:22-trixie-slim (runner), postgres:16-alpine (service),
# node:16-bullseye-slim (pulled by act itself for the unmapped ubuntu-22.04 label),
# alpine/helm:4.3.2 (only because it ships git; used by the git-in-* cases).
# Nothing is pushed anywhere; all repos are throwaway repos under $SPIKE_SCRATCH.
#
#   SPIKE_SCRATCH=/some/tmp/dir ./run-all.sh            # everything (~4 min)
#   SPIKE_SCRATCH=/some/tmp/dir ./run-all.sh mixed pass # only fixtures matching these names
#
# expected.json files are written afterwards by ./expected.py.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
export SPIKE_SCRATCH="${SPIKE_SCRATCH:-${TMPDIR:-/tmp}/git-land-spike}"
mkdir -p "$SPIKE_SCRATCH"
ONLY=("$@")

IMG=node:22-trixie-slim
# Minimal argv: enough to run without prompts.
MIN=(act pull_request --json --rm --pull=false -P "ubuntu-latest=$IMG" -s GITHUB_TOKEN=)
# Recommended argv (see notes/act-findings.md).
FULL=("${MIN[@]}" --action-offline-mode
      -e "{SCRATCH}/event.json"
      --action-cache-path "{SCRATCH}/cache/act"
      --cache-server-path "{SCRATCH}/cache/actcache"
      --artifact-server-path "{SCRATCH}/artifacts" --artifact-server-port 34731)

cat > "$SPIKE_SCRATCH/event.json" <<'JSON'
{
  "action": "opened",
  "number": 1,
  "pull_request": {
    "number": 1,
    "draft": false,
    "head": {"ref": "agent/feature"},
    "base": {"ref": "develop"}
  }
}
JSON

want() { # want <fixture>
  [ ${#ONLY[@]} -eq 0 ] && return 0
  local o; for o in "${ONLY[@]}"; do [ "$o" = "$1" ] && return 0; done; return 1
}
# cap <fixture> <case> [capture options...] -- <full act argv>
cap() { want "$1" || return 0; local f="$1" c="$2"; shift 2; python3 "$HERE/capture.py" "$f" --case "$c" "$@"; }
# full <fixture> <case> [capture options...] [-- extra act args]
full() { want "$1" || return 0
  local f="$1" c="$2"; shift 2; local o=()
  while [ $# -gt 0 ] && [ "$1" != "--" ]; do o+=("$1"); shift; done
  [ $# -gt 0 ] && shift
  python3 "$HERE/capture.py" "$f" --case "$c" ${o[@]+"${o[@]}"} -- "${FULL[@]}" "$@"; }

# ---- the plan's list -------------------------------------------------------
full pass pass
full test-fails test-fails
full secret-missing-fails secret-missing-fails
full secret-missing-silent secret-missing-silent
full secret-provided secret-missing-fails -- -s DEPLOY_TOKEN=s3cr3tvalue
full runs-on-macos runs-on-macos
full runs-on-windows runs-on-windows
full runs-on-unmapped runs-on-unmapped
full runs-on-expr runs-on-expr
full service-container service-container
full service-image-missing service-image-missing
full oidc oidc
full concurrency concurrency
want cache-miss && rm -rf "$SPIKE_SCRATCH/cache/actcache"
full cache-miss cache
full cache-hit cache
full cache-no-server cache -- --no-cache-server
full artifacts artifacts
cap artifacts-no-server artifacts -- "${MIN[@]}" --action-offline-mode --action-cache-path "{SCRATCH}/cache/act"
full artifact-port-zero artifacts -- --artifact-server-port 0
full matrix-pass matrix-pass
full matrix-one-fails matrix-one-fails
full matrix-fail-fast-false matrix-fail-fast-false
full reusable-pass reusable-pass
full reusable-fails reusable-fails
full if-skipped if-skipped
cap if-skipped-no-event if-skipped -- "${MIN[@]}"
full needs-upstream-fails needs-upstream-fails
full needs-skipped needs-skipped
full mixed mixed
full mixed-verbose mixed -- -v
full continue-on-error continue-on-error
full invalid-yaml invalid-yaml
full invalid-schema invalid-schema
full invalid-schema-secrets-in-if secrets-in-if
full invalid-one-of-two invalid-one-of-two
full action-not-downloadable action-not-downloadable
full no-event-match no-event-match
full on-filters on-filters
full multi-workflow multi-workflow
full same-workflow-name-two-files same-name
full no-workflow-name no-name
full step-timeout step-timeout

# ---- infrastructure failures ----------------------------------------------
full docker-down pass --env DOCKER_HOST=unix:///nonexistent/docker.sock
full image-pull-fails-dns pass -- -P ubuntu-latest=registry.invalid/spike/no-such-image:0
full image-pull-fails-notfound pass -- -P ubuntu-latest=docker.io/library/this-image-does-not-exist-spike:0
cap no-actrc-no-platform pass -- act pull_request --json --rm
full hang-sigterm hang --timeout 8
full hang-sigkill hang --timeout 8 --signal KILL
want hang-sigkill && "$HERE/cleanup.sh"

# ---- one invocation per job (-j) -------------------------------------------
for j in lint test mac deploy skipped after-test after-lint docs nosuchjob; do
  full "mixed-j-$j" mixed -- -j "$j"
done
for j in a b c cleanup; do full "needs-j-$j" needs-upstream-fails -- -j "$j"; done
full multi-workflow-j-build multi-workflow -- -j build
full multi-workflow-W-ci multi-workflow -- -W .github/workflows/ci.yml -j build
full multi-workflow-j-publish multi-workflow -- -j publish
full matrix-one-fails-j matrix-one-fails -- -j test
full matrix-leg matrix-one-fails -- -j test --matrix version:18
full reusable-j-call reusable-fails -- -j call
full reusable-j-inner reusable-fails -- -j inner

# ---- listing, dry run, validation, version ---------------------------------
cap list-mixed mixed -- act pull_request --list
cap list-mixed-json mixed -- act pull_request --list --json
cap list-multi-workflow multi-workflow -- act pull_request --list
cap list-all-events multi-workflow -- act --list
cap list-reusable reusable-fails -- act pull_request --list
cap list-matrix matrix-one-fails -- act pull_request --list
cap list-invalid-yaml invalid-one-of-two -- act pull_request --list
cap list-no-event-match no-event-match -- act pull_request --list
cap list-docker-down mixed --env DOCKER_HOST=unix:///nonexistent/docker.sock -- act pull_request --list
full dryrun-mixed mixed -- -n
cap validate-mixed mixed -- act --validate
cap validate-invalid invalid-schema -- act --validate
cap graph-mixed mixed -- act pull_request --graph
cap version pass -- act --version

# ---- working directory, event payload, worktrees ---------------------------
cap context-no-event context -- "${MIN[@]}"
full context-with-event context
full context-worktree-detached context --worktree --dirty
full context-worktree-bind context --worktree --dirty -- --bind
full context-no-gitignore context --dirty -- --use-gitignore=false
full git-in-main-checkout git-in-job -- -P ubuntu-latest=alpine/helm:4.3.2
full git-in-detached-worktree git-in-job --worktree -- -P ubuntu-latest=alpine/helm:4.3.2

# ---- parallel runs ----------------------------------------------------------
# Two repos, same workflow name and job name, started 2 s apart.
if want collide-first; then
  python3 "$HERE/capture.py" collide-first --case collide -- "${MIN[@]}" &
  sleep 2
  python3 "$HERE/capture.py" collide-second --case collide -- "${MIN[@]}" &
  wait
fi
# Same, but the two repos carry a different workflow `name:` (CollideSpike land-A / land-B).
if want collide-renamed-first; then
  python3 "$HERE/capture.py" collide-renamed-first --case collide-a -- "${MIN[@]}" &
  sleep 2
  python3 "$HERE/capture.py" collide-renamed-second --case collide-b -- "${MIN[@]}" &
  wait
fi
# Unique names, but both start the artifact server on the same port.
if want artifact-port-collision-first; then
  python3 "$HERE/capture.py" artifact-port-collision-first --case collide-a -- "${MIN[@]}" --artifact-server-path "{SCRATCH}/artA" --artifact-server-port 34732 &
  sleep 2
  python3 "$HERE/capture.py" artifact-port-collision-second --case collide-b -- "${MIN[@]}" --artifact-server-path "{SCRATCH}/artB" --artifact-server-port 34732 &
  wait
fi
"$HERE/cleanup.sh"
