#!/usr/bin/env python3
"""Writes tests/fixtures/act/<fixture>/expected.json from the table below.

The table is the spike's reading of each recorded run, following the rule
table in notes/act-findings.md. Schema of expected.json:

  scenario      fixture name
  kind          "run" (classifiable) | "list" | "validate" | "version" | "graph"
  inputs        what the engine would know besides act's output:
                  event, platforms (labels mapped with -P), secrets (names provided),
                  job_filter (-j value or null), killed_by_engine (timeout fired),
                  dryrun
  run_reason    null, or the reason that applies to the whole run
  overall       "green" | "red" | "unknown" | null (kind != run)
  jobs          { "<workflow file>:<job id>": {
                    verdict      final verdict (preflight + output),
                    reason       reason category (see findings note),
                    decided_by   "output" | "preflight" | "run",
                    failed_step  step name, when a step of the workflow failed,
                    from_output  {verdict, reason}: what the output classifier
                                 alone says, given only the list of expected
                                 jobs. Present only when it differs from the
                                 final verdict (i.e. preflight changes it).
                    note         free text
                  } }
  note          free text
"""
import json
import os

HERE = os.path.dirname(os.path.abspath(__file__))
FIX = os.path.join(os.path.dirname(HERE), "tests", "fixtures", "act")


def g(note=None, **kw):
    return dict(verdict="green", reason="passed", decided_by="output", note=note, **kw)


def r(step, note=None, **kw):
    return dict(verdict="red", reason="step-failed", decided_by="output",
                failed_step=step, note=note, **kw)


def u(reason, by="output", out=None, step=None, note=None):
    d = dict(verdict="unknown", reason=reason, decided_by=by, note=note)
    if step:
        d["failed_step"] = step
    if out:
        d["from_output"] = out
    return d


OUT_GREEN = {"verdict": "green", "reason": "passed"}


def out_red(step):
    return {"verdict": "red", "reason": "step-failed", "failed_step": step}


def pre(reason, out, note=None):
    return u(reason, by="preflight", out=out, note=note)


MIXED = {
    "ci.yml:lint": g(),
    "ci.yml:test": r("Run tests", note="job name is 'Unit tests'; match on jobID"),
    "ci.yml:mac": u("unsupported-runner"),
    "ci.yml:deploy": pre("missing-secret", out_red("Use token"),
                         "secrets.DEPLOY_TOKEN is not provided; the output looks like an ordinary test failure"),
    "ci.yml:skipped": u("skipped-by-condition", note="act prints nothing at all for this job"),
    "ci.yml:after-test": u("upstream-not-green", note="needs test, which failed; act prints nothing"),
    "ci.yml:after-lint": g(),
    "ci.yml:docs": g(),
}
NEEDS = {
    "ci.yml:a": r("Break"),
    "ci.yml:b": u("upstream-not-green"),
    "ci.yml:c": u("upstream-not-green"),
    "ci.yml:cleanup": g("if: always(), so it runs although a failed"),
    "ci.yml:d": g(),
}


def pick(table, *ids):
    return {k: v for k, v in table.items() if k.split(":")[1] in ids}


