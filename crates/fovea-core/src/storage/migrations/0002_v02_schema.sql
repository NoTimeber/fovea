-- Fovea v0.2 schema migration (version 2)
-- * Adds `projects.auto_complete` toggle for automatic project completion (F-24).
-- * Adds `tasks.spawned_next_task_id` to track repeat-task lineage and prevent series forking.
-- * Backfills `projects.last_reviewed_at` from `created_at` when NULL so periodic
--   review scheduling (F-52) is always well-defined on upgraded v0.1 databases.

ALTER TABLE projects
    ADD COLUMN auto_complete INTEGER NOT NULL DEFAULT 0 CHECK (auto_complete IN (0, 1));

ALTER TABLE tasks
    ADD COLUMN spawned_next_task_id TEXT NULL;

UPDATE projects
SET last_reviewed_at = created_at
WHERE last_reviewed_at IS NULL;
