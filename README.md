# Fovea

Fovea 是一款开源、本地优先、轻量的 GTD 任务管理软件，全栈采用 **纯 Rust（Edition 2024）+ `winit` + `CPUI 0.1.3` + SQLite WAL** 原生无 WebView 架构，当前已完成 **`v0.2` 完整 GTD 桌面引擎与界面闭环**（优先支持 Windows 桌面版，随后扩展至 macOS 与 iOS）。

## 架构分层

仓库采用 Cargo Workspace 的**纯 Rust 三包单向依赖架构**（`fovea` → `fovea-app` → `fovea-core`），零 Node.js、零 WebView2、零跨语言 IPC 序列化：

1. **可执行入口包（`crates/fovea`）**：极薄的桌面二进制入口，配置 Windows Release 子系统并直接启动 `fovea_app::run()`。
2. **界面应用层（`crates/fovea-app`）**：基于 `CPUI 0.1.3`（纯 CPU 软渲染 + 原生 CJK/IME + AccessKit 无障碍）的简体中文多栏桌面壳，包含可拖拽分栏（`Resizable`）、六大内置视图导航（`收件箱` / `项目` / `标签` / `预测` / `已标注` / `检查`）、四级可用性过滤与即将到期阈值弹出面板、重复规则检查器、跨视图全局搜索、零空闲开销到期提醒横幅、跨平台快捷键映射（`Keymap`）与 `Offscreen` 无头 UI 测试；进程内直接调用 `fovea-core`。
3. **领域与数据核心（`crates/fovea-core`）**：零 UI 依赖的纯 Rust 领域模型与 `rusqlite (bundled)` SQLite WAL 数据层，包含 7 张核心表事务迁移（`PRAGMA user_version = 2`）、UTC 审计时间戳与本地浮动排期时间（仅设日期时推迟默认 `00:00`、截止默认 `23:59`）、属性向下继承、正交可用性/下一步/阻塞推导、固定周期与完成后重复引擎、预测/定期检查/跨视图全局搜索/到期通知去重引擎，以及 WAL 安全的在线备份 API。

## 目录结构

```text
.
├── .cargo/config.toml                   # Windows MSVC 静态 CRT (+crt-static) 配置
├── Cargo.toml                           # Cargo Workspace 根配置与软渲染优化 Profile
├── Cargo.lock                           # 桌面二进制锁文件
├── LICENSE                              # 本项目 MIT 开源许可证正文
├── THIRD_PARTY_NOTICES.md               # 第三方开源组件许可证与 CPUI Apache-2.0 NOTICE 归属声明
├── 开源 GTD 任务管理软件 需求文档.md      # 产品与技术架构需求规格
└── crates/
    ├── fovea/                           # 极薄可执行入口（fovea / fovea.exe）
    │   ├── Cargo.toml
    │   └── src/main.rs
    ├── fovea-app/                       # CPUI 0.1.3 简体中文桌面界面层
    │   ├── Cargo.toml
    │   └── src/
    │       ├── lib.rs                   # 窗口配置（Options）、旧库自动迁移与 run() 入口
    │       ├── app.rs                   # FoveaApp 主壳、内存缓存同步与 Offscreen 集成测试
    │       ├── views.rs                 # 六大内置视图（收件箱/项目/标签/预测/已标注/检查）与 Keymap
    │       ├── forecast_ui.rs           # 预测（Forecast）日期条与虚拟化分组排期时间轴（F-51）
    │       ├── review_ui.rs             # 检查（Review）待检查队列侧栏、无下一步健康诊断与工作台（F-52）
    │       ├── search_ui.rs             # 跨视图全局搜索分组舞台（项目/标签/动作）与虚拟滚动（F-54）
    │       ├── notifier.rs              # 零空闲开销到期提醒调度器、防风暴横幅与跨午夜刷新（F-60）
    │       ├── display_popover.rs       # 顶栏「显示」弹出面板、项目顺序/自动完成与子任务控制条
    │       ├── data_transfer.rs         # 顶栏「数据」弹出面板：JSON 导出与导入合并入口、每日自动备份状态（F-70 / F-71 / F-72）
    │       ├── repeat_ui.rs             # 重复规则检查器卡片与列表胶囊（F-42 / F-43）
    │       ├── inspector.rs             # 右侧分组卡片检查器（任务/项目双向编辑、检查周期与快捷加期）
    │       ├── outline.rs               # 项目/文件夹与标签树扁平化、面包屑与同级排序工具
    │       ├── appear.rs                # 220ms 新建条目渐显与平滑展开动画跟踪器
    │       ├── text_edit.rs             # 统一焦点/光标镜像、失焦保稿与 Win32 IME 输入保真
    │       ├── widgets.rs               # 顶栏、窄图标轨、完成圆圈与旗标等自绘组件
    │       ├── theme.rs                 # Light/Dark 配色体系与排期/时长格式化
    │       ├── paths.rs                 # 跨平台本地 SQLite 路径（含旧版路径）解析
    │       └── error.rs                 # 应用层统一错误类型
    └── fovea-core/                      # 纯 Rust 领域与 SQLite WAL 存储核心（零 UI 依赖）
        ├── Cargo.toml
        ├── src/
        │   ├── domain/                  # models.rs / state.rs / repeat.rs / time.rs / sort_key.rs
        │   └── storage/                 # folders.rs / projects.rs / tasks.rs / tags.rs / forecast.rs / search.rs / notifications.rs / migrations.rs / transfer.rs（JSON 导出与导入合并）/ backup.rs（每日自动备份）
        └── tests/                       # storage_tests.rs / repository_tests.rs / v02_core_tests.rs / transfer_tests.rs / backup_tests.rs
```

