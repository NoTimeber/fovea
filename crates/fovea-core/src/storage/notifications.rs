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

use crate::domain::models::{
    GlobalReminderPrefs, ReminderNotification, ReminderTriggerKind, TaskNotificationConfig,
};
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

/// Setting key storing workspace-wide fine-grained reminder defaults (`OPT-28`).
pub const SETTING_GLOBAL_REMINDER_PREFS: &str = "global_reminder_prefs";

/// Setting key storing deduplicated fine-grained reminder fingerprints (`OPT-28`).
pub const SETTING_NOTIFIED_REMINDER_FINGERPRINTS: &str = "notified_reminder_fingerprints";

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

    /// Reads the workspace-wide fine-grained reminder defaults (`OPT-28`), falling back to
    /// [`GlobalReminderPrefs::default`] when unset or malformed.
    pub fn get_global_reminder_prefs(&self) -> CoreResult<GlobalReminderPrefs> {
        load_global_reminder_prefs(&self.conn)
    }

    /// Persists the workspace-wide fine-grained reminder defaults to `settings` (`OPT-28`).
    pub fn set_global_reminder_prefs(&mut self, prefs: &GlobalReminderPrefs) -> CoreResult<()> {
        let normalized = prefs.normalized();
        let value_json = serde_json::to_string(&normalized)?;
        let now = UtcTimestamp::now();
        self.conn.execute(
            "INSERT INTO settings (key, value_json, modified_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                modified_at = excluded.modified_at",
            (SETTING_GLOBAL_REMINDER_PREFS, &value_json, now.as_str()),
        )?;
        Ok(())
    }

    /// Evaluates all currently active fine-grained reminder triggers (`BeforeDue`, `DueOrOverdue`,
    /// `DeferAvailable`, `PlannedArrived`) in **one single SQL CTE query** (`OPT-28`), respecting
    /// `prefs` and per-task `tasks.notification_offsets_json` overrides without mutating dedup state.
    pub fn list_active_reminder_candidates_at(
        &self,
        now_local: NaiveDateTime,
        prefs: &GlobalReminderPrefs,
    ) -> CoreResult<Vec<ReminderNotification>> {
        query_active_reminder_candidates_single_sql(&self.conn, now_local, prefs)
    }

    /// Inspects fine-grained reminders that should surface at `now_local` (unacknowledged and
    /// unsnoozed, or whose snooze window has elapsed) without mutating persistent dedup state.
    pub fn peek_reminder_notifications(
        &self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<ReminderNotification>> {
        let prefs = load_global_reminder_prefs(&self.conn)?;
        let recorded =
            load_fingerprints_by_key(&self.conn, SETTING_NOTIFIED_REMINDER_FINGERPRINTS)?;
        let snoozed = load_snoozed_notifications(&self.conn)?;
        let candidates =
            query_active_reminder_candidates_single_sql(&self.conn, now_local, &prefs)?;
        Ok(candidates
            .into_iter()
            .filter(|n| match snoozed.get(&n.task_id) {
                Some(&until) => now_local >= until,
                None => !recorded.contains(&n.fingerprint),
            })
            .collect())
    }

    /// Atomically polls newly triggered fine-grained reminders at `now_local` (`OPT-28`), records
    /// their independent fingerprints in `settings.notified_reminder_fingerprints`, consumes
    /// elapsed snoozes, prunes stale fingerprints, and returns newly triggered reminders sorted by
    /// urgency descending then chronologically.
    pub fn poll_reminder_notifications(
        &mut self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<ReminderNotification>> {
        let tx = self.conn.transaction()?;
        let prefs = load_global_reminder_prefs(&tx)?;
        let recorded = load_fingerprints_by_key(&tx, SETTING_NOTIFIED_REMINDER_FINGERPRINTS)?;
        let snoozed = load_snoozed_notifications(&tx)?;
        let candidates = query_active_reminder_candidates_single_sql(&tx, now_local, &prefs)?;

        let mut newly_triggered = Vec::new();
        let mut active_fingerprints: BTreeSet<String> = BTreeSet::new();
        let mut active_task_ids: HashSet<Uuid> = HashSet::with_capacity(candidates.len());
        let mut next_snoozed = snoozed.clone();

        for reminder in candidates {
            active_task_ids.insert(reminder.task_id);
            active_fingerprints.insert(reminder.fingerprint.clone());

            match snoozed.get(&reminder.task_id) {
                Some(&until) if now_local < until => {}
                Some(_) => {
                    next_snoozed.remove(&reminder.task_id);
                    newly_triggered.push(reminder);
                }
                None => {
                    if !recorded.contains(&reminder.fingerprint) {
                        newly_triggered.push(reminder);
                    }
                }
            }
        }

        // Preserve any snoozes for tasks that are still active due candidates even when not in
        // reminder list; only clear elapsed snoozes we actually consumed above.
        if active_fingerprints != recorded {
            save_fingerprints_by_key(
                &tx,
                SETTING_NOTIFIED_REMINDER_FINGERPRINTS,
                &active_fingerprints,
            )?;
        }
        if next_snoozed != snoozed {
            save_snoozed_notifications(&tx, &next_snoozed)?;
        }

        tx.commit()?;
        Ok(newly_triggered)
    }

    /// Computes the earliest future local timestamp (`> now_local`) at which any active task will
    /// trigger a fine-grained reminder (`BeforeDue`, `DueOrOverdue`, `DeferAvailable`, or
    /// `PlannedArrived`) in a single SQL query (`OPT-28`).
    pub fn next_reminder_trigger_at(
        &self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Option<NaiveDateTime>> {
        let prefs = load_global_reminder_prefs(&self.conn)?;
        query_next_reminder_trigger_single_sql(&self.conn, now_local, &prefs)
    }
}

/// Removes persisted notification fingerprints and snooze entries for the given `task_ids`
/// inside an existing transaction (called when tasks have their `due_at`/`defer_at`/`planned_at`
/// or `notification_offsets_json` changed, are completed/dropped, or are soft-deleted).
pub(crate) fn clear_task_notification_state(
    conn: &Connection,
    task_ids: &[Uuid],
) -> CoreResult<()> {
    if task_ids.is_empty() {
        return Ok(());
    }
    let id_set: HashSet<Uuid> = task_ids.iter().copied().collect();

    for key in [
        SETTING_NOTIFIED_DUE_FINGERPRINTS,
        SETTING_NOTIFIED_REMINDER_FINGERPRINTS,
    ] {
        let mut recorded = load_fingerprints_by_key(conn, key)?;
        if !recorded.is_empty() {
            let before = recorded.len();
            recorded.retain(|fp| {
                parse_task_id_from_fingerprint(fp).is_none_or(|tid| !id_set.contains(&tid))
            });
            if recorded.len() != before {
                save_fingerprints_by_key(conn, key, &recorded)?;
            }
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
    load_fingerprints_by_key(conn, SETTING_NOTIFIED_DUE_FINGERPRINTS)
}

fn save_notified_fingerprints(
    conn: &Connection,
    fingerprints: &BTreeSet<String>,
) -> CoreResult<()> {
    save_fingerprints_by_key(conn, SETTING_NOTIFIED_DUE_FINGERPRINTS, fingerprints)
}

fn load_fingerprints_by_key(conn: &Connection, key: &str) -> CoreResult<BTreeSet<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(BTreeSet::new());
    };
    let parsed: Vec<String> = serde_json::from_str(raw.trim()).unwrap_or_default();
    Ok(parsed.into_iter().collect())
}

fn save_fingerprints_by_key(
    conn: &Connection,
    key: &str,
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
        (key, &value_json, now.as_str()),
    )?;
    Ok(())
}

fn load_global_reminder_prefs(conn: &Connection) -> CoreResult<GlobalReminderPrefs> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [SETTING_GLOBAL_REMINDER_PREFS],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(GlobalReminderPrefs::default());
    };
    Ok(serde_json::from_str::<GlobalReminderPrefs>(raw.trim())
        .map(|p| p.normalized())
        .unwrap_or_default())
}

