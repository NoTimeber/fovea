-- Fovea v0.3 round-2 schema migration (version 3)
-- * Adds `tasks.planned_at` (floating local YYYY-MM-DDTHH:MM) and partial index for OPT-17.
-- * Adds `tasks.notification_offsets_json` for per-task reminder offset overrides (OPT-28).
-- * Adds `projects.planned_at` (floating local YYYY-MM-DDTHH:MM) for OPT-17 inheritance.
-- * Adds `projects.next_review_at` (UTC YYYY-MM-DDTHH:MM:SS.sssZ) for explicit review date override (OPT-29).
-- * Adds `tags.children_mutually_exclusive` boolean toggle for mutually exclusive child tag groups (OPT-20).

ALTER TABLE tasks
    ADD COLUMN planned_at TEXT NULL;

ALTER TABLE tasks
    ADD COLUMN notification_offsets_json TEXT NULL;

CREATE INDEX IF NOT EXISTS idx_tasks_planned_active
    ON tasks (planned_at)
    WHERE deleted_at IS NULL AND planned_at IS NOT NULL;

ALTER TABLE projects
    ADD COLUMN planned_at TEXT NULL;

ALTER TABLE projects
    ADD COLUMN next_review_at TEXT NULL;

ALTER TABLE tags
    ADD COLUMN children_mutually_exclusive INTEGER NOT NULL DEFAULT 0
        CHECK (children_mutually_exclusive IN (0, 1));
