# Fovea

Fovea 是一款开源、本地优先、轻量的 GTD 任务管理软件，全栈采用 **纯 Rust（Edition 2024）+ `winit` + `CPUI 0.1.3` + SQLite WAL** 原生无 WebView 架构，当前优先构建 Windows 桌面版（`v0.1`），随后扩展至 macOS 与 iOS。

## 架构分层

仓库采用 Cargo Workspace 的**纯 Rust 三包单向依赖架构**（`fovea` → `fovea-app` → `fovea-core`），零 Node.js、零 WebView2、零跨语言 IPC 序列化：

1. **可执行入口包（`crates/fovea`）**：极薄的桌面二进制入口，配置 Windows Release 子系统并直接启动 `fovea_app::run()`。
2. **界面应用层（`crates/fovea-app`）**：基于 `CPUI 0.1.3`（纯 CPU 软渲染 + 原生 CJK/IME + AccessKit 无障碍）的简体中文三栏桌面壳，包含可拖拽分栏（`Resizable`）、内置视图导航（`收件箱` / `项目` / `标签` / `旗标`）、快速收集输入框、检查器面板、跨平台快捷键映射（`Keymap`）与 `Offscreen` 无头 UI 测试；进程内直接调用 `fovea-core`。
3. **领域与数据核心（`crates/fovea-core`）**：零 UI 依赖的纯 Rust 领域模型与 `rusqlite (bundled)` SQLite WAL 数据层，包含 7 张核心表事务迁移（`PRAGMA user_version`）、UTC 审计时间戳与本地浮动排期时间（仅设日期时推迟默认 `00:00`、截止默认 `23:59`）、属性向下继承、正交状态推导与 WAL 安全的在线备份 API。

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
    ├── fovea-app/                       # CPUI 0.1.3 简体中文三栏桌面界面层
    │   ├── Cargo.toml
    │   └── src/
    │       ├── lib.rs                   # 窗口配置（Options）、旧库自动迁移与 run() 入口
    │       ├── app.rs                   # FoveaApp 主壳、状态同步与 Offscreen 集成测试
    │       ├── inspector.rs             # 右侧分组卡片检查器（任务/项目双向编辑与快捷加期条）
    │       ├── outline.rs               # 项目/文件夹与标签树扁平化、面包屑与同级排序工具
    │       ├── widgets.rs               # 顶栏、窄图标轨、完成圆圈与旗标等自绘组件
    │       ├── theme.rs                 # Light/Dark 配色体系与排期/时长格式化
    │       ├── views.rs                 # F-50 内置视图定义与默认 Keymap
    │       ├── paths.rs                 # 跨平台本地 SQLite 路径（含旧版路径）解析
    │       └── error.rs                 # 应用层统一错误类型
    └── fovea-core/                      # 纯 Rust 领域与 SQLite WAL 存储核心（零 UI 依赖）
        ├── Cargo.toml
        ├── src/
        │   ├── domain/                  # models.rs / state.rs / time.rs / sort_key.rs
        │   └── storage/                 # folders.rs / projects.rs / tasks.rs / tags.rs / migrations.rs
        └── tests/                       # storage_tests.rs / repository_tests.rs
