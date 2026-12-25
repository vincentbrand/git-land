#!/usr/bin/env python3
"""Compact view of a fixture: view.py <fixture-dir>... (drops time/dryrun, truncates)."""
import json, os, sys
NOISE = ("Apple M-series", "newer version of 'act'", "Using docker host")
for fx in sys.argv[1:]:
    print("=" * 20, os.path.basename(fx.rstrip("/")),
          "exit=" + open(os.path.join(fx, "exit_code")).read().strip())
    for stream in ("stdout", "stderr"):
        print("--", stream)
        for l in open(os.path.join(fx, stream), encoding="utf-8", errors="replace"):
            if not l.strip() or any(n in l for n in NOISE):
                continue
            try:
                d = json.loads(l)
                d.pop("time", None); d.pop("dryrun", None)
                print(json.dumps(d, ensure_ascii=False)[:int(os.environ.get("W", "300"))])
            except ValueError:
                print("RAW", l.rstrip()[:300])