struct ActiveScheduledTaskRow {
    task_id: Uuid,
    title: String,
    project_title: Option<String>,
    effective_defer_at: Option<FloatingLocalDateTime>,
    effective_planned_at: Option<FloatingLocalDateTime>,
    effective_due_at: Option<FloatingLocalDateTime>,
    notification_offsets_json: Option<String>,
}

fn load_active_scheduled_tasks_single_sql(
    conn: &Connection,
) -> CoreResult<Vec<ActiveScheduledTaskRow>> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE task_chain(
             id, title, project_title, own_closed, ancestor_closed,
             effective_defer_at, effective_planned_at, effective_due_at,
             notification_offsets_json, depth
         ) AS (
             SELECT
                 t.id,
                 t.title,
                 p.title AS project_title,
                 CASE WHEN t.completed_at IS NOT NULL OR t.dropped_at IS NOT NULL THEN 1 ELSE 0 END AS own_closed,
                 0 AS ancestor_closed,
                 CASE
                     WHEN t.defer_at IS NOT NULL AND p.defer_at IS NOT NULL THEN
                         CASE WHEN t.defer_at >= p.defer_at THEN t.defer_at ELSE p.defer_at END
                     WHEN t.defer_at IS NOT NULL THEN t.defer_at
                     ELSE p.defer_at
                 END AS effective_defer_at,
                 COALESCE(t.planned_at, p.planned_at) AS effective_planned_at,
                 CASE
                     WHEN t.due_at IS NOT NULL AND p.due_at IS NOT NULL THEN
                         CASE WHEN t.due_at <= p.due_at THEN t.due_at ELSE p.due_at END
                     WHEN t.due_at IS NOT NULL THEN t.due_at
                     ELSE p.due_at
                 END AS effective_due_at,
                 t.notification_offsets_json,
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
                     WHEN c.defer_at IS NOT NULL AND tc.effective_defer_at IS NOT NULL THEN
                         CASE WHEN c.defer_at >= tc.effective_defer_at THEN c.defer_at ELSE tc.effective_defer_at END
                     WHEN c.defer_at IS NOT NULL THEN c.defer_at
                     ELSE tc.effective_defer_at
                 END AS effective_defer_at,
                 COALESCE(c.planned_at, tc.effective_planned_at) AS effective_planned_at,
                 CASE
                     WHEN c.due_at IS NOT NULL AND tc.effective_due_at IS NOT NULL THEN
                         CASE WHEN c.due_at <= tc.effective_due_at THEN c.due_at ELSE tc.effective_due_at END
                     WHEN c.due_at IS NOT NULL THEN c.due_at
                     ELSE tc.effective_due_at
                 END AS effective_due_at,
                 c.notification_offsets_json,
                 tc.depth + 1 AS depth
             FROM tasks c
             JOIN task_chain tc ON c.parent_task_id = tc.id
             WHERE c.deleted_at IS NULL
               AND tc.depth < 64
         )
         SELECT id, title, project_title,
                effective_defer_at, effective_planned_at, effective_due_at,
                notification_offsets_json
         FROM task_chain
         WHERE own_closed = 0
           AND ancestor_closed = 0
           AND (
               effective_due_at IS NOT NULL
               OR effective_defer_at IS NOT NULL
               OR effective_planned_at IS NOT NULL
           )
         ORDER BY id ASC",
    )?;

    #[allow(clippy::type_complexity)]
    let raw_rows: Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut out = Vec::with_capacity(raw_rows.len());
    for (id_raw, title, project_title, defer_raw, planned_raw, due_raw, offsets_raw) in raw_rows {
        let task_id = parse_uuid_col(id_raw, "tasks.id")?;
        let effective_defer_at = defer_raw
            .as_deref()
            .map(FloatingLocalDateTime::parse_datetime)
            .transpose()
            .map_err(|err| CoreError::Storage(format!("invalid effective_defer_at: {err}")))?;
        let effective_planned_at = planned_raw
            .as_deref()
            .map(FloatingLocalDateTime::parse_datetime)
            .transpose()
            .map_err(|err| CoreError::Storage(format!("invalid effective_planned_at: {err}")))?;
        let effective_due_at = due_raw
            .as_deref()
            .map(FloatingLocalDateTime::parse_datetime)
            .transpose()
            .map_err(|err| CoreError::Storage(format!("invalid effective_due_at: {err}")))?;
        out.push(ActiveScheduledTaskRow {
            task_id,
            title,
            project_title,
            effective_defer_at,
            effective_planned_at,
            effective_due_at,
            notification_offsets_json: offsets_raw,
        });
    }
    Ok(out)
}

