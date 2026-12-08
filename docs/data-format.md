# Fovea 本地数据格式与导入合并规范

本文档定义 Fovea（Schema Version 3，对应 `v0.3`）的本地存储目录结构、SQLite 数据库 Schema、结构化 JSON 字段编码、全量 JSON 导出格式（`F-70`）以及导入合并确定性算法（`F-71`），可供用户备份恢复或第三方工具安全读取与生成兼容数据。

> 规范以 `crates/fovea-core` 真实实现为准，对应源码位置：
> - SQLite 迁移与连接配置：`crates/fovea-core/src/storage/migrations/`、`crates/fovea-core/src/storage/mod.rs`
> - 每日自动备份：`crates/fovea-core/src/storage/backup.rs`
> - 时间语义：`crates/fovea-core/src/domain/time.rs`
> - 重复规则：`crates/fovea-core/src/domain/repeat.rs`
> - 透视规则与布局：`crates/fovea-core/src/domain/perspective/`
> - JSON 导出与合并：`crates/fovea-core/src/storage/transfer.rs`、`crates/fovea-core/src/storage/transfer/merge.rs`

---

## 1. 本地数据目录与备份恢复

### 1.1 默认数据目录与文件布局

Fovea 不需要账号或云端服务，全部数据保存在本机单一数据目录内：

| 平台 | 主数据库路径 | 环境变量回退规则 |
| --- | --- | --- |
| Windows | `%APPDATA%\Fovea\fovea.db` | `APPDATA` 未设置或为空时回退至 `%USERPROFILE%\AppData\Roaming\Fovea\fovea.db` |
| macOS | `~/Library/Application Support/Fovea/fovea.db` | 依赖 `HOME` |
| Linux / Unix | `$XDG_DATA_HOME/fovea/fovea.db` | `XDG_DATA_HOME` 未设置或为空时回退至 `~/.local/share/fovea/fovea.db` |

典型目录结构如下：

```text
<data_dir>/
├── fovea.db                        # SQLite 主数据库（WAL 模式，PRAGMA user_version = 3）
├── fovea.db-wal                    # SQLite WAL 预写日志（运行时动态生成）
├── fovea.db-shm                    # SQLite WAL 共享内存索引（运行时动态生成）
└── backups/                        # 每日自动备份目录（F-72）
    ├── fovea-2026-12-06.db         # 可直接用 SQLite 打开的完整一致性快照
    ├── fovea-2026-12-05.db
    └── ...                         # 最多保留最近 7 份
```

SQLite 连接初始化固定启用以下 PRAGMA：

```sql
PRAGMA busy_timeout = 5000;
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
PRAGMA synchronous = NORMAL;
```

> **旧版路径兼容**：若默认目录尚无 `fovea.db` 且不存在孤立 `-wal`/`-shm` 残留文件，而同级数据根目录下存在旧版目录 `app.fovea.desktop/fovea.db`，启动时会使用 SQLite 在线备份 API 安全重放旧 WAL 并原子发布到新路径，原旧文件完整保留。

### 1.2 每日自动备份轮转规则（`F-72`）

- **触发时机**：每天首次启动时，以及应用保持运行跨过本地午夜 `00:00` 时自动执行一次。
- **命名规则**：严格为 `fovea-YYYY-MM-DD.db`（本地日历日期，固定 10 字符零填充）。同一自然日只保留当天第一份快照，已存在时不覆盖。
- **WAL 安全与原子性**：通过 SQLite 在线 Backup API（`rusqlite::backup::Backup`，每步 100 页、间隔 10 ms）先写入同目录临时文件 `.fovea-bak-<uuid>.tmp`，关闭目标连接后通过 `fs::rename` 原子替换，即使主库正处于 WAL 写入状态也保证快照完整且不会产生半截文件。
- **保留与清理策略**：默认保留最近 **7 份**（`DAILY_BACKUP_RETENTION = 7`）。清理时按文件名解析日期降序排列：
  1. 当日快照永不删除（即使系统时钟曾回拨、目录中存在未来日期文件）；
  2. 除当日外保留最新 6 份，更早的备份被删除；
  3. 仅处理文件名严格匹配 `fovea-YYYY-MM-DD.db` 且日期合法的普通文件（不跟随符号链接，目录及其他任意文件不受影响）。

### 1.3 从本地备份手动恢复

1. **完全退出 Fovea**：在系统托盘图标上右键点击「退出」（不要仅点击关闭按钮隐藏到托盘），确认没有残留 `fovea.exe` 进程。
2. **保护当前现场**：将当前 `<data_dir>/fovea.db`（以及可能存在的 `fovea.db-wal`、`fovea.db-shm`）复制到安全位置留底。
3. **清除原库及 WAL 伴随文件**：删除 `<data_dir>/fovea.db`，**务必一并删除 `fovea.db-wal` 与 `fovea.db-shm`**，防止 SQLite 在下次打开时将旧 WAL 重放到恢复的快照上导致数据损坏。
4. **还原快照**：将目标 `backups/fovea-YYYY-MM-DD.db` 复制到 `<data_dir>/fovea.db`。
5. **重新启动 Fovea**：启动后会自动检查并打开恢复后的数据库。

