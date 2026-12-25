//! The one property the learning store must never break (plan 06):
//! whatever its tables hold, it can only turn a job into unknown. No row
//! makes a job green, hides a red behind a green check, or makes a check
//! green that was not green without it.
//!
//! Checked through the binary: the tables are filled at random, then
//! `git land check` runs on a green and on a red commit, once from the
//! result cache and once for real.

mod common;
mod learning_support;

use learning_support::{Lab, ACT_VERSION, DAY, PASS, T0};
use rusqlite::{params, Connection};
use serde_json::Value;

const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - name: Lint
        run: ./lint.sh
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: ./run-tests.sh
  e2e:
    runs-on: ubuntu-latest
    steps:
      - name: Run e2e
        run: ./e2e.sh
";

const JOBS: [&str; 3] = ["ci.yml/lint", "ci.yml/test", "ci.yml/e2e"];
const REASONS: [&str; 5] = [
    "no-result",
    "partial-matrix",
    "failure-unclassified",
    "act-limitation",
    "step-timeout",
];

/// xorshift64*: the same "random" tables on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 20) % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// What the tables say about one job, as far as the test predicts it.
#[derive(Debug, Default, Clone)]
struct Expect {
    demoted: bool,
    /// An active entry whose conditions hold for the commits under test.
    skipped: bool,
}

/// Fill the learning tables at random; returns what should follow.
fn scramble(conn: &Connection, rng: &mut Rng, fingerprint: &str, force: bool) -> Vec<Expect> {
    let mut expected = scramble_at_random(conn, rng, fingerprint);
    if force {
        // One case that does not depend on luck: `e2e` on the skip list
        // with every condition met, and not demoted.
        let job = JOBS[2];
        for table in [
            "learning_skip_variants",
            "learning_skips",
            "learning_demotions",
        ] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE job_id = ?1"),
                params![job],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO learning_skips
                 (job_id, name, workflow_file, reason_code, reason_text, act_version, state,
                  listed_at, confirmed_at, seen_count, last_seen_at)
             VALUES (?1, ?1, 'ci.yml', 'no-result', 'made up', ?2, 'active', ?3, ?3, 2, ?3)",
            params![job, ACT_VERSION, T0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learning_skip_variants (job_id, workflow_fp, added_at)
             VALUES (?1, ?2, ?3)",
            params![job, fingerprint, T0],
        )
        .unwrap();
        expected[2] = Expect {
            demoted: false,
            skipped: true,
        };
    }
    expected
}

fn scramble_at_random(conn: &Connection, rng: &mut Rng, fingerprint: &str) -> Vec<Expect> {
    conn.execute_batch(
        "DELETE FROM learning_skip_variants; DELETE FROM learning_skips;
         DELETE FROM learning_skip_evidence; DELETE FROM learning_demotions;
         DELETE FROM learning_drift_clears; DELETE FROM learning_comparisons;
         DELETE FROM learning_job_outcomes;",
    )
    .unwrap();
    let mut expected = Vec::new();
    // A job nobody has, too: rows about it must not matter.
    for job in JOBS.iter().copied().chain(["ci.yml/ghost"]) {
        let mut expect = Expect::default();
        if rng.chance(60) {
            let active = rng.chance(75);
            let version = if rng.chance(75) {
                ACT_VERSION
            } else {
                "act version 0.0.1"
            };
            // Confirmed between 20 days ago and now; due after 14 days.
            let confirmed = T0 - rng.below(20) as i64 * DAY;
            conn.execute(
                "INSERT INTO learning_skips
                     (job_id, name, workflow_file, reason_code, reason_text, act_version, state,
                      retry_cause, retry_started_at, listed_at, confirmed_at, seen_count,
                      last_seen_at)
                 VALUES (?1, ?1, 'ci.yml', ?2, 'made up', ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?7)",
                params![
                    job,
                    REASONS[rng.below(5) as usize],
                    version,
                    if active { "active" } else { "retrying" },
                    (!active).then_some("made up"),
                    (!active).then_some(T0),
                    confirmed,
                    rng.below(50) as i64
                ],
            )
            .unwrap();
            let mut covers = false;
            for (candidate, percent) in [(fingerprint, 70), ("0000000000000000", 50), ("", 20)] {
                if rng.chance(percent) {
                    covers |= candidate == fingerprint;
                    conn.execute(
                        "INSERT INTO learning_skip_variants (job_id, workflow_fp, added_at)
                         VALUES (?1, ?2, ?3)",
                        params![job, candidate, T0],
                    )
                    .unwrap();
                }
            }
            expect.skipped =
                active && version == ACT_VERSION && T0 < confirmed + 14 * DAY && covers;
        }
        if rng.chance(40) {
            expect.demoted = true;
            conn.execute(
                "INSERT INTO learning_demotions (job_id, name, demoted_at, events, detail)
                 VALUES (?1, ?1, ?2, ?3, 'batches 1, 2')",
                params![job, T0 - rng.below(400) as i64 * DAY, rng.below(9) as i64],
            )
            .unwrap();
        }
        // History that must never be read as a verdict.
        for n in 0..rng.below(4) {
            let kind =
                ["agree", "drift", "unmatched", "false-red", "red-agree"][rng.below(5) as usize];
            conn.execute(
                "INSERT INTO learning_comparisons
                     (kind, handoff_id, batch_id, subject, job_id, job_name, detected_at)
                 VALUES (?1, ?2, '1', ?3, ?4, ?4, ?5)",
                params![kind, rng.next() as i64, format!("{job}#{n}"), job, T0],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO learning_job_outcomes
                     (job_id, name, commit_sha, tree, status, observed_at)
                 VALUES (?1, ?1, 'c', 't', 'green', ?2)",
                params![job, T0],
            )
            .unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO learning_skip_evidence
                     (job_id, tree, reason_code, workflow_fp, act_version, commit_sha, observed_at)
                 VALUES (?1, ?2, 'no-result', ?3, ?4, 'c', ?5)",
                params![job, format!("tree{n}"), fingerprint, ACT_VERSION, T0],
            )
            .unwrap();
        }
        if rng.chance(30) {
            conn.execute(
                "INSERT INTO learning_drift_clears (job_id, cleared_at, last_event_id)
                 VALUES (?1, ?2, ?3)",
                params![job, T0, rng.below(1000) as i64],
            )
            .unwrap();
        }
        expected.push(expect);
    }
    expected.truncate(JOBS.len());
    expected
}