# fixture: (overall, run_reason, jobs, note, extra inputs)
T = {
    "pass": ("green", None, {"ci.yml:build": g()}, None, {}),
    "test-fails": ("red", None, {"ci.yml:test": r("Run tests")}, None, {}),
    "secret-missing-fails": ("unknown", None, {"ci.yml:deploy": pre(
        "missing-secret", out_red("Use token"))},
        "Indistinguishable from test-fails in the output. Only preflight can tell.", {}),
    "secret-missing-silent": ("unknown", None, {"ci.yml:notify": pre(
        "missing-secret", OUT_GREEN, "FALSE GREEN without preflight: secrets.DEPLOY_TOKEN and vars.DEPLOY_REGION are empty strings and the job passes")},
        "exit 0, jobResult success. The step that depends on the secret is silently skipped.", {}),
    "secret-provided": ("green", None, {"ci.yml:deploy": g()}, None, {"secrets": ["DEPLOY_TOKEN"]}),
    "runs-on-macos": ("unknown", None, {"ci.yml:mac": u("unsupported-runner")},
                      "exit 0 and a single info line. No jobResult.", {}),
    "runs-on-windows": ("unknown", None, {"ci.yml:win": u("unsupported-runner")}, None, {}),
    "runs-on-unmapped": ("unknown", None, {
        "ci.yml:other-ubuntu": pre("unsupported-runner", OUT_GREEN,
                                   "ubuntu-22.04 is not in the -P map; act silently used its built-in default node:16-bullseye-slim and passed"),
        "ci.yml:selfhosted": u("unsupported-runner", note="one skip line per label"),
        "ci.yml:expr": u("unsupported-runner", note="matrix leg macos-latest skipped, leg ubuntu-latest succeeded; a job is only green when no leg was skipped"),
    }, None, {}),
    "runs-on-expr": ("green", None, {"ci.yml:expr": g()}, None, {}),
    "service-container": ("green", None, {"ci.yml:svc-localhost": g(), "ci.yml:svc-hostname": g()}, None, {}),
    "service-image-missing": ("unknown", None, {"ci.yml:svc-bad-image": u("infra-image-pull-failed")}, None, {}),
    "oidc": ("unknown", None, {
        "ci.yml:oidc-silent": pre("oidc", OUT_GREEN, "FALSE GREEN without preflight: ACTIONS_ID_TOKEN_REQUEST_URL is empty and nothing fails"),
        "ci.yml:oidc-required": pre("oidc", out_red("Request OIDC token"), "false red without preflight"),
    }, None, {}),
    "concurrency": ("green", None, {"ci.yml:build": g("concurrency: is accepted and ignored")}, None, {}),
    "cache-miss": ("green", None, {"ci.yml:cached": g()}, None, {}),
    "cache-hit": ("green", None, {"ci.yml:cached": g()}, None, {}),
    "cache-no-server": ("green", None, {"ci.yml:cached": g("actions/cache only warns when there is no cache server")}, None, {}),
    "artifacts": ("green", None, {"ci.yml:produce": g(), "ci.yml:consume": g()}, None, {}),
    "artifacts-no-server": ("unknown", None, {
        "ci.yml:produce": u("act-limitation", step="actions/upload-artifact@v4",
                            note="false red unless demoted: 'Unable to get the ACTIONS_RUNTIME_TOKEN env variable' (no --artifact-server-path)"),
        "ci.yml:consume": u("upstream-not-green"),
    }, None, {}),
    "artifact-port-zero": ("unknown", None, {
        "ci.yml:produce": u("act-limitation", step="actions/upload-artifact@v4",
                            note="--artifact-server-port 0 does not work: 'Failed to CreateArtifact'"),
        "ci.yml:consume": u("upstream-not-green"),
    }, None, {}),
    "matrix-pass": ("green", None, {"ci.yml:test": g("4 legs, each with jobResult success")}, None, {}),
    "matrix-one-fails": ("red", None, {"ci.yml:test": r(
        "Run tests", "leg version=20 failed. ALL three legs print jobResult failure; legs 18 and 22 have no failed step")}, None, {}),
    "matrix-fail-fast-false": ("red", None, {"ci.yml:test": r("Run tests", "leg version=18 failed; the other legs ran to the end and still print jobResult failure")}, None, {}),
    "reusable-pass": ("green", None, {
        "caller.yml:call": g("reusable workflow: act reports its jobs as 'call/Reusable/inner' and 'call/Reusable/inner2', never a jobResult for 'call' itself"),
        "caller.yml:after": g(),
    }, None, {}),
    "reusable-fails": ("red", None, {
        "caller.yml:call": r("Inner tests", "inner failed; inner-mac was skipped (unsupported runner)"),
        "caller.yml:after": u("upstream-not-green"),
    }, None, {}),
    "if-skipped": ("unknown", None, {
        "ci.yml:always-false": u("skipped-by-condition"),
        "ci.yml:push-only": u("skipped-by-condition"),
        "ci.yml:not-draft": g(),
        "ci.yml:base-develop": g("runs because the event payload sets base.ref=develop"),
        "ci.yml:runs": g("its first step has if: false; skipped steps leave no trace"),
    }, "Jobs skipped by `if:` produce no output at all.", {}),
    "if-skipped-no-event": ("unknown", None, {
        "ci.yml:always-false": u("skipped-by-condition"),
        "ci.yml:push-only": u("skipped-by-condition"),
        "ci.yml:not-draft": g("null == false is true in the expression language"),
        "ci.yml:base-develop": u("skipped-by-condition", note="github.base_ref is empty without -e; GitHub would run this job"),
        "ci.yml:runs": g(),
    }, None, {"event_payload": False}),
    "needs-upstream-fails": ("red", None, NEEDS, None, {}),
    "needs-skipped": ("unknown", None, {
        "ci.yml:mac": u("unsupported-runner"),
        "ci.yml:after-mac": u("upstream-not-green", note="act does not run a job whose needed job was skipped for its runner"),
        "ci.yml:cond": u("skipped-by-condition"),
        "ci.yml:after-cond": u("upstream-not-green"),
    }, "exit 0, four jobs, one output line", {}),
    "mixed": ("red", None, MIXED, "stderr names one failed job only, and by job name", {}),
    "mixed-verbose": ("red", None, MIXED, "-v adds debug lines; skipped jobs get a line with \"jobResult\": \"skipped\" and msg \"Skipping job '<id>' due to '<expr>'\"", {}),
    "continue-on-error": ("red", None, {
        "ci.yml:step-coe": g("a step failed with continue-on-error: stepResult failure but jobResult success"),
        "ci.yml:job-coe": r("Experimental", "job-level continue-on-error: act reports failure and exits 1; GitHub shows the job failed without failing the run"),
    }, None, {}),
    "invalid-yaml": ("unknown", "workflow-invalid", {}, "no job can be enumerated", {}),
    "invalid-schema": ("unknown", "workflow-invalid", {
        "ci.yml:build": u("workflow-invalid", by="run"),
        "ci.yml:needs-ghost": u("workflow-invalid", by="run"),
    }, "parses as YAML, fails act's schema check", {}),
    "invalid-schema-secrets-in-if": ("unknown", "workflow-invalid", {"ci.yml:notify": u("workflow-invalid", by="run")}, "secrets.* inside a step `if:` is rejected by act's schema check (GitHub rejects it too)", {}),
    "invalid-one-of-two": ("unknown", "workflow-invalid", {"good.yml:good": u("workflow-invalid", by="run", note="one broken file stops every workflow")}, None, {}),
    "action-not-downloadable": ("unknown", None, {"ci.yml:build": u("action-download-failed")}, None, {}),
    "no-event-match": ("unknown", "no-jobs-for-event", {}, "exit 1, never green", {}),
    "on-filters": ("green", None, {"ci.yml:filtered": g("act ignores branches/paths/types filters; GitHub would not run this job for this PR")}, None, {}),
    "multi-workflow": ("red", None, {
        "ci.yml:build": g(), "lint.yml:build": r("Lint build"), "lint.yml:push-job": g(),
    }, "jobID 'build' exists in two workflows; tell them apart by the workflow name prefix of `job`", {}),
    "same-workflow-name-two-files": ("unknown", None, {
        "one.yml:build": pre("ambiguous-job", {"verdict": "unknown", "reason": "ambiguous-job"}),
        "two.yml:build": pre("ambiguous-job", {"verdict": "unknown", "reason": "ambiguous-job"}),
    }, "Two files, same workflow name and job id: identical `job` and `jobID`, and the two jobs fight over one container name.", {}),
    "no-workflow-name": ("green", None, {"unnamed.yml:build": g("workflow name falls back to the file name")}, None, {}),
    "step-timeout": ("unknown", None, {
        "ci.yml:step-timeout": u("step-timeout", step="Slow step", note="step timeout-minutes is honoured: 'context deadline exceeded'"),
        "ci.yml:job-timeout": g("job-level timeout-minutes: 1 was IGNORED (ran 80 s and passed); GitHub would cancel it"),
    }, None, {}),
    "docker-down": ("unknown", None, {"ci.yml:build": u("infra-docker-unavailable")}, None, {}),
    "image-pull-fails-dns": ("unknown", None, {"ci.yml:build": u("infra-image-pull-failed")}, None, {}),
    "image-pull-fails-notfound": ("unknown", None, {"ci.yml:build": u("infra-image-pull-failed")}, None, {}),
    "no-actrc-no-platform": ("unknown", "act-fatal", {"ci.yml:build": u("act-fatal", by="run")},
                             "no -P and no actrc: act asks an interactive question, gets EOF and dies", {}),
    "hang-sigterm": ("unknown", "timeout", {"ci.yml:hang": u("timeout", by="run", out={"verdict": "unknown", "reason": "cancelled", "failed_step": "Hang"},
                     note="false red unless handled: act reports the killed step as a failed Main step and the job as failed")},
                     None, {"killed_by_engine": True}),
    "hang-sigkill": ("unknown", "timeout", {"ci.yml:hang": u("timeout", by="run", out={"verdict": "unknown", "reason": "no-result"})},
                     "container is left running after SIGKILL", {"killed_by_engine": True}),
    # one invocation per job
    "mixed-j-lint": ("green", None, pick(MIXED, "lint"), None, {"job_filter": "lint"}),
    "mixed-j-test": ("red", None, pick(MIXED, "test"), None, {"job_filter": "test"}),
    "mixed-j-mac": ("unknown", None, pick(MIXED, "mac"), None, {"job_filter": "mac"}),
    "mixed-j-deploy": ("unknown", None, pick(MIXED, "deploy"), None, {"job_filter": "deploy"}),
    "mixed-j-skipped": ("unknown", None, pick(MIXED, "skipped"), "exit 0 and empty stdout", {"job_filter": "skipped"}),
    "mixed-j-after-test": ("red", None, pick(MIXED, "test", "after-test"), "-j runs the needed job too; only `test` appears in the output", {"job_filter": "after-test"}),
    "mixed-j-after-lint": ("green", None, pick(MIXED, "lint", "after-lint"), None, {"job_filter": "after-lint"}),
    "mixed-j-docs": ("green", None, pick(MIXED, "docs"), None, {"job_filter": "docs"}),
    "mixed-j-nosuchjob": ("unknown", "no-jobs-for-event", {}, None, {"job_filter": "nosuchjob"}),
    "needs-j-a": ("red", None, pick(NEEDS, "a"), None, {"job_filter": "a"}),
    "needs-j-b": ("red", None, pick(NEEDS, "a", "b"), None, {"job_filter": "b"}),
    "needs-j-c": ("red", None, pick(NEEDS, "a", "b", "c"), None, {"job_filter": "c"}),
    "needs-j-cleanup": ("red", None, pick(NEEDS, "a", "cleanup"), None, {"job_filter": "cleanup"}),
    "multi-workflow-j-build": ("red", None, {"ci.yml:build": g(), "lint.yml:build": r("Lint build")}, "-j build runs the job of that id in every workflow", {"job_filter": "build"}),
    "multi-workflow-W-ci": ("green", None, {"ci.yml:build": g()}, None, {"job_filter": "build"}),
    "multi-workflow-j-publish": ("unknown", None, {"release.yml:publish": pre(
        "not-expected-for-event", OUT_GREEN, "-j bypasses the event filter: release.yml only listens to push")}, None, {"job_filter": "publish"}),
    "matrix-one-fails-j": ("red", None, {"ci.yml:test": r("Run tests")}, None, {"job_filter": "test"}),
    "matrix-leg": ("unknown", None, {"ci.yml:test": pre("partial-matrix", OUT_GREEN, "--matrix version:18 ran one leg of three")}, None, {"job_filter": "test"}),
    "reusable-j-call": ("red", None, {"caller.yml:call": r("Inner tests")}, None, {"job_filter": "call"}),
    "reusable-j-inner": ("unknown", None, {"reusable.yml:inner": pre("not-expected-for-event", out_red("Inner tests"), "-j reaches into the workflow_call-only file")}, None, {"job_filter": "inner"}),
    "dryrun-mixed": ("unknown", "dry-run", {k: u("dry-run", by="run", out=None) for k in MIXED},
                     "FALSE GREEN hazard: -n prints jobResult success for every job (also the failing ones), with \"dryrun\": true", {"dryrun": True}),
    # working directory
    "context-no-event": ("green", None, {"ci.yml:ctx": g()}, "github.ref is 'refs/pull/%!f(<nil>)/merge', base_ref empty", {"event_payload": False}),
    "context-with-event": ("green", None, {"ci.yml:ctx": g()}, None, {}),
    "context-worktree-detached": ("green", None, {"ci.yml:ctx": g()}, "untracked and modified files are copied, gitignored ones are not; .git is a file", {}),
    "context-worktree-bind": ("green", None, {"ci.yml:ctx": g()}, "--bind: the job sees (and can write) the real worktree, ignored files included", {}),
    "context-no-gitignore": ("green", None, {"ci.yml:ctx": g()}, None, {}),
    "git-in-main-checkout": ("green", None, {"ci.yml:git": g()}, None, {}),
    "git-in-detached-worktree": ("unknown", None, {"ci.yml:git": u("act-limitation", step="Use git",
                                 note="false red unless demoted: 'fatal: not a git repository' because .git of a linked worktree points to a host path")}, None, {}),
    # parallel runs
    "collide-first": ("unknown", None, {"ci.yml:slow": u("container-killed", step="Work", note="false red unless demoted: the second run removed this run's container (exitcode 137)")}, None, {}),
    "collide-second": ("green", None, {"ci.yml:slow": g("nothing in this output shows that it shared a container name with another run; isolation must prevent this")}, None, {}),
    "collide-renamed-first": ("green", None, {"ci.yml:slow": g()}, None, {}),
    "collide-renamed-second": ("green", None, {"ci.yml:slow": g()}, None, {}),
    "artifact-port-collision-first": ("green", None, {"ci.yml:slow": g()}, None, {}),
    "artifact-port-collision-second": ("unknown", "act-fatal", {"ci.yml:slow": u("act-fatal", by="run")}, "listen tcp ...: bind: address already in use", {}),
}
OTHER = {"list": ["list-mixed", "list-mixed-json", "list-multi-workflow", "list-all-events",
                  "list-reusable", "list-matrix", "list-invalid-yaml", "list-no-event-match",
                  "list-docker-down"],
         "validate": ["validate-mixed", "validate-invalid"],
         "graph": ["graph-mixed"], "version": ["version"]}