## 本地数据库位置

首次启动时会自动创建数据目录并初始化 SQLite WAL 数据库：

- **Windows**：`%APPDATA%\Fovea\fovea.db`
- **macOS**：`~/Library/Application Support/Fovea/fovea.db`
- **Linux**：`$XDG_DATA_HOME/fovea/fovea.db`（未设置时回退至 `~/.local/share/fovea/fovea.db`）

若新路径下尚无 `fovea.db`，启动时会先校验目标目录是否存在孤立的 `-wal` / `-shm` 伴随事务文件（并发场景下会立即复查主库文件以放行另一进程刚发布的正常 WAL 库；若主库确系缺失则停止启动以保护现场，绝不删除残留文件或在其上新建/发布主库）。确认无冲突且同级数据根目录下存在旧版（`app.fovea.desktop/fovea.db`）数据库时，会严格校验路径元数据（绝不吞没权限/I/O 错误），通过 SQLite 在线备份 API 安全重放 `.db-wal` 写入同目录暂存快照并执行启动查询校验与 WAL 检查点，最后通过非覆盖原子硬链接发布至新路径（并发启动不覆盖胜出进程新数据，原旧目录文件完整保留作为安全兜底）。

## v0.2 核心能力一览

### 1. 基础架构、快速收集与双向检查器（v0.1 夯实）
- **统一顶栏与六色窄图标轨**：左侧图标轨按 `收件箱 / 项目 / 标签 / 预测 / 已标注 / 检查` 顺序排列并实时显示胶囊计数（其中`预测`显示逾期+今日截止任务数，`检查`显示待检查项目数）；顶栏支持视图前进/后退历史、显示选项弹出面板、一键新建动作、快速入口（任意视图直入收件箱）、搜索与边栏/检查器显隐切换。
- **项目/文件夹与多级标签大纲**：支持文件夹、项目与多级标签树的增删改、折叠展开、同级上下排序、状态切换与属性继承。
- **主舞台流体卡片与分组检查器**：任务与项目全字段双向编辑（支持中文 IME、失焦/关闭自动保稿与并发锁保护）；支持推迟（`00:00`）/截止（`23:59`）日历与五段式快捷加期条（`今天 | +1 天 | +1 周 | +1 个月 | ✕`）、预计时长预设与备注编辑。

### 2. 项目执行顺序、自动完成与子任务层级（`F-22`, `F-24`, `F-12`）
- **三种项目执行类型**：支持**并行**（全部未阻塞任务可执行，首个为下一步）、**顺序**（仅首个未完成前置任务可执行，其余自动标为受阻并在前置完成/放弃后自动解锁）与**单项行动列表**（所有可执行任务互不阻塞且均视为下一步）。
- **项目自动完成**：可按项目开启「子任务全部完成时自动完成项目」，完成最后一个未完成动作时自动完结项目（单项行动列表、重复任务生成新实例及放弃任务均不会误触发）。
- **多级子任务与动作组**：支持缩进（`Ctrl+]`）/升级（`Ctrl+[`）与添加子任务，动作组支持独立设置并行/顺序执行模式，且阻塞状态沿祖先树准确向下推导并在任务行中展示缩进层级与状态徽标。