fn resolve_effective_task_reminder_config(
    raw_json: Option<&str>,
    global: &GlobalReminderPrefs,
) -> Option<TaskNotificationConfig> {
    match TaskNotificationConfig::from_json_opt(raw_json) {
        Some(custom) => {
            if custom.muted {
                None
            } else {
                Some(custom)
            }
        }
        None => {
            if global.enabled {
                Some(TaskNotificationConfig::from_global(global))
            } else {
                None
            }
        }
    }
}

fn query_active_reminder_candidates_single_sql(
    conn: &Connection,
    now_local: NaiveDateTime,
    prefs: &GlobalReminderPrefs,
) -> CoreResult<Vec<ReminderNotification>> {
    let rows = load_active_scheduled_tasks_single_sql(conn)?;
    let arrival_window = TimeDelta::hours(24);
    let mut reminders = Vec::new();

    for row in rows {
        let Some(cfg) =
            resolve_effective_task_reminder_config(row.notification_offsets_json.as_deref(), prefs)
        else {
            continue;
        };

        // 1. Due / BeforeDue triggers
        if let Some(due) = &row.effective_due_at {
            let due_naive = due.to_naive();
            if due_naive <= now_local {
                if cfg.notify_at_due {
                    let trigger_kind = ReminderTriggerKind::DueOrOverdue;
                    let fingerprint = format!(
                        "{}|{}|{}",
                        row.task_id,
                        due.as_str(),
                        trigger_kind.fingerprint_tag()
                    );
                    reminders.push(ReminderNotification {
                        task_id: row.task_id,
                        task_title: row.title.clone(),
                        project_title: row.project_title.clone(),
                        trigger_time: due.clone(),
                        trigger_kind,
                        fingerprint,
                    });
                }
            } else {
                // Pick the tightest (smallest lead_minutes) active BeforeDue threshold so opening
                // the app 10m before deadline fires 15m without double-firing 1h at the same instant.
                let mut active_lead: Option<u32> = None;
                for &lead in &cfg.before_due_minutes {
                    let Some(trigger_at) =
                        due_naive.checked_sub_signed(TimeDelta::minutes(i64::from(lead)))
                    else {
                        continue;
                    };
                    if trigger_at <= now_local {
                        active_lead = Some(match active_lead {
                            Some(prev) => prev.min(lead),
                            None => lead,
                        });
                    }
                }
                if let Some(lead_minutes) = active_lead {
                    let trigger_kind = ReminderTriggerKind::BeforeDue { lead_minutes };
                    let fingerprint = format!(
                        "{}|{}|{}",
                        row.task_id,
                        due.as_str(),
                        trigger_kind.fingerprint_tag()
                    );
                    reminders.push(ReminderNotification {
                        task_id: row.task_id,
                        task_title: row.title.clone(),
                        project_title: row.project_title.clone(),
                        trigger_time: due.clone(),
                        trigger_kind,
                        fingerprint,
                    });
                }
            }
        }

        // 2. DeferAvailable trigger (arrived within last 24h)
        if cfg.notify_on_defer
            && let Some(defer) = &row.effective_defer_at
        {
            let defer_naive = defer.to_naive();
            if defer_naive <= now_local
                && now_local.signed_duration_since(defer_naive) < arrival_window
            {
                let trigger_kind = ReminderTriggerKind::DeferAvailable;
                let fingerprint = format!(
                    "{}|{}|{}",
                    row.task_id,
                    defer.as_str(),
                    trigger_kind.fingerprint_tag()
                );
                reminders.push(ReminderNotification {
                    task_id: row.task_id,
                    task_title: row.title.clone(),
                    project_title: row.project_title.clone(),
                    trigger_time: defer.clone(),
                    trigger_kind,
                    fingerprint,
                });
            }
        }

        // 3. PlannedArrived trigger (arrived within last 24h)
        if cfg.notify_on_planned
            && let Some(planned) = &row.effective_planned_at
        {
            let planned_naive = planned.to_naive();
            if planned_naive <= now_local
                && now_local.signed_duration_since(planned_naive) < arrival_window
            {
                let trigger_kind = ReminderTriggerKind::PlannedArrived;
                let fingerprint = format!(
                    "{}|{}|{}",
                    row.task_id,
                    planned.as_str(),
                    trigger_kind.fingerprint_tag()
                );
                reminders.push(ReminderNotification {
                    task_id: row.task_id,
                    task_title: row.title.clone(),
                    project_title: row.project_title.clone(),
                    trigger_time: planned.clone(),
                    trigger_kind,
                    fingerprint,
                });
            }
        }
    }

    reminders.sort_by(|a, b| {
        b.trigger_kind
            .cmp(&a.trigger_kind)
            .then_with(|| a.trigger_time.cmp(&b.trigger_time))
            .then_with(|| a.task_id.cmp(&b.task_id))
    });
    Ok(reminders)
}

