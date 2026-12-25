#!/usr/bin/env bash
# create-demo-repo.sh - build the deliberately awkward `git land` demo repo.
#
#   demo/create-demo-repo.sh [--force] <target-dir>
#
# Creates, from scratch and fully locally:
#   <target-dir>/origin.git   bare repository that plays the role of the remote
#   <target-dir>/repo         working clone, `origin` -> ../origin.git (by path)
#
# Nothing here talks to a network. Global and system git config are ignored,
# and every commit uses a fixed identity and date, so two runs produce
# identical commit SHAs for every branch.
#
# See demo/README.md for what each prepared branch is meant to demonstrate.

set -euo pipefail

usage() {
    cat <<'EOF'
usage: create-demo-repo.sh [--force] <target-dir>

  --force   wipe <target-dir> first if it is a demo repo created by this script
            (it must contain the marker file .git-land-demo)
EOF
}

FORCE=0
TARGET=""
while [ $# -gt 0 ]; do
    case "$1" in
        --force) FORCE=1 ;;
        -h | --help)
            usage
            exit 0
            ;;
        -*)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        *)
            if [ -n "$TARGET" ]; then
                echo "error: more than one target directory given" >&2
                exit 2
            fi
            TARGET=$1
            ;;
    esac
    shift
done
if [ -z "$TARGET" ]; then
    usage >&2
    exit 2
fi

command -v git >/dev/null 2>&1 || {
    echo "error: git not found on PATH" >&2
    exit 1
}

MARKER=".git-land-demo"

if [ -e "$TARGET" ]; then
    if [ ! -d "$TARGET" ]; then
        echo "error: $TARGET exists and is not a directory" >&2
        exit 1
    fi
    if [ -n "$(ls -A "$TARGET")" ]; then
        if [ "$FORCE" -ne 1 ]; then
            echo "error: $TARGET exists and is not empty (use --force to recreate it)" >&2
            exit 1
        fi
        if [ ! -f "$TARGET/$MARKER" ]; then
            echo "error: refusing to wipe $TARGET: no $MARKER marker, not created by this script" >&2
            exit 1
        fi
        # Only the things this script creates are removed.
        rm -rf "${TARGET:?}/origin.git" "${TARGET:?}/repo" "${TARGET:?}/$MARKER"
        if [ -n "$(ls -A "$TARGET")" ]; then
            echo "error: $TARGET contains files this script did not create; remove them first" >&2
            exit 1
        fi
    fi
fi

mkdir -p "$TARGET"
TARGET=$(cd "$TARGET" && pwd -P)
ORIGIN="$TARGET/origin.git"
REPO="$TARGET/repo"
echo "git-land demo repo; safe to delete or recreate with create-demo-repo.sh --force" \
    >"$TARGET/$MARKER"

# --- hermetic, deterministic git -------------------------------------------

# Ignore the user's and the machine's git config (signing, hooks, templates,
# default branch, autocrlf ...) and never write to them.
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_SYSTEM=/dev/null
export GIT_CONFIG_NOSYSTEM=1
export GIT_TERMINAL_PROMPT=0
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE 2>/dev/null || true

DEMO_NAME="Demo Agent"
DEMO_EMAIL="agent@git-land.invalid"
export GIT_AUTHOR_NAME="$DEMO_NAME" GIT_AUTHOR_EMAIL="$DEMO_EMAIL"
export GIT_COMMITTER_NAME="$DEMO_NAME" GIT_COMMITTER_EMAIL="$DEMO_EMAIL"
export TZ=UTC LC_ALL=C

BASE_EPOCH=1767225600 # 2026-01-01T00:00:00Z
TICK=0

# commit <message>: stage everything and commit with the next fixed timestamp.
commit() {
    TICK=$((TICK + 1))
    local stamp
    stamp="$((BASE_EPOCH + TICK * 60)) +0000"
    git add -A
    GIT_AUTHOR_DATE="$stamp" GIT_COMMITTER_DATE="$stamp" git commit -q -m "$1"
}

# branch_from_develop <name>: start a prepared branch at the tip of develop.
branch_from_develop() {
    git checkout -q -b "$1" develop
}

git init -q --bare --initial-branch=develop --template= "$ORIGIN"
git init -q --initial-branch=main --template= "$REPO"
cd "$REPO"

git config user.name "$DEMO_NAME"
git config user.email "$DEMO_EMAIL"
git config core.autocrlf false
git config commit.gpgsign false
git config tag.gpgsign false
git config merge.conflictStyle merge
git config pull.rebase false
git config advice.detachedHead false
git remote add origin "$ORIGIN"