---

## 2. SQLite Schema v3 完整规范

当前数据库版本由 `PRAGMA user_version` 标识，值为 **`3`**。若打开高于当前程序支持版本的数据库，启动将被安全拒绝。

### 2.1 时间与通用字段约定

系统严格区分两类时间，禁止混用：

| 类别 | 适用字段 | 存储格式 | 语义与校验规则 |
| --- | --- | --- | --- |
| **UTC 审计时间戳**（`UtcTimestamp`） | `created_at`、`modified_at`、`completed_at`、`dropped_at`、`deleted_at`、`last_reviewed_at`、`next_review_at` | `YYYY-MM-DDTHH:MM:SS.sssZ`（如 `2026-12-03T06:30:00.000Z`） | ISO 8601 / RFC 3339 毫秒精度 UTC，年份范围 `0000..=9999`。固定宽度确保字典序与时间序完全一致；解析输入时接受带显式时区偏移的 RFC 3339 并标准化为 UTC，拒绝无时区的本地时间。每次写操作至少单调递增 1 ms（饱和上限 `9999-12-31T23:59:59.999Z`）。 |
| **本地浮动排期时间**（`FloatingLocalDateTime`） | `defer_at`、`planned_at`、`due_at` | `YYYY-MM-DDTHH:MM`（如 `2026-12-03T17:00`） | 无时区偏移的本地挂钟时间（分钟精度，年份 `0000..=9999`），始终按设备当前本地时区解释。界面交互仅输入纯日期 `YYYY-MM-DD` 时，默认套用用户在偏好设置「日期与时间」中配置的三字段默认时刻（出厂默认：`defer_at` 为 `00:00`、`planned_at` 为 `00:00`、`due_at` 为 `17:00`；显式输入时刻时以用户输入为准）；严格拒绝 `Z` / `+HH:MM` / `-HH:MM` 时区后缀。SQLite 与 JSON 持久化值均必须包含完整 `HH:MM`。 |

其他通用约定：
- **主键 `id`**：标准 36 字符小写连字符 UUID v4（如 `550e8400-e29b-41d4-a716-446655440000`）。
- **布尔列**：SQLite 中存为 `INTEGER NOT NULL DEFAULT 0 CHECK (col IN (0, 1))`；导出 JSON 中序列化为原生布尔值 `true` / `false`。
- **软删除**：除 `settings` 外，所有实体均不物理删行，删除仅写入 `deleted_at`（UTC）并同步递增 `modified_at`（UTC），确保后续导入合并不会使已删除数据复活。
- **同级排序键 `sort_key`**：按字典序比较的分形/词法排序字符串，插入或同级重排时无需批量改写兄弟记录。

### 2.2 核心表定义（共 7 张表）

#### 1. `folders`（文件夹）

| 字段 | SQLite 类型 | 约束与默认值 | 说明 |
| --- | --- | --- | --- |
| `id` | `TEXT` | `PRIMARY KEY NOT NULL` | UUID 主键 |
| `title` | `TEXT` | `NOT NULL CHECK (length(trim(title)) > 0)` | 文件夹标题 |
| `parent_folder_id` | `TEXT` | `NULL REFERENCES folders(id)` | 上级文件夹 ID（支持嵌套），`CHECK (parent_folder_id IS NULL OR parent_folder_id <> id)` |
| `sort_key` | `TEXT` | `NOT NULL` | 同级排序键 |
| `created_at` | `TEXT` | `NOT NULL` | 创建时间（UTC） |
| `modified_at` | `TEXT` | `NOT NULL` | 最后修改时间（UTC） |
| `deleted_at` | `TEXT` | `NULL` | 软删除时间（UTC） |

索引：`idx_folders_parent_active (parent_folder_id, sort_key) WHERE deleted_at IS NULL`、`idx_folders_modified_at (modified_at)`。

#### 2. `projects`（项目）