### 3. 四级可用性过滤与即将到期阈值设置（`F-56`）
- **顶栏「显示」弹出面板**：支持在**仅下一步（Next Only）**、**仅可执行（Available）**、**剩余全部（Remaining，默认）**、**全部含已完成/已放弃（All）**四档视图过滤间实时切换，并支持自定义 `即将到期（Due Soon）` 天数阈值（持久化至 `settings.due_soon_days`），主舞台与检查器的琥珀色即将到期提示与红色逾期高亮即时联动。

### 4. 重复任务引擎（`F-42`, `F-43`）
- **两种重复模式**：支持**固定周期（Fixed Schedule）**（按天/周/月/年及星期多选推进，月末 31 日与闰年 2 月 29 日无漂移，逾期完成自动跳过风暴）与**完成后重复（Repeat After Completion）**（以实际完成日期为锚点并保留原有推迟-截止时间跨度）。
- **闭环操作**：检查器提供重复规则编辑与**跳过本次**（放弃当前期并自动生成下一期），列表中清晰展示重复循环胶囊；完成重复任务时自动生成带新 UUID 并继承标签的下一期实例。

### 5. 预测视图（`F-51`）与定期检查视图（`F-52`）
- **预测（Forecast）**：红色日历主题视角，顶部提供「过去（逾期） / 今天 / 未来多日 / 未来」横向日期格筛选条与「显示推迟生效项」开关；下方采用虚拟化分组时间轴展示逾期、今日及未来日程，支持直接勾选完成（含重复任务生成下一期）、切换旗标、联动右侧检查器与一键「+ 新建当日截止」动作（带 220ms 渐显动画）。
- **检查（Review）**：紫蓝色定期回顾工作台，左侧二级大纲支持 `待检查 (N)` 与 `全部计划` 队列切换（纳入活跃与搁置项目，自动排除已完成/已放弃项目）；主舞台展示上次/下次检查日期、检查周期快捷分段（每 3 天 / 1 周 / 2 周 / 1 月及自定义天数）与项目状态切换，自动检测「活跃项目缺少可执行下一步」并给出警告横幅与内联快速添加框；点击 **`✓ 标记已检查`** 自动更新 `last_reviewed_at`、递减左侧徽标计数并平滑推进至下一个待检查项目。项目检查器同步支持查看与修改检查周期及上次检查日期。

### 6. 跨视图全局搜索（`F-54`）与零空闲开销到期提醒（`F-60`）
- **跨视图全局搜索**：顶栏搜索框保留默认 `当前视图` 实时过滤，并支持一键或按 `Ctrl+Shift+F` 切换至 `全部内容` 跨视图全局搜索（基于多词 AND 匹配同时检索项目、标签与任务标题/备注/路径），点击命中项可直接跳转至对应项目、标签或任务所属上下文。
- **到期提醒通知与跨午夜刷新**：内置防风暴非模态到期提醒横幅（超过 3 条自动折叠摘要），支持 `查看动作` 直接定位并展开检查器、`稍后提醒` 与 `× 知道了` 确认消隐；已提醒指纹持久化于 SQLite `settings`，同一截止时刻不重复弹窗；空闲帧与常规交互帧严守 **0 条 SQLite 查询**与 **0 无效重绘**，跨越本地午夜 `00:00` 自动刷新缓存使推迟到期任务即时变为可执行、新逾期任务即时标红。

## v0.3 进行中

### JSON 导出与导入合并（`F-70`, `F-71`）
- **入口**：顶栏「数据」按钮弹出面板，提供「导出为 JSON 文件…」与「从 JSON 文件导入并合并…」，通过系统文件对话框选择位置；结果以右下角提示与错误横幅反馈。
- **导出**：把 7 张表的全部记录（含软删除记录）写入一个 JSON 文件，顶层带 `schema_version` 与 `exported_at`；先写同目录临时文件再原子替换，不会留下半截文件。
- **导入合并**：按 `id` 比较 `modified_at`，较新的一方生效，时间相同时保留本地；整个导入在一个事务内完成，文件无效或由更新版本导出时整体拒绝，本地数据不变。合并后无法撤销，建议先导出一份。
- **引用修复**：任务所属项目缺失或已删除时回到收件箱；父任务缺失、已删除或跨项目时升为顶层任务；项目/文件夹/标签的上级缺失时移到根层级；任务或标签已删除的标签关联做软删除。此外，同名的活跃标签会并入创建最早的一个，由互相移动造成的父子环会在最近修改的节点处断开。

