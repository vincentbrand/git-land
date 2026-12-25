#!/usr/bin/env python3
"""Reference classifier for the spike: applies classifier-rules.json to every
fixture and compares the result with expected.json. It is the executable form
of the rule table in notes/act-findings.md, not production code.

    classify.py            check all fixtures (exit 1 on any mismatch)
    classify.py <fixture>  print the classification of one fixture

It classifies from act's OUTPUT plus the list of expected jobs (read from the
fixture's workflow/ directory). Preflight (secrets, OIDC, runner labels) is not
applied here; expected.json records that difference in `from_output`.
"""
import importlib.machinery
import importlib.util
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
FIX = os.path.join(ROOT, "tests", "fixtures", "act")
RULES = json.load(open(os.path.join(HERE, "classifier-rules.json")))

_l = importlib.machinery.SourceFileLoader("act_standin", os.path.join(ROOT, "tests", "standins", "act"))
_s = importlib.util.spec_from_loader("act_standin", _l)
standin = importlib.util.module_from_spec(_s)
_l.exec_module(standin)          # reuse its small workflow reader


def first(rules, text):
    for r in rules:
        if r["contains"] in text:
            return r["reason"]
    return None


def classify_leg(lines):
    """-> (verdict, reason, failed_step) for the lines of one job leg."""
    if any(RULES["skip_marker"] in l.get("msg", "") for l in lines):
        return "unknown", "unsupported-runner", None
    results = [l["jobResult"] for l in lines if "jobResult" in l]
    if not results:
        return "unknown", "no-result", None
    if len(results) > 1:
        return "unknown", "ambiguous-job", None
    if results[0] == "success":
        return "green", "passed", None
    if results[0] == "skipped":      # only printed with -v, at debug level
        skip = next(l for l in lines if l.get("jobResult") == "skipped")
        if "due to 'success()'" in skip.get("msg", ""):
            return "unknown", "upstream-not-green", None
        return "unknown", "skipped-by-condition", None
    if results[0] != "failure":
        return "unknown", "unrecognised-output", None
    forgiven = {tuple(l.get("stepID", [])) for l in lines
                if l.get("msg") == RULES["continue_marker"]}
    for l in lines:
        if l.get("stepResult") == "failure" and l.get("stage") == "Main" \
                and tuple(l.get("stepID", [])) not in forgiven:
            text = "\n".join(x.get("msg", "") for x in lines
                             if x.get("stepID") == l.get("stepID") and x.get("stage") == "Main")
            why = first(RULES["demote_step_failure"], text)
            if why:
                return "unknown", why, l.get("step")
            return "red", "step-failed", l.get("step")
    errors = "\n".join(l.get("msg", "") for l in lines if l.get("level") == "error")
    if any(l.get("stepResult") == "failure" and l.get("stepid") == ["--setup-job"] for l in lines):
        return "unknown", first(RULES["setup_failure"], errors), None
    if any(l.get("stage") == "Pre" and l.get("level") == "error" for l in lines):
        return "unknown", first(RULES["pre_stage_failure"], errors), None
    return "unknown", "failed-without-step", None      # e.g. the sibling legs of a failed matrix leg


def combine(legs):
    if not legs:
        return None
    red = [l for l in legs if l[0] == "red"]
    if red:
        return red[0]
    hard = [l for l in legs if l[0] == "unknown" and l[1] != "failed-without-step"]
    if hard:
        return hard[0]
    if all(l[0] == "green" for l in legs):
        return legs[0]
    return "unknown", "failure-unclassified", None