```

## 本地数据库位置

首次启动时会自动创建数据目录并初始化 SQLite WAL 数据库：

- **Windows**：`%APPDATA%\Fovea\fovea.db`
- **macOS**：`~/Library/Application Support/Fovea/fovea.db`
- **Linux**：`$XDG_DATA_HOME/fovea/fovea.db`（未设置时回退至 `~/.local/share/fovea/fovea.db`）

若新路径下尚无 `fovea.db`，启动时会先校验目标目录是否存在孤立的 `-wal` / `-shm` 伴随事务文件（并发场景下会立即复查主库文件以放行另一进程刚发布的正常 WAL 库；若主库确系缺失则停止启动以保护现场，绝不删除残留文件或在其上新建/发布主库）。确认无冲突且同级数据根目录下存在旧版（`app.fovea.desktop/fovea.db`）数据库时，会严格校验路径元数据（绝不吞没权限/I/O 错误），通过 SQLite 在线备份 API 安全重放 `.db-wal` 写入同目录暂存快照并执行启动查询校验与 WAL 检查点，最后通过非覆盖原子硬链接发布至新路径（并发启动不覆盖胜出进程新数据，原旧目录文件完整保留作为安全兜底）。

## v0.1 核心交互能力

- **统一顶部工具栏与窄图标轨**：支持视图前进/后退历史、切换显示已完成/已放弃项、一键新建动作、快速入口（直入收件箱）、跨任务标题/备注的即时 CJK 模糊搜索，以及边栏与检查器显隐切换。
- **收件箱快速入口（`F-01`）与上下文新建**：点击顶栏`快速入口`（或 `Ctrl+Shift+N`）在任意视图下均可直接收集任务至`收件箱`而不打断当前浏览视图；顶栏`+ 新建动作`（`Ctrl+N`）与主舞台默认收集栏继续保持上下文归属（在项目视图归入当前项目、在标签视图自动贴上当前标签、在已标注视图默认标旗），支持原生中文 IME 输入。
- **项目/文件夹与标签层级大纲**：在`项目`和`标签`视图下展开二级目录大纲，支持文件夹/项目/多级标签的增删改、折叠展开、同级上下排序、状态切换与项目旗标继承提示。
- **主舞台流体卡片与分组检查器**：选中任务呈浅蓝卡片展示归属项目、标签、预计时长（如 `30m`）、排期与备注首行预览；点击卡片上的`项目`/`标签`/`备注`自动展开右侧检查器。
- **任务与项目全字段双向检查器**：
  - **任务检查器**：支持顶部白卡标题编辑（空标题自动回退并提示）、三段式状态切换（`活跃 / 完成 / 放弃`）与独立旗标按钮（区分自身旗标与项目继承旗标）、归属项目下拉选择与 `↪` 跳转定位、流式标签胶囊与 `+` 弹出选择器（勾选已有标签或回车新建并贴上）、`推迟`（`00:00`）与 `截止`（`23:59`，逾期红字高亮）日历选择/手动输入与五段式快捷加期条（`今天 | +1 天 | +1 周 | +1 个月 | ✕`）、预计时长快捷预设（`5m | 15m | 30m | 60m | ✕`）及多行备注编辑。
  - **项目检查器**：在`项目`视图选中项目（或通过检查器顶部切换条）可直接编辑项目标题、类型（`顺序 / 并行 / 单项行动列表`）、状态、项目旗标、所属文件夹、项目级推迟/截止日期与备注，修改后下属任务的有效继承状态即时刷新。

## 桌面快捷键

- **内置视图直达**：`Ctrl+1` ~ `Ctrl+4`（macOS 为 `⌘1` ~ `⌘4`）分别切换至收件箱、项目、标签、已标注
- **视图循环与历史**：`Alt+Up` / `Alt+Down` 循环切换视图；`Alt+Left` / `Alt+Right` 视图后退/前进（侧边栏获得焦点时也支持 `Up` / `Down` / `Home` / `End`）
- **任务创建与聚焦**：`Ctrl+N`（`⌘N`）在当前上下文新建动作；`Ctrl+Shift+N`（`⌘Shift+N`）聚焦快速收集栏；`Ctrl+F`（`⌘F`）聚焦搜索栏
- **任务选择与整理**：`Up` / `Down` 上下选中任务；`Ctrl+Shift+Up` / `Ctrl+Shift+Down`（`⌘Shift+Up/Down`）同级上移/下移任务；`Delete` 软删除选中任务
- **面板与筛选切换**：`Ctrl+B`（`⌘B`）显示/隐藏左侧边栏；`Ctrl+I`（`⌘I`）显示/隐藏右侧检查器；`Ctrl+Shift+H`（`⌘Shift+H`）显示/隐藏已完成与已放弃项
- **手动刷新计数**：`F5` / `Ctrl+R`（macOS 为 `⌘R` / `F5`）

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
