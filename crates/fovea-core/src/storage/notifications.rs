//! Local due-notification polling, persistent deduplication, persistent snooze, and
//! single-SQL bulk due-candidate queries (`F-60`).
//!
//! Persists notified fingerprints and snooze deadlines in `settings` under
//! [`SETTING_NOTIFIED_DUE_FINGERPRINTS`] and [`SETTING_SNOOZED_DUE_NOTIFICATIONS`] so the
//! 7-table schema stays intact and restarting Fovea preserves both deduplication and snooze state.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{Datelike, NaiveDateTime, TimeDelta};
use rusqlite::{Connection, OptionalExtension};
use uuid::Uuid;

use crate::domain::{
    DueNotification, DueNotificationKind, FloatingLocalDateTime, TaskLifecycleStatus, TaskUrgency,
    UtcTimestamp, compute_task_urgency,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{parse_uuid_col, query_active_entity_exists};
use crate::storage::{EntityId, Storage};

/// Setting key storing deduplicated notified due fingerprints (`settings.key`).
pub const SETTING_NOTIFIED_DUE_FINGERPRINTS: &str = "notified_due_fingerprints";

/// Setting key storing persistent per-task snooze deadlines (`settings.key`).
pub const SETTING_SNOOZED_DUE_NOTIFICATIONS: &str = "snoozed_due_notifications";

const SNOOZE_TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

impl Storage {
    /// Returns all currently `Active`, non-deleted tasks (excluding closed ancestors and closed or
    /// on-hold projects) whose effective due timestamp is `DueOrOverdue` or `DueSoon` under
    /// `(now_local, due_soon_days)`.
    ///
    /// Executes in **one single SQL query** (zero N+1 even with 5,000+ due tasks) and does NOT
    /// filter by `notified_due_fingerprints` or `snoozed_due_notifications`, enabling O(1)-SQL
    /// reconciliation of active in-memory notification banners.
    pub fn list_active_due_candidates_at(
        &self,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> CoreResult<Vec<DueNotification>> {
        query_active_due_candidates_single_sql(&self.conn, now_local, due_soon_days)
    }

    /// Convenience wrapper over [`Storage::list_active_due_candidates_at`] using the workspace's
    /// configured `settings.due_soon_days` threshold.
    pub fn list_active_due_candidates(
        &self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<DueNotification>> {
        let due_soon_days = crate::storage::load_due_soon_days(&self.conn)?;
        self.list_active_due_candidates_at(now_local, due_soon_days)
    }

    /// Persistently snoozes due notifications for `task_id` until `snoozed_until` (local wall
    /// clock). While `now_local < snoozed_until`, `peek_due_notifications` and
    /// `poll_due_notifications` suppress the task; once `now_local >= snoozed_until` (and the task
    /// remains active and due/due-soon), the task re-surfaces even if its fingerprint was already
    /// acknowledged previously.
    pub fn snooze_due_notification(
        &mut self,
        task_id: impl EntityId,
        snoozed_until: NaiveDateTime,
    ) -> CoreResult<()> {
        let uuid = task_id.parse_uuid()?;
        let tx = self.conn.transaction()?;
        if !query_active_entity_exists(&tx, "tasks", uuid)? {
            return Err(CoreError::NotFound(format!("task '{uuid}'")));
        }

        let mut snoozed = load_snoozed_notifications(&tx)?;
        snoozed.insert(uuid, snoozed_until);
        save_snoozed_notifications(&tx, &snoozed)?;
        tx.commit()?;
        Ok(())
    }

    /// Inspects due / due-soon notifications at `now_local` that should surface right now
    /// (either unacknowledged and unsnoozed, or whose persistent snooze deadline has elapsed),
    /// without mutating persistent deduplication or snooze state.
    pub fn peek_due_notifications(
        &self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<DueNotification>> {
        let due_soon_days = crate::storage::load_due_soon_days(&self.conn)?;
        let recorded = load_notified_fingerprints(&self.conn)?;
        let snoozed = load_snoozed_notifications(&self.conn)?;
        let candidates =
            query_active_due_candidates_single_sql(&self.conn, now_local, due_soon_days)?;
        Ok(candidates
            .into_iter()
            .filter(|n| match snoozed.get(&n.task_id) {
                Some(&until) => now_local >= until,
                None => !recorded.contains(&n.fingerprint),
            })
            .collect())
    }

    /// Marks the given notification fingerprints as delivered in `settings`, clearing any
    /// corresponding snooze entries and persisting across restarts.
    pub fn acknowledge_due_notifications(&mut self, fingerprints: &[String]) -> CoreResult<()> {
        if fingerprints.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let mut recorded = load_notified_fingerprints(&tx)?;
        let mut snoozed = load_snoozed_notifications(&tx)?;
        let mut snooze_changed = false;

        for fp in fingerprints {
            if !fp.trim().is_empty() {
                recorded.insert(fp.clone());
                if let Some(tid) = parse_task_id_from_fingerprint(fp)
                    && snoozed.remove(&tid).is_some()
                {
                    snooze_changed = true;
                }
            }
        }
        save_notified_fingerprints(&tx, &recorded)?;
        if snooze_changed {
            save_snoozed_notifications(&tx, &snoozed)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically checks for newly due / due-soon (or snooze-expired) active tasks at `now_local`,
    /// records their fingerprints in `settings`, consumes elapsed snooze entries, prunes stale
    /// fingerprints/snoozes for tasks that are no longer active/due, and returns the triggered
    /// notifications sorted chronologically by `effective_due_at ASC`.
    pub fn poll_due_notifications(
        &mut self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<DueNotification>> {
        let tx = self.conn.transaction()?;
        let due_soon_days = crate::storage::load_due_soon_days(&tx)?;
        let recorded = load_notified_fingerprints(&tx)?;
        let snoozed = load_snoozed_notifications(&tx)?;
        let candidates = query_active_due_candidates_single_sql(&tx, now_local, due_soon_days)?;

        let mut newly_triggered = Vec::new();
        let mut active_fingerprints: BTreeSet<String> = BTreeSet::new();
        let mut active_task_ids: HashSet<Uuid> = HashSet::with_capacity(candidates.len());
        let mut next_snoozed = snoozed.clone();

        for notification in candidates {
            active_task_ids.insert(notification.task_id);
            active_fingerprints.insert(notification.fingerprint.clone());

            match snoozed.get(&notification.task_id) {
                Some(&until) if now_local < until => {
                    // Still snoozed: keep snooze entry intact and suppress notification.
                }
                Some(_) => {
                    // Snooze deadline reached: re-trigger and clear snooze entry.
                    next_snoozed.remove(&notification.task_id);
                    newly_triggered.push(notification);
                }
                None => {
                    if !recorded.contains(&notification.fingerprint) {
                        newly_triggered.push(notification);
                    }
                }
            }
        }

        // Prune snooze entries for tasks that are no longer active/due.
        next_snoozed.retain(|tid, _| active_task_ids.contains(tid));

        if active_fingerprints != recorded {
            save_notified_fingerprints(&tx, &active_fingerprints)?;
        }
        if next_snoozed != snoozed {
            save_snoozed_notifications(&tx, &next_snoozed)?;
        }

        tx.commit()?;
        Ok(newly_triggered)
    }
}

/// Removes persisted notification fingerprints and snooze entries for the given `task_ids`
/// inside an existing transaction (called when tasks have their `due_at` cleared/changed, are
/// completed/dropped, or are soft-deleted).
pub(crate) fn clear_task_notification_state(
    conn: &Connection,
    task_ids: &[Uuid],
) -> CoreResult<()> {
    if task_ids.is_empty() {
        return Ok(());
    }
    let id_set: HashSet<Uuid> = task_ids.iter().copied().collect();

    let mut recorded = load_notified_fingerprints(conn)?;
    if !recorded.is_empty() {
        let before = recorded.len();
        recorded.retain(|fp| {
            parse_task_id_from_fingerprint(fp).is_none_or(|tid| !id_set.contains(&tid))
        });
        if recorded.len() != before {
            save_notified_fingerprints(conn, &recorded)?;
        }
    }

    let mut snoozed = load_snoozed_notifications(conn)?;
    if !snoozed.is_empty() {
        let before = snoozed.len();
        snoozed.retain(|tid, _| !id_set.contains(tid));
        if snoozed.len() != before {
            save_snoozed_notifications(conn, &snoozed)?;
        }
    }

    Ok(())
}

fn query_active_due_candidates_single_sql(
    conn: &Connection,
    now_local: NaiveDateTime,
    due_soon_days: u32,
) -> CoreResult<Vec<DueNotification>> {
    let window_end_str = format_window_end_for_sql(now_local, due_soon_days);

    let mut stmt = conn.prepare(
        "WITH RECURSIVE task_chain(
             id, title, project_title, own_closed, ancestor_closed, effective_due_at, depth
         ) AS (
             SELECT
                 t.id,
                 t.title,
                 p.title AS project_title,
                 CASE WHEN t.completed_at IS NOT NULL OR t.dropped_at IS NOT NULL THEN 1 ELSE 0 END AS own_closed,
                 0 AS ancestor_closed,
                 CASE
                     WHEN t.due_at IS NOT NULL AND p.due_at IS NOT NULL THEN
                         CASE WHEN t.due_at <= p.due_at THEN t.due_at ELSE p.due_at END
                     WHEN t.due_at IS NOT NULL THEN t.due_at
                     ELSE p.due_at
                 END AS effective_due_at,
                 0 AS depth
             FROM tasks t
             LEFT JOIN projects p
               ON t.project_id = p.id
              AND p.deleted_at IS NULL
             LEFT JOIN tasks parent_t
               ON t.parent_task_id = parent_t.id
              AND parent_t.deleted_at IS NULL
             WHERE t.deleted_at IS NULL
               AND parent_t.id IS NULL
               AND (p.id IS NULL OR p.status = 'active')

             UNION ALL

             SELECT
                 c.id,
                 c.title,
                 tc.project_title,
                 CASE WHEN c.completed_at IS NOT NULL OR c.dropped_at IS NOT NULL THEN 1 ELSE 0 END AS own_closed,
                 CASE WHEN tc.own_closed = 1 OR tc.ancestor_closed = 1 THEN 1 ELSE 0 END AS ancestor_closed,
                 CASE
                     WHEN c.due_at IS NOT NULL AND tc.effective_due_at IS NOT NULL THEN
                         CASE WHEN c.due_at <= tc.effective_due_at THEN c.due_at ELSE tc.effective_due_at END
                     WHEN c.due_at IS NOT NULL THEN c.due_at
                     ELSE tc.effective_due_at
                 END AS effective_due_at,
                 tc.depth + 1 AS depth
             FROM tasks c
             JOIN task_chain tc ON c.parent_task_id = tc.id
             WHERE c.deleted_at IS NULL
               AND tc.depth < 64
         )
         SELECT id, title, project_title, effective_due_at
         FROM task_chain
         WHERE own_closed = 0
           AND ancestor_closed = 0
           AND effective_due_at IS NOT NULL
           AND effective_due_at <= ?1
         ORDER BY effective_due_at ASC, id ASC",
    )?;

    let raw_rows: Vec<(String, String, Option<String>, String)> = stmt
        .query_map([&window_end_str], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut notifications = Vec::with_capacity(raw_rows.len());
    for (id_raw, title, project_title, due_raw) in raw_rows {
        let task_id = parse_uuid_col(id_raw, "tasks.id")?;
        let due_dt = FloatingLocalDateTime::parse_datetime(&due_raw).map_err(|err| {
            CoreError::Storage(format!(
                "invalid floating local datetime in effective_due_at ('{due_raw}'): {err}"
            ))
        })?;
        let kind = if due_dt.to_naive() <= now_local {
            Some(DueNotificationKind::DueOrOverdue)
        } else if compute_task_urgency(
            TaskLifecycleStatus::Active,
            None,
            false,
            Some(&due_dt),
            now_local,
            due_soon_days,
        ) == TaskUrgency::DueSoon
        {
            Some(DueNotificationKind::DueSoon)
        } else {
            None
        };

        if let Some(kind) = kind {
            let fingerprint = format!("{}|{}|{}", task_id, due_dt.as_str(), kind.as_str());
            notifications.push(DueNotification {
                task_id,
                task_title: title,
                project_title,
                effective_due_at: due_dt,
                kind,
                fingerprint,
            });
        }
    }

    notifications.sort_by(|a, b| {
        a.effective_due_at
            .cmp(&b.effective_due_at)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });

    Ok(notifications)
}

fn format_window_end_for_sql(now_local: NaiveDateTime, due_soon_days: u32) -> String {
    let window_end = if due_soon_days == 0 {
        now_local
    } else {
        TimeDelta::try_days(i64::from(due_soon_days))
            .and_then(|delta| now_local.checked_add_signed(delta))
            .unwrap_or(NaiveDateTime::MAX)
    };
    if window_end == NaiveDateTime::MAX || window_end.year() > 9999 {
        "9999-12-31T23:59".to_string()
    } else {
        window_end.format("%Y-%m-%dT%H:%M").to_string()
    }
}

fn parse_task_id_from_fingerprint(fingerprint: &str) -> Option<Uuid> {
    let prefix = fingerprint.split('|').next()?;
    Uuid::parse_str(prefix.trim()).ok()
}

fn load_notified_fingerprints(conn: &Connection) -> CoreResult<BTreeSet<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [SETTING_NOTIFIED_DUE_FINGERPRINTS],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(BTreeSet::new());
    };
    let parsed: Vec<String> = serde_json::from_str(raw.trim()).unwrap_or_default();
    Ok(parsed.into_iter().collect())
}

fn save_notified_fingerprints(
    conn: &Connection,
    fingerprints: &BTreeSet<String>,
) -> CoreResult<()> {
    let list: Vec<&str> = fingerprints.iter().map(String::as_str).collect();
    let value_json = serde_json::to_string(&list)?;
    let now = UtcTimestamp::now();
    conn.execute(
        "INSERT INTO settings (key, value_json, modified_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
            value_json = excluded.value_json,
            modified_at = excluded.modified_at",
        (SETTING_NOTIFIED_DUE_FINGERPRINTS, &value_json, now.as_str()),
    )?;
    Ok(())
}

fn load_snoozed_notifications(conn: &Connection) -> CoreResult<BTreeMap<Uuid, NaiveDateTime>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [SETTING_SNOOZED_DUE_NOTIFICATIONS],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(BTreeMap::new());
    };
    let parsed: BTreeMap<String, String> = serde_json::from_str(raw.trim()).unwrap_or_default();
    let mut map = BTreeMap::new();
    for (id_str, ts_str) in parsed {
        let Ok(uuid) = Uuid::parse_str(id_str.trim()) else {
            continue;
        };
        if let Some(dt) = parse_snooze_timestamp(&ts_str) {
            map.insert(uuid, dt);
        }
    }
    Ok(map)
}

fn save_snoozed_notifications(
    conn: &Connection,
    snoozed: &BTreeMap<Uuid, NaiveDateTime>,
) -> CoreResult<()> {
    let encoded: BTreeMap<String, String> = snoozed
        .iter()
        .map(|(id, dt)| {
            (
                id.to_string(),
                dt.format(SNOOZE_TIMESTAMP_FORMAT).to_string(),
            )
        })
        .collect();
    let value_json = serde_json::to_string(&encoded)?;
    let now = UtcTimestamp::now();
    conn.execute(
        "INSERT INTO settings (key, value_json, modified_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
            value_json = excluded.value_json,
            modified_at = excluded.modified_at",
        (SETTING_SNOOZED_DUE_NOTIFICATIONS, &value_json, now.as_str()),
    )?;
    Ok(())
}

fn parse_snooze_timestamp(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw.trim();
    NaiveDateTime::parse_from_str(trimmed, SNOOZE_TIMESTAMP_FORMAT)
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M"))
        .ok()
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.naive_local())
        })
}