fn check(lab: &Lab, rev: &str, no_cache: bool) -> (i32, Value) {
    let mut env = vec![("ACT_STANDIN_SCENARIO", PASS)];
    if no_cache {
        env.push(("GIT_LAND_NO_CACHE", "1"));
    }
    let run = lab.land(T0, &env, &["check", rev, "--json"]);
    let value = serde_json::from_str(&run.stdout)
        .unwrap_or_else(|err| panic!("{err}\n{}\n{}", run.stdout, run.stderr));
    (run.status, value)
}

fn verdicts(check: &Value) -> Vec<String> {
    JOBS.iter()
        .map(|id| {
            learning_support::job(check, id)["verdict"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[test]
fn no_table_content_ever_makes_a_job_green() {
    let lab = Lab::new(&[("ci.yml", WORKFLOW)]);
    lab.repo.branch(
        "agent/red",
        &[(
            ".act-scenario.json",
            r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}}"#,
        )],
    );
    let fingerprint = lab.blob("develop", ".github/workflows/ci.yml");

    // Without any learning: one green commit, one red one, both cached.
    let (status, green) = check(&lab, "develop", false);
    assert_eq!(
        (status, verdicts(&green)),
        (0, vec!["green".to_string(); 3])
    );
    let (status, red) = check(&lab, "agent/red", false);
    assert_eq!(status, 1);
    assert_eq!(verdicts(&red), ["green", "red", "green"]);
    let baselines = [("develop", verdicts(&green)), ("agent/red", verdicts(&red))];

    let conn = Connection::open(lab.repo.state_dir().join("state.db")).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut overridden, mut skipped_for_real, mut stayed_green) = (0, 0, 0);
    for round in 0..8 {
        let expected = scramble(&conn, &mut rng, &fingerprint, round == 0);
        let mut learned = false;
        // Every round from the cache; every other round also for real,
        // where the skip list can apply.
        for no_cache in [false, round % 2 == 0] {
            for (rev, baseline) in &baselines {
                let (status, result) = check(&lab, rev, no_cache);
                // Only the first real run after a scramble sees the skip
                // list exactly as it was written.
                let untouched = !learned;
                learned |= no_cache;
                let what = format!("round {round}, {rev}, no_cache {no_cache}: {result}");
                let now = verdicts(&result);
                for (index, id) in JOBS.iter().enumerate() {
                    let job = learning_support::job(&result, id);
                    let (before, after) = (baseline[index].as_str(), now[index].as_str());
                    // The property: unchanged, or unknown. Nothing else.
                    assert!(after == before || after == "unknown", "{id}: {what}");
                    if after == "green" {
                        assert_eq!(before, "green", "{id} turned green: {what}");
                        assert!(!expected[index].demoted, "{id} demoted yet green: {what}");
                    }
                    if after != before {
                        overridden += 1;
                        assert_eq!(job["reason_code"], "preflight-override", "{id}: {what}");
                        assert_eq!(job["failed_step"], Value::Null, "{id}: {what}");
                    }
                    // And the tables do what they say.
                    // (A job that really failed locally stays red: the
                    // tables take trust away from a green, they never
                    // hide a red.)
                    if before == "red" {
                        assert_eq!(after, "red", "{id} failed locally: {what}");
                    } else if expected[index].demoted {
                        assert_eq!(after, "unknown", "{id} is demoted: {what}");
                        let text = job["reason_text"].as_str().unwrap();
                        assert!(text.starts_with("drift:"), "{id}: {what}");
                    } else if no_cache && expected[index].skipped && untouched {
                        skipped_for_real += 1;
                        assert_eq!(after, "unknown", "{id} is on the skip list: {what}");
                    } else if no_cache && expected[index].skipped {
                        // A direct check teaches the skip list too: the
                        // check before this one ran the job with the
                        // others, saw it judged and took it off the list.
                        // Listed or not, it is never more than it was.
                    } else {
                        // Nothing else touches a result, stored or fresh.
                        assert_eq!(after, before, "{id}: {what}");
                    }
                }
                // The check as a whole follows from its jobs.
                let verdict = if now.iter().any(|v| v == "red") {
                    "red"
                } else if now.iter().any(|v| v == "unknown") {
                    "unknown"
                } else {
                    "green"
                };
                assert_eq!(result["verdict"], verdict, "{what}");
                assert_eq!(
                    status,
                    ["green", "red", "unknown"]
                        .iter()
                        .position(|v| *v == verdict)
                        .unwrap() as i32,
                    "{what}"
                );
                if verdict == "green" {
                    stayed_green += 1;
                    assert_eq!(*rev, "develop", "{what}");
                    assert!(expected.iter().all(|expect| !expect.demoted), "{what}");
                }
            }
        }
    }
    // The rounds must have exercised both directions to mean anything.
    assert!(overridden > 10, "only {overridden} overrides");
    assert!(skipped_for_real > 0, "the skip list never applied");
    assert!(stayed_green > 0, "nothing ever stayed green");
}