### 每日自动备份（`F-72`）
- **时机**：每天首次启动时，以及应用保持打开跨过本地午夜时，各自动备份一次；同一天只保留当天第一份快照。
- **位置与命名**：数据库同级的 `backups` 目录（Windows 为 `%APPDATA%\Fovea\backups`），文件名 `fovea-YYYY-MM-DD.db`，是可直接用 SQLite 打开的完整数据库。
- **方式**：通过 SQLite 在线 Backup API 生成一致性快照，数据库处于 WAL 模式、正在使用时也安全；先写临时文件再原子改名。
- **保留**：只保留最近 7 份；清理时只删除文件名严格符合上述格式的普通文件，目录里的其他文件不会被动。
- **失败处理**：备份失败不影响启动和使用，会在错误横幅中提示，当天不再重试；顶栏「数据」面板显示最近一次备份日期、份数与目录。
- **恢复**：目前需手动操作——退出应用后，用某一天的快照替换 `fovea.db`（并删除同目录的 `fovea.db-wal` / `fovea.db-shm`）。

## 桌面快捷键

- **内置视图直达**：`Ctrl+1` ~ `Ctrl+6`（macOS 为 `⌘1` ~ `⌘6`）分别切换至收件箱、项目、标签、已标注、预测、检查
- **视图循环与历史**：`Alt+Up` / `Alt+Down` 循环切换视图；`Alt+Left` / `Alt+Right` 视图后退/前进（侧边栏获得焦点时也支持 `Up` / `Down` / `Home` / `End`）
- **任务创建与搜索**：`Ctrl+N`（`⌘N`）在当前上下文新建动作；`Ctrl+Shift+N`（`⌘Shift+N`）聚焦收件箱快速入口；`Ctrl+F`（`⌘F`）聚焦搜索栏；`Ctrl+Shift+F`（`⌘Shift+F`）开启跨视图全局搜索
- **任务选择、层级与整理**：`Up` / `Down` 上下选中任务；`Ctrl+Shift+Up` / `Ctrl+Shift+Down`（`⌘Shift+Up/Down`）同级上移/下移任务；`Ctrl+]` / `Ctrl+[`（`⌘]` / `⌘[`）缩进为子任务/升级一层；`Delete` 软删除选中任务
- **面板与筛选切换**：`Ctrl+B`（`⌘B`）显示/隐藏左侧边栏；`Ctrl+I`（`⌘I`）显示/隐藏右侧检查器；`Ctrl+Shift+H`（`⌘Shift+H`）循环切换视图过滤（剩余全部 / 仅可执行 / 仅下一步 / 全部）
- **手动刷新工作区**：`F5` / `Ctrl+R`（macOS 为 `⌘R` / `F5`）

## 常用开发与验证命令

前置环境：Rust（Edition 2024）工具链与平台 C/C++ 链接器（Windows 为 MSVC Build Tools，无需 Node.js 或 WebView2；仓库 `.cargo/config.toml` 已为 Windows MSVC 默认启用 `+crt-static` 静态链接 C 运行库，Release 产物不依赖 `VCRUNTIME140.dll`）。

```powershell
# 启动桌面端应用（默认构建 crates/fovea；dev 依赖已启用 opt-level = 2 确保软渲染满帧）
cargo run

# 运行全工作区测试（包含 fovea-core 领域/SQLite 测试与 fovea-app Offscreen 无头 UI 测试）
cargo test --workspace --locked

# 静态检查（零 warning 门禁）
cargo clippy --workspace --all-targets --locked -- -D warnings

# 构建 Release 轻量单可执行文件（Windows 下静态链接 CRT，零 VC++ 运行库前置）
cargo build --release --locked
```

## 开源许可证与分发合规

本项目采用 [MIT](LICENSE) 许可证开源。界面层以独立依赖库形式使用 `Apache-2.0` 授权的 `cpui` 框架生态（`cpui`、`cpui-render`、`cpui-icons`），数据层使用 `MIT` 授权的 `rusqlite` / `libsqlite3-sys` 与 Public Domain 的 SQLite，全依赖链无任何 `GPL`、`LGPL` 或 `AGPL` 组件。

分发二进制产物（如 GitHub Releases 压缩包或安装包）时，**请务必随可执行文件一并附带仓库根目录下的 `LICENSE` 与 `THIRD_PARTY_NOTICES.md`**（完整收录全部静态链接第三方组件的版权归属、上游 `NOTICE` 与 `Apache-2.0` / `MIT` / `Zlib` / `BSD-3-Clause` / `Unicode-3.0` / `W3C` / `Unlicense` / SQLite Public Domain 许可正文），以满足各开源协议的二进制再分发合规要求。