| 字段 | SQLite 类型 | 约束与默认值 | 说明 |
| --- | --- | --- | --- |
| `id` | `TEXT` | `PRIMARY KEY NOT NULL` | UUID 主键 |
| `title` | `TEXT` | `NOT NULL CHECK (length(trim(title)) > 0)` | 项目标题 |
| `note` | `TEXT` | `NULL` | 项目备注（不向下继承） |
| `folder_id` | `TEXT` | `NULL REFERENCES folders(id)` | 所属文件夹 ID；`NULL` 表示位于根层级 |
| `sort_key` | `TEXT` | `NOT NULL` | 同级排序键 |
| `project_type` | `TEXT` | `NOT NULL DEFAULT 'parallel' CHECK (IN ('sequential','parallel','single_actions'))` | 执行类型：顺序 / 并行 / 单项行动列表 |
| `status` | `TEXT` | `NOT NULL DEFAULT 'active' CHECK (IN ('active','on_hold','completed','dropped'))` | 项目状态 |
| `defer_at` | `TEXT` | `NULL` | 推迟时间（本地浮动，向下继承取较晚值） |
| `planned_at` | `TEXT` | `NULL` | **v3 新增**：计划日期（本地浮动，向下继承至未单独设值的任务，不触发逾期或阻塞） |
| `due_at` | `TEXT` | `NULL` | 截止时间（本地浮动，向下继承取较早值） |
| `flagged` | `INTEGER` | `NOT NULL DEFAULT 0 CHECK (IN (0, 1))` | 项目旗标（向下继承逻辑或） |
| `auto_complete` | `INTEGER` | `NOT NULL DEFAULT 0 CHECK (IN (0, 1))` | **v2 新增**：子任务全部完成时自动完成项目（`F-24`，单项行动列表永不触发） |
| `review_interval_days` | `INTEGER` | `NULL CHECK (IS NULL OR > 0)` | 定期检查间隔天数（应用层新建默认 `7`） |
| `last_reviewed_at` | `TEXT` | `NULL` | 上次检查时间（UTC；v2 迁移对历史 `NULL` 自动回填为 `created_at`） |
| `next_review_at` | `TEXT` | `NULL` | **v3 新增**：显式下次检查时间覆盖（UTC）；非空时优先于 `last_reviewed_at + review_interval_days`，标记已检查时自动清空恢复周期推进 |
| `completed_at` | `TEXT` | `NULL` | 完成时间（UTC） |
| `dropped_at` | `TEXT` | `NULL` | 放弃时间（UTC）；表级约束 `CHECK (NOT (completed_at IS NOT NULL AND dropped_at IS NOT NULL))` |
| `created_at` | `TEXT` | `NOT NULL` | 创建时间（UTC） |
| `modified_at` | `TEXT` | `NOT NULL` | 最后修改时间（UTC） |
| `deleted_at` | `TEXT` | `NULL` | 软删除时间（UTC） |

索引：`idx_projects_folder_active (folder_id, sort_key) WHERE deleted_at IS NULL`、`idx_projects_status_active (status) WHERE deleted_at IS NULL`、`idx_projects_modified_at (modified_at)`。

#### 3. `tasks`（任务 / 行动组）

| 字段 | SQLite 类型 | 约束与默认值 | 说明 |
| --- | --- | --- | --- |
| `id` | `TEXT` | `PRIMARY KEY NOT NULL` | UUID 主键 |
| `title` | `TEXT` | `NOT NULL CHECK (length(trim(title)) > 0)` | 任务标题 |
| `note` | `TEXT` | `NULL` | 备注 |
| `project_id` | `TEXT` | `NULL REFERENCES projects(id)` | 所属项目 ID；`NULL` 表示位于收件箱 |
| `parent_task_id` | `TEXT` | `NULL REFERENCES tasks(id)` | 父任务 ID（行动组/子任务），`CHECK (parent_task_id IS NULL OR parent_task_id <> id)` |
| `order_mode` | `TEXT` | `NOT NULL DEFAULT 'parallel' CHECK (IN ('parallel','sequential'))` | 作为行动组时的子任务执行模式 |
| `sort_key` | `TEXT` | `NOT NULL` | 同级排序键 |
| `defer_at` | `TEXT` | `NULL` | 推迟时间（本地浮动） |
| `planned_at` | `TEXT` | `NULL` | **v3 新增**：计划日期（本地浮动，不触发逾期或阻塞） |
| `due_at` | `TEXT` | `NULL` | 截止时间（本地浮动） |
| `flagged` | `INTEGER` | `NOT NULL DEFAULT 0 CHECK (IN (0, 1))` | 自身旗标 |
| `estimated_minutes` | `INTEGER` | `NULL CHECK (IS NULL OR >= 0)` | 预计时长（分钟，不继承） |
| `repeat_rule` | `TEXT` | `NULL` | 重复规则（规范 JSON，详见第 3.1 节） |
| `notification_offsets_json` | `TEXT` | `NULL` | **v3 新增**：单任务自定义提醒偏移配置 JSON（默认 `NULL` 沿用全局提醒偏好） |
| `spawned_next_task_id` | `TEXT` | `NULL` | **v2 新增**：完成/跳过重复任务后已生成的下一期任务 UUID，防止取消完成后再次完成导致序列分叉 |
| `completed_at` | `TEXT` | `NULL` | 完成时间（UTC） |
| `dropped_at` | `TEXT` | `NULL` | 放弃时间（UTC）；表级约束 `CHECK (NOT (completed_at IS NOT NULL AND dropped_at IS NOT NULL))` |
| `created_at` | `TEXT` | `NOT NULL` | 创建时间（UTC） |
| `modified_at` | `TEXT` | `NOT NULL` | 最后修改时间（UTC） |
| `deleted_at` | `TEXT` | `NULL` | 软删除时间（UTC） |

