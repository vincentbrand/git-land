#!/usr/bin/env python3
"""Run real `act` against one spike case and record the result as a fixture.

    capture.py <fixture> --case <case> [--env K=V]... [--timeout SEC]
               [--signal TERM|KILL] [--worktree] [--dirty] -- <act argv...>

* <case> is a directory under spike/cases/ holding `workflows/*.yml`
  (copied to .github/workflows/ of a throwaway repo) and optionally `files/`
  (copied to the repo root).
* The throwaway repo is created under $SPIKE_SCRATCH/repos/<fixture>
  (SPIKE_SCRATCH defaults to $TMPDIR/git-land-spike). Nothing is pushed anywhere.
* The fixture is written to tests/fixtures/act/<fixture>/:
    stdout, stderr, exit_code, argv (one argument per line), env (overrides,
    if any), duration_seconds, workflow/ (copy of the workflow files).
  expected.json is NOT written here; it is maintained by spike/expected.py.
* Placeholders in the act argv: {SCRATCH} -> scratch root, {WORKDIR} -> repo.
* Sanitising: the repo path, the scratch root, $HOME and the host LAN address
  are replaced by /WORKDIR, /SCRATCH, /HOME and HOSTIP. Nothing else is edited.

--worktree  run act in a detached linked worktree (git worktree add --detach)
            instead of the main checkout.
--dirty     add an untracked file, a gitignored file and an uncommitted
            modification before running (to see what act copies).
--timeout   kill act's process group after SEC seconds (default signal TERM).
            exit_code is then recorded as 128+signal.
"""
import argparse
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
FIXTURES = os.path.join(ROOT, "tests", "fixtures", "act")
SCRATCH = os.path.realpath(
    os.environ.get("SPIKE_SCRATCH")
    or os.path.join(os.environ.get("TMPDIR", "/tmp"), "git-land-spike")
)
GIT = ["git", "-c", "user.name=spike", "-c", "user.email=spike@example.invalid",
       "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"]


def sh(args, cwd):
    subprocess.run(args, cwd=cwd, check=True, stdout=subprocess.DEVNULL)


def host_ip():
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.connect(("192.0.2.1", 9))
        ip = s.getsockname()[0]
        s.close()
        return ip
    except OSError:
        return None


def main():
    if "--" not in sys.argv:
        sys.exit(__doc__)
    cut = sys.argv.index("--")
    act_args = sys.argv[cut + 1:]
    ap = argparse.ArgumentParser()
    ap.add_argument("fixture")
    ap.add_argument("--case", required=True)
    ap.add_argument("--env", action="append", default=[])
    ap.add_argument("--timeout", type=float)
    ap.add_argument("--signal", default="TERM")
    ap.add_argument("--worktree", action="store_true")
    ap.add_argument("--dirty", action="store_true")
    ap.add_argument("--no-fixture", action="store_true",
                    help="print to the terminal instead of writing a fixture")
    a = ap.parse_args(sys.argv[1:cut])

    case_dir = os.path.join(HERE, "cases", a.case)
    repo = os.path.join(SCRATCH, "repos", a.fixture)
    wt = os.path.join(SCRATCH, "worktrees", a.fixture)
    for d in (repo, wt):
        shutil.rmtree(d, ignore_errors=True)
    os.makedirs(os.path.join(repo, ".github"))
    shutil.copytree(os.path.join(case_dir, "workflows"),
                    os.path.join(repo, ".github", "workflows"))
    files = os.path.join(case_dir, "files")
    if os.path.isdir(files):
        shutil.copytree(files, repo, dirs_exist_ok=True)
    with open(os.path.join(repo, "tracked.txt"), "w") as f:
        f.write("committed\n")
    with open(os.path.join(repo, ".gitignore"), "w") as f:
        f.write("ignored.txt\n")
    sh(GIT + ["init", "-q", "."], repo)
    sh(GIT + ["add", "-A"], repo)
    sh(GIT + ["commit", "-q", "-m", "spike: " + a.case], repo)

    cwd = repo
    if a.worktree:
        os.makedirs(os.path.dirname(wt), exist_ok=True)
        sh(GIT + ["worktree", "add", "-q", "--detach", wt, "HEAD"], repo)
        cwd = wt
    if a.dirty:
        for name, body in (("untracked.txt", "untracked\n"),
                           ("ignored.txt", "ignored\n"),
                           ("tracked.txt", "modified-not-committed\n")):
            with open(os.path.join(cwd, name), "w") as f:
                f.write(body)

    argv = [x.replace("{SCRATCH}", SCRATCH).replace("{WORKDIR}", cwd) for x in act_args]
    env = dict(os.environ)
    overrides = {}
    for kv in a.env:
        k, _, v = kv.partition("=")
        overrides[k] = v
        env[k] = v

    t0 = time.time()
    p = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                         start_new_session=True)
    killed = None
    try:
        out, err = p.communicate(timeout=a.timeout)
    except subprocess.TimeoutExpired:
        killed = getattr(signal, "SIG" + a.signal)
        os.killpg(p.pid, killed)
        out, err = p.communicate()
    dur = time.time() - t0
    code = p.returncode if p.returncode >= 0 else 128 - p.returncode

    subs = [(cwd, "/WORKDIR"), (os.path.realpath(cwd), "/WORKDIR"),
            (repo, "/MAINREPO"), (SCRATCH, "/SCRATCH"),
            (re.sub(r"^/private", "", SCRATCH), "/SCRATCH"),
            (os.path.expanduser("~"), "/HOME")]
    ip = host_ip()
    if ip:
        subs.append((ip, "HOSTIP"))

    def clean(b):
        for old, new in subs:
            b = b.replace(old.encode(), new.encode())
        return b

    out, err = clean(out), clean(err)
    if a.no_fixture:
        sys.stdout.write("--- stdout\n%s--- stderr\n%s--- exit %d (%.1fs)%s\n" % (
            out.decode(errors="replace"), err.decode(errors="replace"), code, dur,
            " killed by signal %d" % killed if killed else ""))
        return
    fx = os.path.join(FIXTURES, a.fixture)
    keep = None
    exp = os.path.join(fx, "expected.json")
    if os.path.exists(exp):
        keep = open(exp, "rb").read()
    shutil.rmtree(fx, ignore_errors=True)
    os.makedirs(fx)
    shutil.copytree(os.path.join(case_dir, "workflows"), os.path.join(fx, "workflow"))
    open(os.path.join(fx, "stdout"), "wb").write(out)
    open(os.path.join(fx, "stderr"), "wb").write(err)
    open(os.path.join(fx, "exit_code"), "w").write("%d\n" % code)
    open(os.path.join(fx, "duration_seconds"), "w").write("%.2f\n" % dur)
    open(os.path.join(fx, "argv"), "wb").write(
        clean(("\n".join(argv) + "\n").encode()))
    notes = dict(overrides)
    if killed:
        notes["#killed_after_seconds"] = str(a.timeout)
        notes["#killed_by_signal"] = str(int(killed))
    if a.worktree:
        notes["#cwd"] = "detached linked worktree"
    if a.dirty:
        notes["#dirty"] = "untracked.txt, ignored.txt, modified tracked.txt"
    if notes:
        open(os.path.join(fx, "env"), "wb").write(clean(
            "".join("%s=%s\n" % kv for kv in sorted(notes.items())).encode()))
    if keep is not None:
        open(exp, "wb").write(keep)
    print("%-34s exit=%-3d %5.1fs stdout=%dB stderr=%dB%s" % (
        a.fixture, code, dur, len(out), len(err), " KILLED" if killed else ""))


if __name__ == "__main__":
    main()