# --- file writers -----------------------------------------------------------
# Files that later branches change are written by functions, so a branch can
# rewrite the whole file with one parameter changed instead of patching it.

# write_slug_py <default-separator>
write_slug_py() {
    cat >pylib/textkit/slug.py <<EOF
"""URL-friendly slugs."""
import re

_NOT_ALNUM = re.compile(r"[^a-z0-9]+")


def slugify(text, separator="$1"):
    """Lower-case text and join its words with separator."""
    words = _NOT_ALNUM.sub(" ", text.lower()).split()
    return separator.join(words)
EOF
}

# write_test_slug_py <default-separator>
write_test_slug_py() {
    cat >pylib/tests/test_slug.py <<EOF
import unittest

from textkit.slug import slugify


class SlugifyTest(unittest.TestCase):
    def test_default_separator(self):
        self.assertEqual(slugify("Hello, World!"), "hello$1world")

    def test_collapses_punctuation_and_spaces(self):
        self.assertEqual(slugify("  a --- b  ", separator="+"), "a+b")

    def test_custom_separator(self):
        self.assertEqual(slugify("Release Notes 2026", separator="."), "release.notes.2026")

    def test_empty_text(self):
        self.assertEqual(slugify(""), "")


if __name__ == "__main__":
    unittest.main()
EOF
}