索引：`idx_tasks_project_parent_active`、`idx_tasks_inbox_active`、`idx_tasks_flagged_active`、`idx_tasks_due_active`、`idx_tasks_defer_active`、`idx_tasks_planned_active`、`idx_tasks_modified_at`。

#### 4. `tags`（标签）

| 字段 | SQLite 类型 | 约束与默认值 | 说明 |
| --- | --- | --- | --- |
| `id` | `TEXT` | `PRIMARY KEY NOT NULL` | UUID 主键 |
| `title` | `TEXT` | `NOT NULL CHECK (length(trim(title)) > 0)` | 标签名称（活跃标签全局唯一） |
| `sort_key` | `TEXT` | `NOT NULL` | 同级排序键 |
| `parent_tag_id` | `TEXT` | `NULL REFERENCES tags(id)` | 上级标签 ID，`CHECK (parent_tag_id IS NULL OR parent_tag_id <> id)` |
| `status` | `TEXT` | `NOT NULL DEFAULT 'active' CHECK (IN ('active','on_hold'))` | 标签状态：活跃 / 搁置 |
| `children_mutually_exclusive` | `INTEGER` | `NOT NULL DEFAULT 0 CHECK (IN (0, 1))` | **v3 新增**：父标签是否开启子标签互斥（开启后直接子标签互斥） |
| `created_at` | `TEXT` | `NOT NULL` | 创建时间（UTC） |
| `modified_at` | `TEXT` | `NOT NULL` | 最后修改时间（UTC） |
| `deleted_at` | `TEXT` | `NULL` | 软删除时间（UTC） |

索引：部分唯一索引 `idx_tags_active_title_unique ON tags (title) WHERE deleted_at IS NULL`（允许软删除旧标签后重建同名新标签）、`idx_tags_sort_active`、`idx_tags_modified_at`。

#### 5. `task_tags`（任务-标签关联）

| 字段 | SQLite 类型 | 约束与默认值 | 说明 |
| --- | --- | --- | --- |
| `id` | `TEXT` | `PRIMARY KEY NOT NULL` | 独立 UUID 主键（用于墓碑追踪，避免合并时已移除标签复活） |
| `task_id` | `TEXT` | `NOT NULL REFERENCES tasks(id)` | 关联任务 ID |
| `tag_id` | `TEXT` | `NOT NULL REFERENCES tags(id)` | 关联标签 ID |
| `sort_key` | `TEXT` | `NOT NULL` | 任务上标签的显示顺序键 |
| `created_at` | `TEXT` | `NOT NULL` | 创建时间（UTC） |
| `modified_at` | `TEXT` | `NOT NULL` | 最后修改时间（UTC） |
| `deleted_at` | `TEXT` | `NULL` | 软删除时间（UTC） |

索引：部分唯一索引 `idx_task_tags_active_pair_unique ON task_tags (task_id, tag_id) WHERE deleted_at IS NULL`、`idx_task_tags_task_active`、`idx_task_tags_tag_active`、`idx_task_tags_modified_at`。

#### 6. `perspectives`（自定义透视）

| 字段 | SQLite 类型 | 约束与默认值 | 说明 |
| --- | --- | --- | --- |
| `id` | `TEXT` | `PRIMARY KEY NOT NULL` | UUID 主键 |
| `title` | `TEXT` | `NOT NULL CHECK (length(trim(title)) > 0)` | 透视标题 |
| `icon` | `TEXT` | `NULL` | 可选图标键（预留展示用途） |
| `sort_key` | `TEXT` | `NOT NULL` | 侧栏大纲排序键 |
| `filter_rules_json` | `TEXT` | `NOT NULL` | 版本化规则树 JSON 文档（详见第 3.2 节） |
| `group_by` | `TEXT` | `NULL` | 分组维度；`NULL` 等价于 `"none"` |
| `sort_by` | `TEXT` | `NULL` | 排序字段；`NULL` 等价于 `"manual"` |
| `sort_order` | `TEXT` | `NOT NULL DEFAULT 'asc' CHECK (IN ('asc','desc'))` | 排序方向（`manual` 时忽略） |
| `created_at` | `TEXT` | `NOT NULL` | 创建时间（UTC） |
| `modified_at` | `TEXT` | `NOT NULL` | 最后修改时间（UTC） |
| `deleted_at` | `TEXT` | `NULL` | 软删除时间（UTC） |