def classify(fx):
    d = os.path.join(FIX, fx)
    argv = open(os.path.join(d, "argv")).read().split("\n")
    stdout = open(os.path.join(d, "stdout"), encoding="utf-8", errors="replace").read()
    stderr = open(os.path.join(d, "stderr"), encoding="utf-8", errors="replace").read()
    recs, bad = [], False
    for ln in stdout.splitlines():
        try:
            o = json.loads(ln)
            if not isinstance(o, dict):
                raise ValueError
            recs.append(o)
        except ValueError:
            bad = True
    run_reason = None
    for r in RULES["run_rules"]:
        if r["where"] == "stdout-json" and any(x.get(r["field"]) == r["equals"] for x in recs):
            run_reason = r["reason"]
        elif r["where"] == "stderr" and r["contains"] in stderr:
            run_reason = r["reason"]
        elif r["where"] == "stdout" and bad:
            run_reason = r["reason"]
        if run_reason:
            break

    # expected jobs, from the workflow files alone
    args = standin.parse_args([a for a in argv[1:] if a])
    wfdir = os.path.join(d, "workflow")
    wfs = [w for w in (standin.parse_workflow(os.path.join(wfdir, f))
                       for f in sorted(os.listdir(wfdir))) if w]
    only = args.get("--workflows")
    if only and only.endswith((".yml", ".yaml")):
        wfs = [w for w in wfs if w["file"] == os.path.basename(only)]
    by_file = {w["file"]: w for w in wfs}
    planned = standin.planned_jobs(wfs, args)
    seen = {}
    for wf, j in planned:
        seen.setdefault((wf["name"], j["id"]), []).append(wf["file"])

    def legs_for(prefix, jid):
        groups = {}
        for x in recs:
            if x.get("jobID") == jid and x.get("job", "").strip().startswith(prefix + "/"):
                groups.setdefault(json.dumps(x.get("matrix"), sort_keys=True), []).append(x)
        return [classify_leg(v) for v in groups.values()]

    out = {}
    for wf, j in planned:
        key = "%s:%s" % (wf["file"], j["id"])
        if run_reason:
            out[key] = ("unknown", run_reason, None)
            continue
        if len(seen[(wf["name"], j["id"])]) > 1:
            out[key] = ("unknown", "ambiguous-job", None)
            continue
        if j["uses"] and j["uses"].startswith("./"):            # local reusable workflow
            callee = by_file.get(os.path.basename(j["uses"]))
            inner = [combine(legs_for("%s/%s" % (j["name"], callee["name"]), c["id"]))
                     or ("unknown", "no-result", None) for c in callee["jobs"]] if callee else []
            res = combine(inner) if inner else None
        elif j["uses"]:
            res = ("unknown", "reusable-remote", None)
        else:
            res = combine(legs_for(wf["name"], j["id"]))
        out[key] = res
    # jobs without any result line: say why, as far as the workflow file tells
    for _ in planned:
        for wf, j in planned:
            key = "%s:%s" % (wf["file"], j["id"])
            if out[key] is None or out[key][1] == "no-result" and not any(
                    x.get("jobID") == j["id"] for x in recs):
                ups = [out.get("%s:%s" % (wf["file"], n)) for n in j["needs"]]
                if any(u is None for u in ups):
                    continue
                if any(u[0] != "green" for u in ups):
                    out[key] = ("unknown", "upstream-not-green", None)
                elif j["if"] is not None:
                    out[key] = ("unknown", "skipped-by-condition", None)
                else:
                    out[key] = ("unknown", "no-result", None)
    return run_reason, {k: v or ("unknown", "no-result", None) for k, v in out.items()}


def main():
    if len(sys.argv) > 1:
        rr, jobs = classify(sys.argv[1])
        print(json.dumps({"run_reason": rr, "jobs": jobs}, indent=2))
        return 0
    bad = n = 0
    for fx in sorted(os.listdir(FIX)):
        exp = json.load(open(os.path.join(FIX, fx, "expected.json")))
        if exp["kind"] != "run":
            continue
        n += 1
        rr, got = classify(fx)
        want = {}
        for k, v in exp["jobs"].items():
            w = v.get("from_output", v)
            want[k] = (w["verdict"], w["reason"], w.get("failed_step", v.get("failed_step") if "from_output" not in v else None))
        problems = []
        if rr != exp["run_reason"] and not exp["inputs"]["killed_by_engine"]:
            problems.append("run_reason: got %r want %r" % (rr, exp["run_reason"]))
        if rr == "workflow-invalid":       # a real YAML parser cannot list jobs of a broken file
            got = {k: v for k, v in got.items() if k in want}
        for k in sorted(set(want) | set(got)):
            if tuple(got.get(k, ())) != tuple(want.get(k, ())):
                problems.append("%s: got %s want %s" % (k, got.get(k), want.get(k)))
        if problems:
            bad += 1
            print("MISMATCH", fx)
            for p in problems:
                print("   ", p)
    print("%d run fixtures classified, %d mismatching expected.json" % (n, bad))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
