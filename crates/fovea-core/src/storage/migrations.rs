//! Idempotent, transactional SQLite schema migrations driven by `PRAGMA user_version`.

use rusqlite::Connection;

use crate::domain::RepeatRule;
use crate::error::{CoreError, CoreResult};

/// Current SQLite schema version supported by this build of `fovea-core`.
pub const CURRENT_SCHEMA_VERSION: u32 = 3;

struct Migration {
    version: u32,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("migrations/0001_initial_schema.sql"),
    },
    Migration {
        version: 2,
        sql: include_str!("migrations/0002_v02_schema.sql"),
    },
    Migration {
        version: 3,
        sql: include_str!("migrations/0003_v03_r2_schema.sql"),
    },
];

/// Applies all pending migrations transactionally and ensures idempotent v0.2 column &
/// legacy `repeat_rule` upgrades on already-v2 databases, returning the resulting schema version.
pub fn run_migrations(conn: &mut Connection) -> CoreResult<u32> {
    let mut current: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

    if current > CURRENT_SCHEMA_VERSION {
        return Err(CoreError::Storage(format!(
            "database schema version {current} is newer than supported version {CURRENT_SCHEMA_VERSION}"
        )));
    }

    for migration in MIGRATIONS {
        if migration.version > current {
            let tx = conn.transaction()?;
            tx.execute_batch(migration.sql)?;
            tx.pragma_update(None, "user_version", migration.version)?;
            tx.commit()?;
            current = migration.version;
        }
    }

    ensure_v02_post_migration_columns_and_data(conn)?;

    Ok(current)
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> CoreResult<bool> {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&sql)?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(cols.iter().any(|c| c == column))
}

fn ensure_v02_post_migration_columns_and_data(conn: &mut Connection) -> CoreResult<()> {
    let needs_spawned_col = !table_has_column(conn, "tasks", "spawned_next_task_id")?;

    // Collect any legacy non-JSON iCal RRULE strings so we can losslessly normalize them
    // into canonical JSON without mutating already-valid JSON or failing on corrupted text.
    let rrule_upgrades: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, repeat_rule
             FROM tasks
             WHERE repeat_rule IS NOT NULL AND trim(repeat_rule) <> ''",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut upgrades = Vec::new();
        for (id, raw) in rows {
            if RepeatRule::from_json_str(&raw).is_ok() {
                continue;
            }
            if let Ok(rule) = RepeatRule::from_rrule_str(&raw)
                && let Ok(canonical_json) = rule.to_json_string()
            {
                upgrades.push((id, canonical_json));
            }
        }
        upgrades
    };

    if !needs_spawned_col && rrule_upgrades.is_empty() {
        return Ok(());
    }

    let tx = conn.transaction()?;
    if needs_spawned_col {
        tx.execute_batch("ALTER TABLE tasks ADD COLUMN spawned_next_task_id TEXT NULL;")?;
    }
    for (task_id, canonical_json) in rrule_upgrades {
        tx.execute(
            "UPDATE tasks SET repeat_rule = ?1 WHERE id = ?2",
            (&canonical_json, &task_id),
        )?;
    }
    tx.commit()?;

    Ok(())
}