索引：`idx_perspectives_sort_active (sort_key) WHERE deleted_at IS NULL`、`idx_perspectives_modified_at (modified_at)`。

#### 7. `settings`（本地偏好与状态键值）

| 字段 | SQLite 类型 | 约束与默认值 | 说明 |
| --- | --- | --- | --- |
| `key` | `TEXT` | `PRIMARY KEY NOT NULL CHECK (length(trim(key)) > 0)` | 设置键名 |
| `value_json` | `TEXT` | `NOT NULL` | JSON 编码的设置值 |
| `modified_at` | `TEXT` | `NOT NULL` | 最后修改时间（UTC） |

`fovea-core` 内置维护的常用键示例：
- `due_soon_days`：正整数 JSON（如 `2`），「即将到期」天数阈值（默认 `2` 天）。
- `notified_due_fingerprints`：已确认到期提醒指纹集合 JSON，防止重启后重复弹窗。
- `snoozed_due_notifications`：按任务 UUID 映射至本地挂钟时间（`YYYY-MM-DDTHH:MM:SS`）的持久化稍后提醒截止表。
- 其他偏好设置键（如主题模式、新建项目默认回顾周期、全局快捷键等）均遵循同样的 `key` / `value_json` / `modified_at` 结构，并随全量导出参与按 `modified_at` 的 LWW 合并。

---

## 3. 结构化 JSON 字段规范

### 3.1 重复规则（`tasks.repeat_rule`）

`tasks.repeat_rule` 存储紧凑 JSON 对象（字段采用 `camelCase`）：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `anchor` | `string` | 是 | `"fixed_schedule"`（`F-42` 固定周期，按计划日期推进并跳过已过期的逾期风暴）或 `"after_completion"`（`F-43` 完成后按实际完成日推进） |
| `unit` | `string` | 是 | `"days"` \| `"weeks"` \| `"months"` \| `"years"` |
| `interval` | `u32` | 是 | 重复步长，必须 `>= 1` |
| `weekdays` | `string[]` | 否 | 仅当 `unit == "weeks"` 时允许；取值为 `"mon"` \| `"tue"` \| `"wed"` \| `"thu"` \| `"fri"` \| `"sat"` \| `"sun"`，序列化前自动按周一至周日排序并去重；为空时省略该字段 |
| `anchorDay` | `u8` | 否 | `1..=31`；用于 `months`/`years` 规则锚定原始日期（如 1 月 31 日 → 2 月 28/29 日 → 3 月 31 日，避免月末漂移）；为 `null` 时省略该字段 |

示例：

```json
{"anchor":"fixed_schedule","unit":"weeks","interval":1,"weekdays":["mon","thu"]}
```

```json
{"anchor":"fixed_schedule","unit":"months","interval":1,"anchorDay":31}
```

```json
{"anchor":"after_completion","unit":"days","interval":3}
```

#### iCalendar `RRULE` 兼容说明

为兼容旧库或外部工具导入，解析器同时支持简化 iCalendar `RRULE` 语法（可选 `RRULE:` 前缀，参数名与值均不区分大小写，以 `;` 分隔）：

- `FREQ=DAILY|WEEKLY|MONTHLY|YEARLY`（必填）
- `INTERVAL=<正整数>`（可选，默认 `1`）
- `BYDAY=MO,TU,WE,TH,FR,SA,SU`（可选，仅 `FREQ=WEEKLY` 允许）
- `BYMONTHDAY=<1..=31>`（可选，映射为 `anchorDay`）
- `FOVEA_MODE=FIXED_SCHEDULE|AFTER_COMPLETION`（Fovea 扩展参数，可选，默认 `FIXED_SCHEDULE`）

示例：`RRULE:FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE,FR;FOVEA_MODE=FIXED_SCHEDULE`。

在数据库迁移启动阶段（`run_migrations`），任何可解析的遗留 `RRULE` 字符串会被自动、无损地规范化写回为上述标准 JSON 格式；导出 JSON 文件时则按 SQLite 当前文本原样输出以保证往返无损。

### 3.2 自定义透视（`perspectives`）

#### 规则树 JSON Schema（`filter_rules_json`）

`perspectives.filter_rules_json` 存储带版本号的 JSON 文档，顶层**有且仅有** `version` 与 `rule` 两个字段：

```json
{
  "version": 1,
  "rule": {
    "kind": "all",
    "rules": [
      { "kind": "status", "is": "available" },
      {
        "kind": "any",
        "rules": [
          { "kind": "date", "field": "due", "match": "overdue" },
          { "kind": "date", "field": "due", "match": "today" },
          { "kind": "flagged", "is": true }
        ]
      },
      { "kind": "estimate", "match": "at_most", "minutes": 30 }
    ]
  }
}
```

