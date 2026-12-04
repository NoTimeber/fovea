//! Idempotent, transactional SQLite schema migrations driven by `PRAGMA user_version`.

use rusqlite::Connection;

use crate::error::{CoreError, CoreResult};

/// Current SQLite schema version supported by this build of `fovea-core`.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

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
];

/// Applies all pending migrations transactionally and returns the resulting schema version.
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

    Ok(current)
}