fn query_next_reminder_trigger_single_sql(
    conn: &Connection,
    now_local: NaiveDateTime,
    prefs: &GlobalReminderPrefs,
) -> CoreResult<Option<NaiveDateTime>> {
    let rows = load_active_scheduled_tasks_single_sql(conn)?;
    let mut earliest: Option<NaiveDateTime> = None;

    let mut consider = |candidate: NaiveDateTime| {
        if candidate > now_local {
            earliest = Some(match earliest {
                Some(prev) => prev.min(candidate),
                None => candidate,
            });
        }
    };

    for row in rows {
        let Some(cfg) =
            resolve_effective_task_reminder_config(row.notification_offsets_json.as_deref(), prefs)
        else {
            continue;
        };

        if let Some(due) = &row.effective_due_at {
            let due_naive = due.to_naive();
            if cfg.notify_at_due {
                consider(due_naive);
            }
            for &lead in &cfg.before_due_minutes {
                if let Some(trigger_at) =
                    due_naive.checked_sub_signed(TimeDelta::minutes(i64::from(lead)))
                {
                    consider(trigger_at);
                }
            }
        }

        if cfg.notify_on_defer
            && let Some(defer) = &row.effective_defer_at
        {
            consider(defer.to_naive());
        }

        if cfg.notify_on_planned
            && let Some(planned) = &row.effective_planned_at
        {
            consider(planned.to_naive());
        }
    }

    Ok(earliest)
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

#[cfg(test)]
mod opt28_reminder_storage_tests {
    use chrono::NaiveDate;

    use crate::domain::models::{
        GlobalReminderPrefs, REMINDER_LEAD_1D, REMINDER_LEAD_1H, REMINDER_LEAD_15M,
        ReminderTriggerKind, TaskNotificationConfig,
    };
    use crate::domain::{normalize_defer_at, normalize_due_at};
    use crate::storage::{CreateTaskInput, Storage, UpdateTaskInput};

    fn dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap()
    }

    #[test]
    fn opt28_before_due_15m_1h_1d_candidate_scan_and_independent_fingerprints() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .set_global_reminder_prefs(&GlobalReminderPrefs {
                enabled: true,
                before_due_minutes: vec![REMINDER_LEAD_15M, REMINDER_LEAD_1H, REMINDER_LEAD_1D],
                notify_at_due: true,
                notify_on_defer: false,
                notify_on_planned: false,
            })
            .unwrap();

        let task = storage
            .create_task(CreateTaskInput {
                title: "季度评审汇报".to_string(),
                due_at: Some(normalize_due_at("2026-12-10T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // 1. 20h before due -> BeforeDue(1d) fires once, second poll is deduplicated.
        let r1 = storage
            .poll_reminder_notifications(dt(2026, 12, 9, 22, 0))
            .unwrap();
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].task_id, task.id);
        assert_eq!(
            r1[0].trigger_kind,
            ReminderTriggerKind::BeforeDue {
                lead_minutes: REMINDER_LEAD_1D
            }
        );
        assert!(
            storage
                .poll_reminder_notifications(dt(2026, 12, 9, 22, 5))
                .unwrap()
                .is_empty(),
            "same 1d fingerprint must not re-fire"
        );

        // 2. 45m before due -> BeforeDue(1h) fires with independent fingerprint.
        let r2 = storage
            .poll_reminder_notifications(dt(2026, 12, 10, 17, 15))
            .unwrap();
        assert_eq!(r2.len(), 1);
        assert_eq!(
            r2[0].trigger_kind,
            ReminderTriggerKind::BeforeDue {
                lead_minutes: REMINDER_LEAD_1H
            }
        );

        // 3. 10m before due -> BeforeDue(15m) fires.
        let r3 = storage
            .poll_reminder_notifications(dt(2026, 12, 10, 17, 50))
            .unwrap();
        assert_eq!(r3.len(), 1);
        assert_eq!(
            r3[0].trigger_kind,
            ReminderTriggerKind::BeforeDue {
                lead_minutes: REMINDER_LEAD_15M
            }
        );

        // 4. At due time -> DueOrOverdue fires.
        let r4 = storage
            .poll_reminder_notifications(dt(2026, 12, 10, 18, 0))
            .unwrap();
        assert_eq!(r4.len(), 1);
        assert_eq!(r4[0].trigger_kind, ReminderTriggerKind::DueOrOverdue);
        assert!(
            storage
                .poll_reminder_notifications(dt(2026, 12, 10, 18, 5))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn opt28_defer_available_and_planned_arrived_candidates_and_dedup() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .set_global_reminder_prefs(&GlobalReminderPrefs {
                enabled: true,
                before_due_minutes: vec![],
                notify_at_due: true,
                notify_on_defer: true,
                notify_on_planned: true,
            })
            .unwrap();

        let t_defer = storage
            .create_task(CreateTaskInput {
                title: "等待推迟生效".to_string(),
                defer_at: Some(normalize_defer_at("2026-12-08T09:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t_planned = storage
            .create_task(CreateTaskInput {
                title: "今日计划编写文档".to_string(),
                planned_at: Some(normalize_defer_at("2026-12-08T08:30").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // At 08:25 neither has arrived.
        assert!(
            storage
                .poll_reminder_notifications(dt(2026, 12, 8, 8, 25))
                .unwrap()
                .is_empty()
        );

        // At 08:30 PlannedArrived fires.
        let p_res = storage
            .poll_reminder_notifications(dt(2026, 12, 8, 8, 30))
            .unwrap();
        assert_eq!(p_res.len(), 1);
        assert_eq!(p_res[0].task_id, t_planned.id);
        assert_eq!(p_res[0].trigger_kind, ReminderTriggerKind::PlannedArrived);

        // At 09:00 DeferAvailable fires while PlannedArrived stays deduplicated.
        let d_res = storage
            .poll_reminder_notifications(dt(2026, 12, 8, 9, 0))
            .unwrap();
        assert_eq!(d_res.len(), 1);
        assert_eq!(d_res[0].task_id, t_defer.id);
        assert_eq!(d_res[0].trigger_kind, ReminderTriggerKind::DeferAvailable);
    }

    #[test]
    fn opt28_per_task_override_mute_and_clear_on_schedule_change() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage
            .set_global_reminder_prefs(&GlobalReminderPrefs {
                enabled: true,
                before_due_minutes: vec![REMINDER_LEAD_15M],
                notify_at_due: true,
                notify_on_defer: false,
                notify_on_planned: false,
            })
            .unwrap();

        let muted_json = TaskNotificationConfig::muted().to_json_string().unwrap();
        let muted_task = storage
            .create_task(CreateTaskInput {
                title: "静音任务".to_string(),
                due_at: Some(normalize_due_at("2026-12-08T10:00").unwrap()),
                notification_offsets_json: Some(muted_json),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let custom_cfg = TaskNotificationConfig {
            muted: false,
            before_due_minutes: vec![REMINDER_LEAD_1H],
            notify_at_due: true,
            notify_on_defer: false,
            notify_on_planned: true,
        };
        let custom_task = storage
            .create_task(CreateTaskInput {
                title: "自定义提前 1 小时提醒".to_string(),
                due_at: Some(normalize_due_at("2026-12-08T11:00").unwrap()),
                notification_offsets_json: Some(custom_cfg.to_json_string().unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let triggered = storage
            .poll_reminder_notifications(dt(2026, 12, 8, 10, 15))
            .unwrap();
        assert_eq!(triggered.len(), 1);
        assert_eq!(triggered[0].task_id, custom_task.id);
        assert_ne!(triggered[0].task_id, muted_task.id);
        assert_eq!(
            triggered[0].trigger_kind,
            ReminderTriggerKind::BeforeDue {
                lead_minutes: REMINDER_LEAD_1H
            }
        );

        // Rescheduling custom_task clears its old fingerprint so the new deadline triggers cleanly.
        storage
            .update_task(
                custom_task.id,
                UpdateTaskInput {
                    due_at: Some(Some(normalize_due_at("2026-12-08T11:10").unwrap())),
                    ..UpdateTaskInput::default()
                },
            )
            .unwrap();
        let after_resched = storage
            .poll_reminder_notifications(dt(2026, 12, 8, 10, 15))
            .unwrap();
        assert_eq!(after_resched.len(), 1);
        assert_eq!(after_resched[0].task_id, custom_task.id);
    }

    #[test]
    fn opt28_next_reminder_trigger_at_and_global_prefs_roundtrip() {
        let mut storage = Storage::open_in_memory().unwrap();
        let prefs = GlobalReminderPrefs {
            enabled: true,
            before_due_minutes: vec![REMINDER_LEAD_1H, REMINDER_LEAD_15M],
            notify_at_due: true,
            notify_on_defer: true,
            notify_on_planned: true,
        };
        storage.set_global_reminder_prefs(&prefs).unwrap();
        let loaded = storage.get_global_reminder_prefs().unwrap();
        assert_eq!(loaded.before_due_minutes, vec![15, 60]);
        assert!(loaded.notify_on_defer && loaded.notify_on_planned);

        storage
            .create_task(CreateTaskInput {
                title: "下一次唤醒测试".to_string(),
                due_at: Some(normalize_due_at("2026-12-08T14:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // At 12:30, earliest future trigger is 13:00 (1h before 14:00).
        let next1 = storage
            .next_reminder_trigger_at(dt(2026, 12, 8, 12, 30))
            .unwrap();
        assert_eq!(next1, Some(dt(2026, 12, 8, 13, 0)));

        // At 13:00, earliest future trigger advances to 13:45 (15m before 14:00).
        let next2 = storage
            .next_reminder_trigger_at(dt(2026, 12, 8, 13, 0))
            .unwrap();
        assert_eq!(next2, Some(dt(2026, 12, 8, 13, 45)));

        // At 13:45, earliest future trigger advances to 14:00 (due).
        let next3 = storage
            .next_reminder_trigger_at(dt(2026, 12, 8, 13, 45))
            .unwrap();
        assert_eq!(next3, Some(dt(2026, 12, 8, 14, 0)));
    }
}