- `version`：必须为正整数，当前版本为 **`1`**。
- 严格校验策略：拒绝空字符串、未知版本、未知 `kind`/`match`/`field`/`is`、缺失字段、多余字段、错误类型、非法 UUID、非法日期（必须为严格 10 位 `YYYY-MM-DD` 且年份在 `0000..=9999`）、区间倒置（`min > max` 或 `start > end`）、超过深度上限（**`MAX_PERSPECTIVE_RULE_DEPTH = 16`**，叶节点深度为 1）或相对天数超过 **`MAX_PERSPECTIVE_RELATIVE_DAYS = 36500`**。错误消息携带精确 JSON Path（如 `$.rule.rules[2].days`）。
- 软删除任务（`deleted_at` 非空）永不匹配任何透视规则（包括 `all: []`）。

全部 9 种规则节点定义如下：

| `kind` | 允许字段与枚举值 | 匹配语义 |
| --- | --- | --- |
| `all` | `rules`: 节点数组（可空） | 逻辑与（AND）；空数组 `[]` 匹配所有非软删除任务 |
| `any` | `rules`: 节点数组（可空） | 逻辑或（OR）；空数组 `[]` 不匹配任何任务 |
| `not` | `rule`: 单个节点 | 逻辑非（NOT） |
| `status` | `is`: `available` \| `next_action` \| `blocked` \| `remaining` \| `completed` \| `dropped` | 读取任务正交状态，与内置「显示」过滤口径完全一致 |
| `tags` | `match`: `any_of` \| `all_of` \| `none_of` + `tag_ids`（UUID 数组）；或 `match`: `untagged` | 仅考察直接挂载在任务上的标签；空 `tag_ids` 时 `any_of` 永不匹配、`all_of`/`none_of` 恒匹配 |
| `project` | `match`: `any_of` + `project_ids`（UUID 数组）；或 `match`: `inbox` | 匹配 `task.project_id`；`inbox` 匹配 `project_id IS NULL` |
| `flagged` | `is`: `boolean` | 匹配有效旗标 `effective_flagged`（含继承自父任务与所属项目的旗标） |
| `estimate` | `match`: `at_most` / `at_least` + `minutes`（`u32`）；`between` + `min`, `max`（`u32`，`min <= max`）；或 `missing` | 仅考察任务自身 `estimated_minutes`（不继承）；未设时长仅匹配 `missing` |
| `date` | `field`: `due` \| `defer` \| `completed` \| `created` \| `modified`；`match` 见下表 | `due`/`defer` 取有效浮动日期；`completed`/`created`/`modified` 由 UTC 转换至当前本地时区再取日历日 |

`date` 节点的 `match` 变体：

| `match` | 额外字段 | 说明 |
| --- | --- | --- |
| `exists` / `missing` | 无 | 字段有值 / 无值 |
| `before` / `on` / `after` | `date`: `YYYY-MM-DD` | 按本地日历日比较（`<` / `==` / `>`，忽略时刻） |
| `between` | `start`, `end`: `YYYY-MM-DD` | 闭区间 `start <= d <= end`（要求 `start <= end`） |
| `today` | 无 | `d == today` |
| `next_days` | `days`: `u32`（`<= 36500`） | 闭区间 `today <= d <= today + days`（不含已逾期） |
| `last_days` | `days`: `u32`（`<= 36500`） | 闭区间 `today - days <= d <= today` |
| `overdue` | 无 | **仅 `field == "due"` 允许**；当前时刻已过有效截止时刻且任务未有效终结 |
| `due_soon` | 无 | **仅 `field == "due"` 允许**；落入 `due_soon_days` 阈值窗口（与 `TaskUrgency::DueSoon` 一致） |

#### 分组（`group_by`）与排序（`sort_by`, `sort_order`）

- **`group_by`**（SQLite 中 `NULL` 表示默认 `none`）：
  - `none`（不分组，单一「全部」组）
  - `project`（收件箱在前，其余按项目分组）
  - `tag`（按直接标签分组，多标签任务会出现在多个分组中；无标签归入「无标签」）
  - `due` / `defer`（按有效日期相对今天的 6 个日历桶分组：`past` 过去、`today` 今天、`tomorrow` 明天、`next_seven_days` 未来 7 天、`later` 更晚、`no_date` 无日期）
  - `flagged`（有效已标注在前，未标注在后）
  - `status`（按可用性顺序：`available`、`blocked`、`completed`、`dropped`）
- **`sort_by`**（SQLite 中 `NULL` 表示默认 `manual`）：
  - `manual`（保持大纲原始顺序，忽略 `sort_order`）
  - `due`（有效截止时间）、`defer`（有效推迟时间）
  - `title`（标题小写 Unicode 码点序）
  - `created`（创建时间）、`modified`（修改时间）、`completed`（完成时间）
  - `estimate`（预计时长分钟数）
  - `flagged`（有效旗标，升序时已标注在前）
