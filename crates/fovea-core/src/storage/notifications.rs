//! Local due-notification polling and persistent deduplication (`F-60`).
//!
//! Persists notified fingerprints as a JSON array in `settings` under
//! [`SETTING_NOTIFIED_DUE_FINGERPRINTS`] so the 7-table schema stays intact and
//! restarting Fovea never re-fires duplicate notifications for the same task and deadline.

use std::collections::BTreeSet;

use chrono::NaiveDateTime;
use rusqlite::{Connection, OptionalExtension};

use crate::domain::{
    DueNotification, DueNotificationKind, ProjectStatus, TaskUrgency, UtcTimestamp,
};
use crate::error::CoreResult;
use crate::storage::Storage;
use crate::storage::tasks::evaluate_all_active_workspace_tasks;

/// Setting key storing deduplicated notified due fingerprints (`settings.key`).
pub const SETTING_NOTIFIED_DUE_FINGERPRINTS: &str = "notified_due_fingerprints";

impl Storage {
    /// Inspects due / due-soon notifications at `now_local` that have NOT yet been acknowledged,
    /// without mutating persistent deduplication state.
    pub fn peek_due_notifications(
        &self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<DueNotification>> {
        let recorded = load_notified_fingerprints(&self.conn)?;
        let candidates = collect_current_due_candidates(&self.conn, now_local)?;
        Ok(candidates
            .into_iter()
            .filter(|n| !recorded.contains(&n.fingerprint))
            .collect())
    }

    /// Marks the given notification fingerprints as delivered in `settings`, persisting across restarts.
    pub fn acknowledge_due_notifications(&mut self, fingerprints: &[String]) -> CoreResult<()> {
        if fingerprints.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let mut recorded = load_notified_fingerprints(&tx)?;
        for fp in fingerprints {
            if !fp.trim().is_empty() {
                recorded.insert(fp.clone());
            }
        }
        save_notified_fingerprints(&tx, &recorded)?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically checks for newly due / due-soon active tasks at `now_local`, records their
    /// fingerprints in `settings` so subsequent polls (even after restart) never fire duplicates,
    /// prunes stale fingerprints for tasks that are no longer active/due, and returns the newly
    /// triggered notifications sorted chronologically by `effective_due_at ASC`.
    pub fn poll_due_notifications(
        &mut self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<DueNotification>> {
        let tx = self.conn.transaction()?;
        let recorded = load_notified_fingerprints(&tx)?;
        let candidates = collect_current_due_candidates(&tx, now_local)?;

        let mut newly_triggered = Vec::new();
        let mut active_fingerprints: BTreeSet<String> = BTreeSet::new();

        for notification in candidates {
            active_fingerprints.insert(notification.fingerprint.clone());
            if !recorded.contains(&notification.fingerprint) {
                newly_triggered.push(notification);
            }
        }

        // Persist the pruned active fingerprint set so stale entries for completed/deleted/rescheduled
        // tasks never accumulate unboundedly, while all currently active notified items stay deduplicated.
        if active_fingerprints != recorded {
            save_notified_fingerprints(&tx, &active_fingerprints)?;
        }

        tx.commit()?;
        Ok(newly_triggered)
    }
}

fn collect_current_due_candidates(
    conn: &Connection,
    now_local: NaiveDateTime,
) -> CoreResult<Vec<DueNotification>> {
    let all_views = evaluate_all_active_workspace_tasks(conn, now_local)?;
    let mut notifications = Vec::new();

    for view in all_views {
        // Exclude closed tasks, tasks under closed ancestors, and tasks in closed or on-hold projects.
        if view.is_effectively_closed() {
            continue;
        }
        if matches!(view.project_status, Some(ProjectStatus::OnHold)) {
            continue;
        }
        let Some(due_dt) = view.effective.effective_due_at.clone() else {
            continue;
        };

        let urgency = view.urgency(now_local);
        let kind = if due_dt.to_naive() <= now_local {
            Some(DueNotificationKind::DueOrOverdue)
        } else if urgency == TaskUrgency::DueSoon {
            Some(DueNotificationKind::DueSoon)
        } else {
            None
        };

        if let Some(kind) = kind {
            let fingerprint = format!("{}|{}|{}", view.task.id, due_dt.as_str(), kind.as_str());
            notifications.push(DueNotification {
                task_id: view.task.id,
                task_title: view.task.title,
                project_title: view.project_title,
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
