//! `state.db`: SQLite in WAL mode with a simple ordered migration list.
//!
//! # Adding tables
//!
//! Each feature module owns a list
//!
//! ```ignore
//! pub const MIGRATIONS: &[Migration] = &[
//!     ("queue-001-entries", "CREATE TABLE queue_entries (...);"),
//! ];
//! ```
//!
//! and all lists are registered in [`REGISTRY`] below (the stub modules of
//! plans 02 to 06 are already registered, so adding a table normally means
//! adding one line to the owning module and nothing here).
//!
//! Rules: ids are unique across the whole registry and never change; a
//! migration that has shipped is never edited, a new one is appended
//! instead; a migration may only depend on tables of its own module or of
//! modules registered before it. Each migration runs once, in registry
//! order, inside one transaction.

use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::error::{one_line, Error, Result};

/// `(id, sql)`. The SQL may hold several statements.
pub type Migration = (&'static str, &'static str);

/// Tables owned by the foundation.
const CORE: &[Migration] = &[(
    "core-001-meta",
    "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;",
)];

/// Every migration list, in the order they are applied.
pub const REGISTRY: &[&[Migration]] = &[
    CORE,
    crate::engine::MIGRATIONS,   // plan 02
    crate::queue::MIGRATIONS,    // plan 03
    crate::batch::MIGRATIONS,    // plan 04
    crate::handoff::MIGRATIONS,  // plan 05
    crate::learning::MIGRATIONS, // plan 06
    crate::report::MIGRATIONS,   // plan 06
];

/// How long a statement waits for another connection's write lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Open (creating if needed) the database at `path`, switch it to WAL and
/// apply pending migrations. The parent directory must exist; normally use
/// [`crate::Context::open_db`].
pub fn open(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path).map_err(|err| {
        Error::State(format!(
            "cannot open {}: {}",
            path.display(),
            one_line(&err.to_string())
        ))
    })?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    enable_wal(&conn)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(&mut conn, REGISTRY)?;
    Ok(conn)
}

/// Switching to WAL needs a moment of exclusive access and does not always
/// honour the busy timeout, so retry while another process is doing the same.
fn enable_wal(conn: &Connection) -> Result<()> {
    let started = Instant::now();
    loop {
        let result = conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        });
        match result {
            Ok(_) => return Ok(()),
            Err(err) if is_busy(&err) && started.elapsed() < BUSY_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn is_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Apply every migration of `sets` that has not run yet, in order.
/// Concurrent callers are serialised by SQLite's write lock.
pub fn migrate(conn: &mut Connection, sets: &[&[Migration]]) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             seq INTEGER PRIMARY KEY AUTOINCREMENT,
             id  TEXT NOT NULL UNIQUE
         );",
    )?;
    for (id, sql) in sets.iter().flat_map(|set| set.iter()) {
        let applied = tx
            .query_row(
                "SELECT 1 FROM schema_migrations WHERE id = ?1",
                [id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if applied {
            continue;
        }
        tx.execute_batch(sql).map_err(|err| {
            Error::State(format!(
                "migration `{id}` failed: {}",
                one_line(&err.to_string())
            ))
        })?;
        tx.execute("INSERT INTO schema_migrations (id) VALUES (?1)", [id])?;
    }
    tx.commit()?;
    Ok(())
}

/// Ids of the applied migrations, in the order they ran.
pub fn applied_migrations(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare("SELECT id FROM schema_migrations ORDER BY seq")?;
    let ids = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(ids)
}

/// Read a value from the `meta` key/value table.
pub fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

/// Insert or replace a value in the `meta` key/value table.
pub fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state dir").join("state.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        (tmp, path)
    }

    #[test]
    fn open_uses_wal_and_creates_meta() {
        let (_tmp, path) = temp_db();
        let conn = open(&path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let timeout: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert!(timeout > 0);
        assert_eq!(meta_get(&conn, "k").unwrap(), None);
        meta_set(&conn, "k", "one").unwrap();
        meta_set(&conn, "k", "two").unwrap();
        assert_eq!(meta_get(&conn, "k").unwrap().as_deref(), Some("two"));
    }

    #[test]
    fn reopening_keeps_data_and_does_not_rerun_migrations() {
        let (_tmp, path) = temp_db();
        let conn = open(&path).unwrap();
        meta_set(&conn, "k", "v").unwrap();
        let first = applied_migrations(&conn).unwrap();
        drop(conn);
        let conn = open(&path).unwrap();
        assert_eq!(meta_get(&conn, "k").unwrap().as_deref(), Some("v"));
        assert_eq!(applied_migrations(&conn).unwrap(), first);
        assert_eq!(first[0], "core-001-meta");
    }

    #[test]
    fn migrations_apply_in_order_and_only_new_ones_run() {
        let (_tmp, path) = temp_db();
        let mut conn = Connection::open(&path).unwrap();
        const A: &[Migration] = &[(
            "a-001",
            "CREATE TABLE a (x INTEGER PRIMARY KEY); INSERT INTO a VALUES (1);",
        )];
        const B1: &[Migration] = &[("b-001", "CREATE TABLE b (y INTEGER REFERENCES a (x));")];
        const B2: &[Migration] = &[
            ("b-001", "CREATE TABLE b (y INTEGER REFERENCES a (x));"),
            (
                "b-002",
                "ALTER TABLE b ADD COLUMN z TEXT; INSERT INTO b (y, z) VALUES (1, 'z');",
            ),
        ];
        migrate(&mut conn, &[A, B1]).unwrap();
        migrate(&mut conn, &[A, B2]).unwrap();
        migrate(&mut conn, &[A, B2]).unwrap();
        assert_eq!(
            applied_migrations(&conn).unwrap(),
            ["a-001", "b-001", "b-002"]
        );
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM b", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn failing_migration_rolls_back_and_names_itself() {
        let (_tmp, path) = temp_db();
        let mut conn = Connection::open(&path).unwrap();
        const BAD: &[Migration] = &[
            ("ok-001", "CREATE TABLE fine (x INTEGER);"),
            ("bad-001", "CREATE TABLE broken (;"),
        ];
        let err = migrate(&mut conn, &[BAD]).unwrap_err().to_string();
        assert!(err.contains("migration `bad-001` failed"), "{err}");
        assert_eq!(err.lines().count(), 1);
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('fine', 'schema_migrations')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0, "the whole batch must roll back");
    }

    #[test]
    fn registered_ids_are_unique_and_well_formed() {
        let mut seen = std::collections::HashSet::new();
        for (id, sql) in REGISTRY.iter().flat_map(|set| set.iter()) {
            assert!(seen.insert(*id), "duplicate migration id {id}");
            assert!(!id.trim().is_empty() && !sql.trim().is_empty());
        }
    }

    #[test]
    fn concurrent_opens_do_not_collide() {
        let (_tmp, path) = temp_db();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let conn = open(&path).unwrap();
                    meta_set(&conn, &format!("k{i}"), "v").unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let conn = open(&path).unwrap();
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM meta", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 8);
    }
}