- **`sort_order`**：`asc`（默认）或 `desc`。无论升序还是降序，**缺失值始终排在末尾**；主排序键相等时以输入位置稳定决胜。

---

## 4. 全量 JSON 导出（`F-70`）与导入合并算法（`F-71`）

### 4.1 导出文档顶层结构（`ExportDocument`）

导出操作在单次只读事务中读取全部 7 张表的每一行记录（**包含所有软删除墓碑记录**），格式化为缩进 JSON，先写入目标同目录临时文件 `.fovea-export-<uuid>.tmp` 并调用 `sync_all()` 刷盘，再通过 `fs::rename` 原子替换目标文件。

顶层结构：

```json
{
  "schema_version": 3,
  "exported_at": "2026-12-06T00:30:00.000Z",
  "app_version": "0.3.0",
  "folders": [ ... ],
  "projects": [ ... ],
  "tasks": [ ... ],
  "tags": [ ... ],
  "task_tags": [ ... ],
  "perspectives": [ ... ],
  "settings": [ ... ]
}
```

关键规范：
- `schema_version`（必填，`u32`）：导出时的数据库 Schema 版本号，当前为 `3`。
- `exported_at`（必填，`UtcTimestamp`）：导出时刻的规范 UTC 时间戳。
- `app_version`（可选，`string`）：生成该文件的 `fovea-core` 版本号（仅供参考，导入时不作兼容门禁）。
- 7 张表数组字段名与表名完全一致（`folders`、`projects`、`tasks`、`tags`、`task_tags`、`perspectives`、`settings`），缺失时按空数组 `[]` 处理；每条记录字段名与第 2.2 节 SQLite 列名 `snake_case` 逐列一致（布尔列输出 JSON `true`/`false`，可空列输出 `null`）。
- 导出顺序确定：6 张实体表按 `created_at ASC, id ASC` 排序，`settings` 按 `key ASC` 排序。
- 向后兼容 Schema v1 / v2 导出文件：导入时若缺失 v2 新增字段，`projects.auto_complete` 默认 `false`，`tasks.spawned_next_task_id` 默认 `null`；若缺失 v3 新增字段，`tasks.planned_at`、`tasks.notification_offsets_json`、`projects.planned_at`、`projects.next_review_at` 默认 `null`，`tags.children_mutually_exclusive` 默认 `false`。

### 4.2 导入合并确定性算法（`F-71`）

导入合并全程先在内存中确定性地计算合并计划（`plan_merge`），再在单个 SQLite `BEGIN IMMEDIATE` 事务内原子落盘。任何校验失败或 I/O/约束异常都会整笔回滚，本地数据库分毫不变。

#### 第一步：版本与结构前置校验

1. 拒绝 `schema_version == 0` 或 `schema_version > 3`（由更高版本导出的文件必须先升级 Fovea）。
2. 解析 JSON 并校验所有时间字符串（`UtcTimestamp` 自动标准化为 UTC 毫秒格式，`FloatingLocalDateTime` 严格校验无时区偏移且含 `HH:MM`）与枚举合法性。
3. 校验导入文档内部一致性：
   - 7 张表各自的主键（`id` 或 `settings.key`）在导入文件内不得重复；
   - `folders`/`projects`/`tasks`/`tags`/`perspectives` 的 `title` 与 `settings.key` 去除空白后不得为空；
   - `folders.parent_folder_id`、`tasks.parent_task_id`、`tags.parent_tag_id` 不得指向自身 `id`；
   - `projects` 与 `tasks` 不得同时设置 `completed_at` 与 `dropped_at`；
   - `projects.review_interval_days` 不得为 `0`。

#### 第二步：按主键 LWW（Last-Writer-Wins）合并

- **匹配键**：6 张实体表按 `id`（UUID）匹配，`settings` 按 `key` 匹配。
- **决胜规则**（对比已标准化为固定宽度 UTC 毫秒的 `modified_at`）：
  1. 本地不存在该主键 → **插入**导入记录（`inserted`）；
  2. 本地已存在且 `incoming.modified_at > local.modified_at`（严格更晚）→ **覆盖更新**为导入记录（`updated`）；
  3. 本地已存在且 `incoming.modified_at <= local.modified_at`（含**平局相等**）→ **保留本地记录不动**（`unchanged`）。
- **软删除墓碑参与同等 LWW**：因为导出包含 `deleted_at != null` 的墓碑记录且删除操作会递增 `modified_at`，较新的删除记录能正确覆盖较旧的未删除快照，反之若记录在删除后从未复活也不会被旧快照误还原。
- **`task_tags` 外键存在性前置过滤**：由于 `task_tags.task_id` 与 `task_tags.tag_id` 为 `NOT NULL` 外键，导入中的关联记录若其 `task_id` 或 `tag_id` 在合并后的 `tasks`/`tags` 中完全不存在（连墓碑也没有），则直接忽略丢弃（计入 `task_tags_discarded`），不写入数据库。