# write_greeting_js <default-greeting>
write_greeting_js() {
    cat >nodelib/src/greeting.js <<EOF
// Greetings for the demo CLI.

export const DEFAULT_GREETING = '$1';

export function greet(name, greeting = DEFAULT_GREETING) {
  const who = String(name).trim() || 'stranger';
  return \`\${greeting}, \${who}!\`;
}
EOF
}

# write_greeting_test_js <default-greeting>
write_greeting_test_js() {
    cat >nodelib/test/greeting.test.js <<EOF
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { DEFAULT_GREETING, greet } from '../src/greeting.js';

test('greets with the default greeting', () => {
  assert.equal(DEFAULT_GREETING, '$1');
  assert.equal(greet('Ada'), '$1, Ada!');
});

test('accepts a custom greeting', () => {
  assert.equal(greet('Ada', 'Welcome'), 'Welcome, Ada!');
});

test('falls back to stranger for a blank name', () => {
  assert.equal(greet('   ', 'Welcome'), 'Welcome, stranger!');
});
EOF
}

# --- main: the project skeleton ----------------------------------------------

mkdir -p pylib/textkit pylib/tests pylib/tools nodelib/src nodelib/test nodelib/tools \
    .github/workflows

cat >README.md <<'EOF'
# git-land demo project

A deliberately awkward little repository for trying out `git land`.

It holds two unrelated packages, on purpose:

- `pylib/` - `textkit`, a tiny Python text helper library (stdlib `unittest`).
- `nodelib/` - a tiny Node library (`node:test`, no npm dependencies).

CI lives in `.github/workflows/ci.yml`. Branches flow `develop` -> `staging` -> `main`.
EOF

cat >.gitignore <<'EOF'
__pycache__/
*.pyc
node_modules/
EOF

cat >pylib/textkit/__init__.py <<'EOF'
"""textkit - small text helpers used by the git-land demo."""

__version__ = "0.1.0"
EOF

write_slug_py "-"

cat >pylib/textkit/wrap.py <<'EOF'
"""Shortening and wrapping text."""


def truncate(text, width=20, marker="..."):
    """Cut text to at most width characters, ending in marker when it was cut."""
    if width < len(marker):
        raise ValueError("width must be at least %d" % len(marker))
    if len(text) <= width:
        return text
    return text[: width - len(marker)].rstrip() + marker


def wrap(text, width=40):
    """Break text into lines of at most width characters, on spaces."""
    lines = []
    current = ""
    for word in text.split():
        candidate = word if not current else current + " " + word
        if len(candidate) <= width or not current:
            current = candidate
        else:
            lines.append(current)
            current = word
    if current:
        lines.append(current)
    return lines
EOF

cat >pylib/textkit/stats.py <<'EOF'
"""Simple statistics about a piece of text."""


def words(text):
    """Return the whitespace-separated words of text."""
    return text.split()


def word_count(text):
    """Return how many words text has."""
    return len(words(text))


def longest_word(text):
    """Return the first longest word of text, or an empty string."""
    best = ""
    for word in words(text):
        if len(word) > len(best):
            best = word
    return best
EOF

: >pylib/tests/__init__.py

write_test_slug_py "-"

cat >pylib/tests/test_wrap.py <<'EOF'
import unittest

from textkit.wrap import truncate, wrap


class TruncateTest(unittest.TestCase):
    def test_short_text_is_unchanged(self):
        self.assertEqual(truncate("short"), "short")

    def test_long_text_is_cut_with_marker(self):
        self.assertEqual(truncate("the quick brown fox jumps", width=12), "the quick...")

    def test_width_smaller_than_marker_is_rejected(self):
        with self.assertRaises(ValueError):
            truncate("anything", width=2)


class WrapTest(unittest.TestCase):
    def test_wraps_on_spaces(self):
        self.assertEqual(wrap("one two three four", width=9), ["one two", "three", "four"])

    def test_long_word_gets_its_own_line(self):
        self.assertEqual(wrap("a incomprehensible b", width=5), ["a", "incomprehensible", "b"])

    def test_empty_text(self):
        self.assertEqual(wrap(""), [])


if __name__ == "__main__":
    unittest.main()
EOF

cat >pylib/tests/test_stats.py <<'EOF'
import unittest

from textkit.stats import longest_word, word_count


class StatsTest(unittest.TestCase):
    def test_word_count(self):
        self.assertEqual(word_count("one two  three"), 3)

    def test_word_count_of_empty_text(self):
        self.assertEqual(word_count(""), 0)

    def test_longest_word_prefers_the_first(self):
        self.assertEqual(longest_word("aa bbb ccc d"), "bbb")

    def test_longest_word_of_empty_text(self):
        self.assertEqual(longest_word(""), "")


if __name__ == "__main__":
    unittest.main()
EOF

cat >pylib/tools/lint.py <<'EOF'
"""Dependency-free lint for pylib.

Every Python file must compile and follow a handful of style rules. No
third-party linter, so the CI job needs nothing but a Python interpreter.
"""
import pathlib
import sys

MAX_LINE = 100
ROOT = pathlib.Path(__file__).resolve().parent.parent


def check(path):
    problems = []
    name = path.relative_to(ROOT).as_posix()
    source = path.read_text(encoding="utf-8")
    try:
        compile(source, name, "exec")
    except SyntaxError as error:
        problems.append("%s:%s: syntax error: %s" % (name, error.lineno, error.msg))
    if source and not source.endswith("\n"):
        problems.append("%s: no newline at end of file" % name)
    for number, line in enumerate(source.splitlines(), 1):
        if "\t" in line:
            problems.append("%s:%d: tab character" % (name, number))
        if line != line.rstrip():
            problems.append("%s:%d: trailing whitespace" % (name, number))
        if len(line) > MAX_LINE:
            problems.append("%s:%d: line longer than %d characters" % (name, number, MAX_LINE))
    return problems


def main():
    files = sorted(p for p in ROOT.rglob("*.py") if "__pycache__" not in p.parts)
    problems = []
    for path in files:
        problems.extend(check(path))
    for problem in problems:
        print(problem)
    if problems:
        print("lint failed: %d problem(s) in %d file(s)" % (len(problems), len(files)))
        return 1
    print("lint ok: %d file(s)" % len(files))
    return 0


if __name__ == "__main__":
    sys.exit(main())
EOF

commit "Add textkit, a small Python text helper package"

cat >nodelib/package.json <<'EOF'
{
  "name": "git-land-demo-nodelib",
  "version": "0.1.0",
  "private": true,
  "description": "Tiny Node library for the git-land demo. No dependencies.",
  "type": "module",
  "scripts": {
    "lint": "node tools/lint.mjs",
    "test": "node --test"
  }
}
EOF

write_greeting_js "Hello"

cat >nodelib/src/money.js <<'EOF'
// Formatting amounts of money held as integer cents.

export function formatCents(cents, currency = 'EUR') {
  if (!Number.isInteger(cents)) {
    throw new TypeError('cents must be an integer');
  }
  const sign = cents < 0 ? '-' : '';
  const abs = Math.abs(cents);
  const units = Math.floor(abs / 100);
  const rest = String(abs % 100).padStart(2, '0');
  return `${sign}${units}.${rest} ${currency}`;
}

export function sumCents(amounts) {
  return amounts.reduce((total, amount) => total + amount, 0);
}
EOF

write_greeting_test_js "Hello"

cat >nodelib/test/money.test.js <<'EOF'
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { formatCents, sumCents } from '../src/money.js';

test('formats whole and fractional amounts', () => {
  assert.equal(formatCents(1234), '12.34 EUR');
  assert.equal(formatCents(5), '0.05 EUR');
  assert.equal(formatCents(-250, 'USD'), '-2.50 USD');
});

test('rejects non-integer cents', () => {
  assert.throws(() => formatCents(1.5), TypeError);
});

test('sums a list of amounts', () => {
  assert.equal(sumCents([100, 250, -50]), 300);
  assert.equal(sumCents([]), 0);
});
EOF

cat >nodelib/tools/lint.mjs <<'EOF'
// Dependency-free lint for nodelib.
//
// Every JavaScript file must pass `node --check` and follow a handful of style
// rules. No npm install, so the CI job needs nothing but a Node binary.
import { spawnSync } from 'node:child_process';
import { readdirSync, readFileSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const MAX_LINE = 100;
const root = join(dirname(fileURLToPath(import.meta.url)), '..');

function sourceFiles(dir) {
  const found = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'node_modules' || entry.name.startsWith('.')) continue;
    const path = join(dir, entry.name);
    if (entry.isDirectory()) found.push(...sourceFiles(path));
    else if (/\.(js|mjs)$/.test(entry.name)) found.push(path);
  }
  return found.sort();
}

function check(path) {
  const name = relative(root, path);
  const problems = [];
  const syntax = spawnSync(process.execPath, ['--check', path], { encoding: 'utf8' });
  if (syntax.status !== 0) {
    const detail = (syntax.stderr || '').trim().split('\n').slice(0, 5).join('\n  ');
    problems.push(`${name}: syntax error\n  ${detail}`);
  }
  const source = readFileSync(path, 'utf8');
  if (source.length > 0 && !source.endsWith('\n')) {
    problems.push(`${name}: no newline at end of file`);
  }
  source.split('\n').forEach((line, index) => {
    const where = `${name}:${index + 1}`;
    if (line.includes('\t')) problems.push(`${where}: tab character`);
    if (line !== line.trimEnd()) problems.push(`${where}: trailing whitespace`);
    if (line.length > MAX_LINE) problems.push(`${where}: line longer than ${MAX_LINE} characters`);
  });
  return problems;
}

const files = sourceFiles(root);
const problems = files.flatMap(check);
for (const problem of problems) console.log(problem);
if (problems.length > 0) {
  console.log(`lint failed: ${problems.length} problem(s) in ${files.length} file(s)`);
  process.exit(1);
}
console.log(`lint ok: ${files.length} file(s)`);
EOF

commit "Add nodelib, a small dependency-free Node package"

cat >.github/workflows/ci.yml <<'EOF'
name: CI

# Triggers
# --------
# Only `pull_request` (plus a manual button). Deliberately NO `push` trigger:
#
# * `git land` pushes one integration branch (land/batch-<id>) and opens one
#   PR to develop. With both `push` and `pull_request` enabled, that single
#   push would start TWO runs for the same commit and the saving would be
#   halved. With `pull_request` only, one batch push = one run.
# * develop, staging and main only ever receive merged PRs, and the PR run
#   already tested the merge result, so a post-merge `push` run would be a
#   second paid run for the same tree.
#
# If post-merge runs are wanted anyway, add a push trigger that is limited to
# the long-lived branches, so it can never match land/batch-* or agent/*:
#
#   push:
#     branches: [main, staging, develop]
on:
  pull_request:
  workflow_dispatch:

permissions:
  contents: read

env:
  PYTHONDONTWRITEBYTECODE: "1"

# Every Linux job runs in a small official language image (`container:`), so
# there is no setup-python / setup-node step to wait for, and `act` uses the
# very same image locally.
jobs:
  # Decides from the content of the checkout which of the GitHub-only jobs
  # apply. Content based (does the directory exist), not diff based, so it
  # gives the same answer on GitHub and under act.
  detect:
    runs-on: ubuntu-latest
    container: python:3.12-slim
    timeout-minutes: 5
    outputs:
      macos: ${{ steps.scan.outputs.macos }}
      integration: ${{ steps.scan.outputs.integration }}
    steps:
      - uses: actions/checkout@v4
      - name: Scan for GitHub-only test suites
        id: scan
        run: |
          for suite in macos integration; do
            if [ -d "$suite" ]; then found=true; else found=false; fi
            echo "$suite=$found"
            echo "$suite=$found" >> "$GITHUB_OUTPUT"
          done

  lint-python:
    runs-on: ubuntu-latest
    container: python:3.12-slim
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - name: Lint pylib
        working-directory: pylib
        run: python tools/lint.py

  test-python:
    runs-on: ubuntu-latest
    container: python:3.12-slim
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - name: Test pylib
        working-directory: pylib
        run: python -m unittest discover -s tests -v

  lint-node:
    runs-on: ubuntu-latest
    container: node:22-trixie-slim
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - name: Lint nodelib
        working-directory: nodelib
        run: node tools/lint.mjs

  test-node:
    runs-on: ubuntu-latest
    container: node:22-trixie-slim
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - name: Test nodelib
        working-directory: nodelib
        run: node --test

  # GitHub-only job 1: needs a macOS runner. act has no macOS containers.
  # Applies as soon as the repo has a macos/ test suite.
  test-macos:
    needs: detect
    if: needs.detect.outputs.macos == 'true'
    runs-on: macos-latest
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - name: Test macOS-only code
        run: python3 -m unittest discover -s macos -v

  # GitHub-only job 2: needs a secret that exists only in the GitHub repo
  # settings. Without it the smoke test says so and fails; it never pretends.
  # Applies as soon as the repo has an integration/ suite.
  integration:
    needs: detect
    if: needs.detect.outputs.integration == 'true'
    runs-on: ubuntu-latest
    container: python:3.12-slim
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - name: Integration smoke test
        env:
          DEMO_API_TOKEN: ${{ secrets.DEMO_API_TOKEN }}
        run: python integration/smoke.py
EOF

# act reads .actrc from the directory it is started in. Committing it makes a
# bare `act pull_request` work in every checkout and scratch worktree:
# * without a platform mapping (and without ~/.actrc) act asks an interactive
#   question and dies with "EOF" when there is no terminal;
# * without --pull=false act contacts the registry for every job on every run.
# Arguments on the command line still win over these.
cat >.actrc <<'EOF'
-P ubuntu-latest=node:22-trixie-slim
--pull=false
EOF

commit "Add CI workflow: lint and test per language, plus GitHub-only jobs"

git branch -q staging main

# --- develop: main plus the git-land configuration ---------------------------

git checkout -q -b develop main

cat >.git-land.toml <<'EOF'
# git land configuration for the demo repo.
# Committed, so every agent and every worktree uses the same rules.
# Keys not listed keep their defaults; `git land config` prints the result.

[target]
remote = "origin"
branch = "develop"

[act]
binary = "act"
event = "pull_request"
workflows = ".github/workflows"
timeout_minutes = 5        # every job in this repo takes seconds
concurrency = 2
machine_lock = true        # act's container names collide across parallel runs
pull = false               # the two CI images are pulled once by hand
pass_github_token = false  # no job here needs a token
# test-macos and integration are gated by `if:` on the detect job. Without
# this, a job skipped by its own `if:` is unknown and no branch is ever green.
if_skipped = "not-applicable"

# Runner label -> image. Every Linux job has its own `container:`, so this
# image is never started; the mapping only has to exist. macos-latest has no
# entry on purpose: that job is unknown, never run on a substitute.
[act.platforms]
ubuntu-latest = "node:22-trixie-slim"

[batch]
# Small thresholds so the demo branches can reach them. Whichever hits first
# closes the batch; 0 switches a trigger off.
max_commits = 6
max_lines = 200
max_age_hours = 1
unknown_joins_batch = false
max_bisect_rounds = 8

[handoff]
batch_branch_prefix = "land/batch-"
auto_merge = false
delete_landed_branches = false
gh_binary = "gh"           # the local end-to-end script overrides this with the stand-in
regular_label = "land:unverified-locally"

[watch]
branches = ["agent/*"]
settle_seconds = 30
poll_seconds = 10
EOF

commit "Add git land configuration"

# --- agent/ok-1 .. ok-4: small, valid, independent changes --------------------

# ok-1: one small commit in existing Python files.
branch_from_develop agent/ok-1

cat >>pylib/textkit/stats.py <<'EOF'


def average_word_length(text):
    """Return the mean word length of text, or 0.0 for empty text."""
    found = words(text)
    if not found:
        return 0.0
    return sum(len(word) for word in found) / len(found)
EOF

cat >pylib/tests/test_stats.py <<'EOF'
import unittest

from textkit.stats import average_word_length, longest_word, word_count


class StatsTest(unittest.TestCase):
    def test_word_count(self):
        self.assertEqual(word_count("one two  three"), 3)

    def test_word_count_of_empty_text(self):
        self.assertEqual(word_count(""), 0)

    def test_longest_word_prefers_the_first(self):
        self.assertEqual(longest_word("aa bbb ccc d"), "bbb")

    def test_longest_word_of_empty_text(self):
        self.assertEqual(longest_word(""), "")

    def test_average_word_length(self):
        self.assertEqual(average_word_length("ab abcd"), 3.0)

    def test_average_word_length_of_empty_text(self):
        self.assertEqual(average_word_length(""), 0.0)


if __name__ == "__main__":
    unittest.main()
EOF

commit "Add average_word_length to textkit.stats"

# ok-2: two commits, new Node files.
branch_from_develop agent/ok-2

cat >nodelib/src/duration.js <<'EOF'
// Human-readable durations.

const UNITS = [
  ['h', 3600],
  ['m', 60],
  ['s', 1],
];

export function formatDuration(totalSeconds) {
  if (!Number.isInteger(totalSeconds) || totalSeconds < 0) {
    throw new RangeError('totalSeconds must be a non-negative integer');
  }
  const parts = [];
  let rest = totalSeconds;
  for (const [label, size] of UNITS) {
    const count = Math.floor(rest / size);
    rest -= count * size;
    if (count > 0) parts.push(`${count}${label}`);
  }
  return parts.length > 0 ? parts.join(' ') : '0s';
}
EOF

cat >nodelib/test/duration.test.js <<'EOF'
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { formatDuration } from '../src/duration.js';

test('formats hours, minutes and seconds', () => {
  assert.equal(formatDuration(3725), '1h 2m 5s');
  assert.equal(formatDuration(60), '1m');
  assert.equal(formatDuration(0), '0s');
});

test('rejects negative and fractional input', () => {
  assert.throws(() => formatDuration(-1), RangeError);
  assert.throws(() => formatDuration(1.5), RangeError);
});
EOF

commit "Add formatDuration to nodelib"

cat >>nodelib/src/duration.js <<'EOF'

export function parseDuration(text) {
  const pattern = /^(?:(\d+)h)?\s*(?:(\d+)m)?\s*(?:(\d+)s)?$/;
  const match = pattern.exec(String(text).trim());
  if (!match || match[0] === '') {
    throw new SyntaxError(`not a duration: ${text}`);
  }
  const [hours, minutes, seconds] = match.slice(1).map((part) => Number(part ?? 0));
  return hours * 3600 + minutes * 60 + seconds;
}
EOF

cat >>nodelib/test/duration.test.js <<'EOF'

test('parses what formatDuration prints', async () => {
  const { parseDuration } = await import('../src/duration.js');
  assert.equal(parseDuration('1h 2m 5s'), 3725);
  assert.equal(parseDuration('90s'), 90);
  for (const seconds of [0, 59, 60, 3600, 86399]) {
    assert.equal(parseDuration(formatDuration(seconds)), seconds);
  }
  assert.throws(() => parseDuration('soon'), SyntaxError);
  assert.throws(() => parseDuration(''), SyntaxError);
});
EOF

commit "Add parseDuration, the inverse of formatDuration"

# ok-3: one tiny docs-only commit.
branch_from_develop agent/ok-3

cat >>README.md <<'EOF'

## Running the checks locally

    cd pylib && python3 tools/lint.py && python3 -m unittest discover -s tests
    cd nodelib && node tools/lint.mjs && node --test
EOF

commit "Document how to run the checks locally"

# ok-4: three commits, the largest change: a new Python module with tests.
branch_from_develop agent/ok-4

cat >pylib/textkit/table.py <<'EOF'
"""Plain-text tables."""


def _widths(headers, rows):
    widths = [len(str(header)) for header in headers]
    for row in rows:
        for index, cell in enumerate(row):
            widths[index] = max(widths[index], len(str(cell)))
    return widths


def _line(cells, widths):
    padded = [str(cell).ljust(width) for cell, width in zip(cells, widths)]
    return " | ".join(padded).rstrip()


def render_table(headers, rows):
    """Render headers and rows as a fixed-width text table."""
    rows = [list(row) for row in rows]
    for row in rows:
        if len(row) != len(headers):
            raise ValueError("row has %d cells, expected %d" % (len(row), len(headers)))
    widths = _widths(headers, rows)
    lines = [_line(headers, widths), "-+-".join("-" * width for width in widths)]
    lines.extend(_line(row, widths) for row in rows)
    return "\n".join(lines)
EOF

cat >pylib/tests/test_table.py <<'EOF'
import unittest

from textkit.table import render_table


class RenderTableTest(unittest.TestCase):
    def test_columns_are_padded_to_the_widest_cell(self):
        table = render_table(["name", "qty"], [["apple", 3], ["fig", 12]])
        self.assertEqual(
            table.split("\n"),
            [
                "name  | qty",
                "------+----",
                "apple | 3",
                "fig   | 12",
            ],
        )

    def test_no_rows_gives_header_and_rule(self):
        self.assertEqual(render_table(["a", "bb"], []), "a | bb\n--+---")

    def test_row_of_wrong_length_is_rejected(self):
        with self.assertRaises(ValueError):
            render_table(["a", "b"], [["only one"]])


if __name__ == "__main__":
    unittest.main()
EOF

commit "Add textkit.table with render_table"

cat >pylib/textkit/table.py <<'EOF'
"""Plain-text tables."""

ALIGNMENTS = ("left", "right")


def _widths(headers, rows):
    widths = [len(str(header)) for header in headers]
    for row in rows:
        for index, cell in enumerate(row):
            widths[index] = max(widths[index], len(str(cell)))
    return widths


def _pad(cell, width, align):
    text = str(cell)
    return text.rjust(width) if align == "right" else text.ljust(width)


def _line(cells, widths, aligns):
    padded = [_pad(cell, width, align) for cell, width, align in zip(cells, widths, aligns)]
    return " | ".join(padded).rstrip()


def _checked(headers, rows, align):
    rows = [list(row) for row in rows]
    for row in rows:
        if len(row) != len(headers):
            raise ValueError("row has %d cells, expected %d" % (len(row), len(headers)))
    aligns = list(align) if align is not None else ["left"] * len(headers)
    if len(aligns) != len(headers):
        raise ValueError("align has %d entries, expected %d" % (len(aligns), len(headers)))
    for entry in aligns:
        if entry not in ALIGNMENTS:
            raise ValueError("unknown alignment: %r" % (entry,))
    return rows, aligns


def render_table(headers, rows, align=None):
    """Render headers and rows as a fixed-width text table.

    align is an optional list with "left" or "right" per column.
    """
    rows, aligns = _checked(headers, rows, align)
    widths = _widths(headers, rows)
    lines = [_line(headers, widths, aligns), "-+-".join("-" * width for width in widths)]
    lines.extend(_line(row, widths, aligns) for row in rows)
    return "\n".join(lines)
EOF

cat >pylib/tests/test_table.py <<'EOF'
import unittest

from textkit.table import render_table


class RenderTableTest(unittest.TestCase):
    def test_columns_are_padded_to_the_widest_cell(self):
        table = render_table(["name", "qty"], [["apple", 3], ["fig", 12]])
        self.assertEqual(
            table.split("\n"),
            [
                "name  | qty",
                "------+----",
                "apple | 3",
                "fig   | 12",
            ],
        )

    def test_no_rows_gives_header_and_rule(self):
        self.assertEqual(render_table(["a", "bb"], []), "a | bb\n--+---")

    def test_row_of_wrong_length_is_rejected(self):
        with self.assertRaises(ValueError):
            render_table(["a", "b"], [["only one"]])

    def test_right_alignment(self):
        table = render_table(["name", "qty"], [["apple", 3], ["fig", 12]], align=["left", "right"])
        self.assertEqual(
            table.split("\n"),
            [
                "name  | qty",
                "------+----",
                "apple |   3",
                "fig   |  12",
            ],
        )

    def test_bad_alignment_is_rejected(self):
        with self.assertRaises(ValueError):
            render_table(["a"], [], align=["center"])
        with self.assertRaises(ValueError):
            render_table(["a", "b"], [], align=["left"])


if __name__ == "__main__":
    unittest.main()
EOF

commit "Support right-aligned columns in render_table"

cat >>pylib/textkit/table.py <<'EOF'


def render_markdown(headers, rows, align=None):
    """Render headers and rows as a GitHub-flavoured Markdown table."""
    rows, aligns = _checked(headers, rows, align)
    rule = ["---:" if entry == "right" else "---" for entry in aligns]
    lines = [headers, rule] + rows
    return "\n".join("| " + " | ".join(_escape(cell) for cell in line) + " |" for line in lines)


def _escape(cell):
    return str(cell).replace("|", "\\|")
EOF

cat >pylib/tests/test_table_markdown.py <<'EOF'
import unittest

from textkit.table import render_markdown


class RenderMarkdownTest(unittest.TestCase):
    def test_basic_table(self):
        table = render_markdown(["name", "qty"], [["apple", 3]])
        self.assertEqual(
            table.split("\n"),
            [
                "| name | qty |",
                "| --- | --- |",
                "| apple | 3 |",
            ],
        )

    def test_right_aligned_column(self):
        table = render_markdown(["name", "qty"], [], align=["left", "right"])
        self.assertEqual(table.split("\n")[1], "| --- | ---: |")

    def test_pipes_in_cells_are_escaped(self):
        table = render_markdown(["expr"], [["a | b"]])
        self.assertEqual(table.split("\n")[2], "| a \\| b |")

    def test_row_of_wrong_length_is_rejected(self):
        with self.assertRaises(ValueError):
            render_markdown(["a", "b"], [["only one"]])


if __name__ == "__main__":
    unittest.main()
EOF

commit "Add render_markdown to textkit.table"

# --- agent/broken-test: a test that fails on purpose -------------------------

branch_from_develop agent/broken-test

cat >pylib/tests/test_wrap_width.py <<'EOF'
import unittest

from textkit.wrap import truncate


class TruncateWidthTest(unittest.TestCase):
    def test_truncate_keeps_width_characters_of_the_text(self):
        # FAILS ON PURPOSE (git-land demo): truncate() counts the marker as
        # part of the width, so the real result is "hello...".
        # The fix an agent should make: expect "hello..." instead.
        self.assertEqual(truncate("hello world", width=8), "hello wo...")


if __name__ == "__main__":
    unittest.main()
EOF

commit "Add truncate width test"

# --- agent/needs-github: brings both GitHub-only jobs into play --------------

branch_from_develop agent/needs-github

mkdir -p macos
cat >macos/test_macos_paths.py <<'EOF'
"""Checks that only make sense on a macOS machine (job test-macos)."""
import os
import platform
import sys
import unittest


class MacOSOnlyTest(unittest.TestCase):
    def test_runs_on_darwin(self):
        self.assertEqual(sys.platform, "darwin")

    def test_reports_a_macos_version(self):
        self.assertNotEqual(platform.mac_ver()[0], "")

    def test_user_library_exists(self):
        self.assertTrue(os.path.isdir(os.path.expanduser("~/Library")))


if __name__ == "__main__":
    unittest.main()
EOF

commit "Add macOS-only path checks (needs the macos-latest runner)"

mkdir -p integration
cat >integration/smoke.py <<'EOF'
"""Integration smoke test (job integration).

Signs a request with DEMO_API_TOKEN, a secret that exists only in the GitHub
repository settings. Without the token there is nothing this job can verify,
so it says so and fails instead of pretending.
"""
import hashlib
import hmac
import os
import sys


def main():
    token = os.environ.get("DEMO_API_TOKEN", "")
    if not token:
        print("::error::DEMO_API_TOKEN is not set. The integration job needs this secret")
        print("and cannot do its work without it (it exists only on GitHub).")
        return 1
    signature = hmac.new(token.encode("utf-8"), b"GET /demo/ping", hashlib.sha256).hexdigest()
    if len(signature) != 64:
        print("::error::could not sign the request")
        return 1
    print("integration smoke test ok: request signed with DEMO_API_TOKEN")
    return 0


if __name__ == "__main__":
    sys.exit(main())
EOF

commit "Add integration smoke test (needs the DEMO_API_TOKEN secret)"

# --- agent/conflict-a, conflict-b: the same lines, two ways ------------------

branch_from_develop agent/conflict-a
write_greeting_js "Hi"
write_greeting_test_js "Hi"
commit "Change the default greeting to Hi"

branch_from_develop agent/conflict-b
write_greeting_js "Hey"
write_greeting_test_js "Hey"
commit "Change the default greeting to Hey"

# --- agent/clash-a, clash-b: clean merge, broken together --------------------

# clash-a changes a default and adapts the existing test.
branch_from_develop agent/clash-a
write_slug_py "_"
write_test_slug_py "_"
commit "Use underscore as the default slug separator"

# clash-b adds a caller, in new files, that relies on the old default.
branch_from_develop agent/clash-b

cat >pylib/textkit/anchors.py <<'EOF'
"""Anchors for headings, as used in generated tables of contents."""
from textkit.slug import slugify


def heading_anchor(title):
    """Return the in-page link target for a heading."""
    return "#" + slugify(title)
EOF

cat >pylib/tests/test_anchors.py <<'EOF'
import unittest

from textkit.anchors import heading_anchor


class HeadingAnchorTest(unittest.TestCase):
    def test_anchor_uses_dashes_like_github(self):
        self.assertEqual(heading_anchor("Getting Started"), "#getting-started")

    def test_anchor_of_single_word(self):
        self.assertEqual(heading_anchor("Usage"), "#usage")


if __name__ == "__main__":
    unittest.main()
EOF

commit "Add heading_anchor for tables of contents"

# --- publish the long-lived branches to the local "remote" -------------------

git checkout -q develop
# Local path push only. Agent branches stay local: getting them to the remote
# is exactly what git land is there to control.
git push -q origin main staging develop
git branch -q --set-upstream-to=origin/main main
git branch -q --set-upstream-to=origin/staging staging
git branch -q --set-upstream-to=origin/develop develop
git remote set-head origin develop >/dev/null

echo "demo repo created"
echo "  remote (bare): $ORIGIN"
echo "  working clone: $REPO"
echo
git for-each-ref --format='  %(objectname)  %(refname:short)' refs/heads
