#!/usr/bin/env python3
"""One-screen summary of fixtures: per job the result lines act printed.
summ.py <fixture-dir>..."""
import json, os, sys
for fx in sys.argv[1:]:
    name = os.path.basename(fx.rstrip("/"))
    code = open(os.path.join(fx, "exit_code")).read().strip()
    dur = open(os.path.join(fx, "duration_seconds")).read().strip()
    print("== %s  exit=%s  %ss" % (name, code, dur))
    for l in open(os.path.join(fx, "stdout"), encoding="utf-8", errors="replace"):
        try:
            d = json.loads(l)
        except ValueError:
            print("   RAW stdout:", l.rstrip()[:160]); continue
        if not isinstance(d, dict):
            print("   RAW stdout:", l.rstrip()[:160]); continue
        m = d.get("msg", "")
        tag = None
        if "jobResult" in d: tag = "jobResult=" + d["jobResult"]
        elif d.get("stepResult") in ("failure", "skipped") : tag = "stepResult=%s stage=%s step=%r" % (d["stepResult"], d.get("stage"), d.get("step"))
        elif "Skipping unsupported platform" in m: tag = "SKIP-PLATFORM " + m.split("--")[-1].strip()
        elif d.get("level") in ("error", "warning", "fatal"): tag = "%s stage=%s step=%r: %s" % (d["level"], d.get("stage"), d.get("step"), m.strip()[:110])
        elif "job" not in d: tag = "NOJOB %s: %s" % (d.get("level"), m.strip()[:120])
        if tag:
            mx = d.get("matrix") or ""
            print("   %-26r %-12s %s %s" % (d.get("job"), d.get("jobID"), mx, tag))
    for l in open(os.path.join(fx, "stderr"), encoding="utf-8", errors="replace"):
        if not l.strip() or "Apple M-series" in l or "newer version" in l or "Using docker host" in l: continue
        print("   stderr:", l.rstrip()[:200])
