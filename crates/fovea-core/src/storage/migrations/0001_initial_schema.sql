-- Fovea initial schema (version 1)
-- Aligns with the 7 core tables specified in the requirements document:
-- folders, projects, tasks, tags, task_tags, perspectives, settings.
--
-- Timestamp conventions:
-- * Audit timestamps (created_at, modified_at, completed_at, dropped_at,
--   deleted_at, last_reviewed_at): ISO 8601 UTC with millisecond precision
--   (YYYY-MM-DDTHH:MM:SS.sssZ).
-- * Schedule timestamps (defer_at, due_at): Floating local time
--   (YYYY-MM-DDTHH:MM), without timezone offset.

CREATE TABLE IF NOT EXISTS folders (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    parent_folder_id TEXT NULL REFERENCES folders(id),
    sort_key TEXT NOT NULL,
    created_at TEXT NOT NULL,
    modified_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    CHECK (parent_folder_id IS NULL OR parent_folder_id <> id)
);

CREATE INDEX IF NOT EXISTS idx_folders_parent_active
    ON folders (parent_folder_id, sort_key)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_folders_modified_at
    ON folders (modified_at);

CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    note TEXT NULL,
    folder_id TEXT NULL REFERENCES folders(id),
    sort_key TEXT NOT NULL,
    project_type TEXT NOT NULL DEFAULT 'parallel'
        CHECK (project_type IN ('sequential', 'parallel', 'single_actions')),
    status TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'on_hold', 'completed', 'dropped')),
    defer_at TEXT NULL,
    due_at TEXT NULL,
    flagged INTEGER NOT NULL DEFAULT 0 CHECK (flagged IN (0, 1)),
    review_interval_days INTEGER NULL
        CHECK (review_interval_days IS NULL OR review_interval_days > 0),
    last_reviewed_at TEXT NULL,
    completed_at TEXT NULL,
    dropped_at TEXT NULL,
    created_at TEXT NOT NULL,
    modified_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    CHECK (NOT (completed_at IS NOT NULL AND dropped_at IS NOT NULL))
);

CREATE INDEX IF NOT EXISTS idx_projects_folder_active
    ON projects (folder_id, sort_key)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_projects_status_active
    ON projects (status)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_projects_modified_at
    ON projects (modified_at);

CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    note TEXT NULL,
    project_id TEXT NULL REFERENCES projects(id),
    parent_task_id TEXT NULL REFERENCES tasks(id),
    order_mode TEXT NOT NULL DEFAULT 'parallel'
        CHECK (order_mode IN ('parallel', 'sequential')),
    sort_key TEXT NOT NULL,
    defer_at TEXT NULL,
    due_at TEXT NULL,
    flagged INTEGER NOT NULL DEFAULT 0 CHECK (flagged IN (0, 1)),
    estimated_minutes INTEGER NULL
        CHECK (estimated_minutes IS NULL OR estimated_minutes >= 0),
    repeat_rule TEXT NULL,
    completed_at TEXT NULL,
    dropped_at TEXT NULL,
    created_at TEXT NOT NULL,
    modified_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    CHECK (NOT (completed_at IS NOT NULL AND dropped_at IS NOT NULL)),
    CHECK (parent_task_id IS NULL OR parent_task_id <> id)
);

CREATE INDEX IF NOT EXISTS idx_tasks_project_parent_active
    ON tasks (project_id, parent_task_id, sort_key)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_tasks_inbox_active
    ON tasks (sort_key)
    WHERE deleted_at IS NULL
      AND project_id IS NULL
      AND completed_at IS NULL
      AND dropped_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_tasks_flagged_active
    ON tasks (flagged)
    WHERE deleted_at IS NULL
      AND completed_at IS NULL
      AND dropped_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_tasks_due_active
    ON tasks (due_at)
    WHERE deleted_at IS NULL AND due_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_tasks_defer_active
    ON tasks (defer_at)
    WHERE deleted_at IS NULL AND defer_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_tasks_modified_at
    ON tasks (modified_at);

CREATE TABLE IF NOT EXISTS tags (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    sort_key TEXT NOT NULL,
    parent_tag_id TEXT NULL REFERENCES tags(id),
    status TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'on_hold')),
    created_at TEXT NOT NULL,
    modified_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    CHECK (parent_tag_id IS NULL OR parent_tag_id <> id)
);

-- Partial unique index: only active (non-soft-deleted) tags must have unique titles,
-- allowing users to recreate a tag with the same title after soft-deleting an old one.
CREATE UNIQUE INDEX IF NOT EXISTS idx_tags_active_title_unique
    ON tags (title)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_tags_sort_active
    ON tags (sort_key)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_tags_modified_at
    ON tags (modified_at);

CREATE TABLE IF NOT EXISTS task_tags (
    id TEXT PRIMARY KEY NOT NULL,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    tag_id TEXT NOT NULL REFERENCES tags(id),
    sort_key TEXT NOT NULL,
    created_at TEXT NOT NULL,
    modified_at TEXT NOT NULL,
    deleted_at TEXT NULL
);

-- Prevent duplicate active attachments of the same tag to the same task while
-- preserving soft-deleted tombstones so merge/import never resurrects removed tags.
CREATE UNIQUE INDEX IF NOT EXISTS idx_task_tags_active_pair_unique
    ON task_tags (task_id, tag_id)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_task_tags_task_active
    ON task_tags (task_id, sort_key)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_task_tags_tag_active
    ON task_tags (tag_id)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_task_tags_modified_at
    ON task_tags (modified_at);

CREATE TABLE IF NOT EXISTS perspectives (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL CHECK (length(trim(title)) > 0),
    icon TEXT NULL,
    sort_key TEXT NOT NULL,
    filter_rules_json TEXT NOT NULL,
    group_by TEXT NULL,
    sort_by TEXT NULL,
    sort_order TEXT NOT NULL DEFAULT 'asc'
        CHECK (sort_order IN ('asc', 'desc')),
    created_at TEXT NOT NULL,
    modified_at TEXT NOT NULL,
    deleted_at TEXT NULL
);

CREATE INDEX IF NOT EXISTS idx_perspectives_sort_active
    ON perspectives (sort_key)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_perspectives_modified_at
    ON perspectives (modified_at);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY NOT NULL CHECK (length(trim(key)) > 0),
    value_json TEXT NOT NULL,
    modified_at TEXT NOT NULL
);