def main():
    names = sorted(d for d in os.listdir(FIX) if os.path.isdir(os.path.join(FIX, d)))
    kinds = {n: k for k, v in OTHER.items() for n in v}
    missing = [n for n in names if n not in T and n not in kinds]
    extra = [n for n in list(T) + list(kinds) if n not in names]
    if missing or extra:
        raise SystemExit("table out of step with fixtures: missing %s, extra %s" % (missing, extra))
    for n in names:
        argv = open(os.path.join(FIX, n, "argv")).read().split("\n")
        if n in kinds:
            doc = {"scenario": n, "kind": kinds[n], "overall": None, "run_reason": None,
                   "jobs": {}, "note": "not a run; nothing to classify"}
        else:
            overall, run_reason, jobs, note, extra_in = T[n]
            inputs = {"event": "pull_request", "platforms": ["ubuntu-latest"], "secrets": [],
                      "job_filter": None, "killed_by_engine": False,
                      "dryrun": "-n" in argv, "event_payload": "-e" in argv}
            inputs.update(extra_in)
            clean = {}
            for k, v in jobs.items():
                v = {a: b for a, b in v.items() if b is not None}
                clean[k] = v
            doc = {"scenario": n, "kind": "run", "inputs": inputs, "run_reason": run_reason,
                   "overall": overall, "jobs": clean}
            if note:
                doc["note"] = note
            # sanity: overall follows from the job verdicts
            vs = [j["verdict"] for j in clean.values()]
            calc = "red" if "red" in vs else "unknown" if ("unknown" in vs or run_reason or not vs) else "green"
            assert calc == overall, (n, calc, overall)
        with open(os.path.join(FIX, n, "expected.json"), "w") as f:
            json.dump(doc, f, indent=2, ensure_ascii=False)
            f.write("\n")
    print("wrote expected.json for %d fixtures" % len(names))


if __name__ == "__main__":
    main()
