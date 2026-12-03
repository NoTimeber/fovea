//! Local persistence layer for Fovea (Layer 4).
//!
//! This module will host SQLite (WAL mode) connection management, schema migrations,
//! transactional repositories, schema-versioned JSON import/export with dangling-reference
//! repair, and online backups (`VACUUM INTO` / Backup API).

/// Current logical schema version reserved for local storage & JSON export metadata.
pub const SCHEMA_VERSION: u32 = 1;