#### 第三步：确定性引用修复、同名标签归并与环断开

合并会产生跨设备并发操作遗留的悬空引用、同名冲突或父子环。所有修复均采用以下统一约定：
- **修复时间戳推进**：凡因修复被改动的行，其 `modified_at` 更新为 `max(now, current_modified_at + 1ms)`（饱和上限 `9999-12-31T23:59:59.999Z`），保证修复结果在后续同步中高于旧副本。
- **活跃行 vs 墓碑行判定**：活跃行（`deleted_at IS NULL`）引用的目标必须存在且同样活跃；墓碑行（`deleted_at IS NOT NULL`）只要求目标行在表中存在（以维持外键完整并保留历史），仅当目标行完全不存在时才清空其引用。

按以下**严格顺序**执行 5 个修复阶段：

1. **文件夹层级修复**：
   - `folders.parent_folder_id` 悬空（目标不存在，或活跃文件夹指向已软删除父文件夹）→ 置 `NULL` 提升至根层级（`folders_promoted_to_root`）；
   - 检测活跃文件夹父子环并断开（`hierarchy_cycles_broken`）。
2. **项目所属文件夹修复**：
   - `projects.folder_id` 悬空（目标文件夹不存在，或活跃项目指向已软删除文件夹）→ 置 `NULL` 提升至根层级（`projects_promoted_to_root`）。
3. **同名活跃标签归并与标签层级修复**（归并先于悬空父修复，使被归并标签的子标签可跟随至存活标签）：
   - 按 `title` 精确分组所有活跃标签；若同一标题存在多个活跃标签，按 **`(created_at ASC, id ASC)`** 确定性选出最早创建的作为唯一存活标签（双向导入最终收敛到同一 UUID）；
   - 其余重复标签被标为软删除（`tags_merged_by_title`）；原指向被归并标签的活跃子标签自动改指存活标签（若改指会导致自指则置 `NULL`）；
   - 修复悬空 `tags.parent_tag_id` → 置 `NULL` 提升至根层级（`tags_promoted_to_root`）；
   - 检测活跃标签父子环并断开（`hierarchy_cycles_broken`）。
4. **任务所属项目、父任务修复与环断开**：
   - `tasks.project_id` 悬空（目标项目不存在，或活跃任务指向已软删除项目）→ 置 `NULL` 回退至收件箱（`tasks_moved_to_inbox`）；
   - 在全部 `tasks.project_id` 确定后，检查 `tasks.parent_task_id`：若父任务不存在，或活跃任务的父任务已软删除，或父子任务 `project_id` 不一致 → 置 `NULL` 提升为当前项目顶层任务（`tasks_promoted_to_top_level`）。（注：若父子任务因同一项目被删而一起回退到收件箱，两者 `project_id` 同为 `NULL`，仍保留父子嵌套关系。）
   - 检测活跃任务父子环并断开（`hierarchy_cycles_broken`）。
5. **任务-标签关联修复与去重**：
   - 将活跃 `task_tags.tag_id` 中指向被归并标签的记录重定向到对应存活标签；
   - 若活跃 `task_tags` 对应的任务或标签已软删除 → 将该关联标为软删除（`task_tags_soft_deleted`）；
   - 若同一 `(task_id, tag_id)` 存在多条活跃关联 → 按 **`(created_at ASC, id ASC)`** 保留最早一条，其余软删除（`task_tags_deduplicated`）。

> **父子环断开确定性规则**（适用于 `folders`、`tags`、`tasks`）：
> 仅在活跃节点组成的父引用链中检测环（经过软删除墓碑的链不视为活跃环）。对每一个环，按 **`(modified_at, id)`** 选出**最近修改（时间相同时取 UUID 较大者）**的节点，将其 `parent_*_id` 置 `NULL` 提升至根/顶层并推进其 `modified_at`，其余节点保留原有父子关系。

#### 第四步：事务内原子落盘

1. 在同一 `BEGIN IMMEDIATE` 事务内开启 `PRAGMA defer_foreign_keys = ON;`，使外键约束延迟至 `COMMIT` 时刻统一校验（消除表间写入顺序依赖）。
2. 先将本次计划涉及改写的 `tags` 与 `task_tags` 临时移出部分唯一索引范围（避免两个标签互换名称或重排产生瞬态 `UNIQUE` 冲突），再仅对相对本地有变化的行执行全列 `INSERT ... ON CONFLICT DO UPDATE`。
3. 提交事务（`COMMIT`），返回包含每张表 `inserted`/`updated`/`unchanged` 与全部修复明细的 `ImportReport`。
