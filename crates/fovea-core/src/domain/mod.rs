//! GTD domain layer for Fovea (Layer 3).
//!
//! This module will host core entities (folders, projects, tasks, tags, perspectives),
//! UTC audit timestamps vs. floating local schedule times, attribute inheritance,
//! orthogonal task status derivation, repeat rules, perspective evaluation, and
//! in-memory substring search.

use serde::{Deserialize, Serialize};

/// Health snapshot reported by the pure Rust core crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreHealth {
    /// Crate name (`fovea-core`).
    pub core_name: String,
    /// Semantic version of `fovea-core`.
    pub core_version: String,
    /// Current runtime status (`"ok"` when healthy).
    pub status: String,
}
