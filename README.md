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
    │       ├── app.rs                   # FoveaApp 三栏布局与 Offscreen 无头测试
    │       ├── views.rs                 # F-50 内置视图定义与默认 Keymap
    │       ├── paths.rs                 # 跨平台本地 SQLite 路径（含旧版路径）解析
    │       └── error.rs                 # 应用层统一错误类型
    └── fovea-core/                      # 纯 Rust 领域与 SQLite WAL 存储核心（零 UI 依赖）
        ├── Cargo.toml
        ├── src/
        │   ├── domain/                  # models.rs / state.rs / time.rs
        │   └── storage/                 # mod.rs / migrations.rs / 0001_initial_schema.sql
        └── tests/storage_tests.rs       # SQLite WAL、软删除、计数与在线备份测试
```

## 本地数据库位置

首次启动时会自动创建数据目录并初始化 SQLite WAL 数据库：

- **Windows**：`%APPDATA%\Fovea\fovea.db`
- **macOS**：`~/Library/Application Support/Fovea/fovea.db`
- **Linux**：`$XDG_DATA_HOME/fovea/fovea.db`（未设置时回退至 `~/.local/share/fovea/fovea.db`）

若新路径下尚无 `fovea.db`，启动时会先校验目标目录是否存在孤立的 `-wal` / `-shm` 伴随事务文件（并发场景下会立即复查主库文件以放行另一进程刚发布的正常 WAL 库；若主库确系缺失则停止启动以保护现场，绝不删除残留文件或在其上新建/发布主库）。确认无冲突且同级数据根目录下存在旧版（`app.fovea.desktop/fovea.db`）数据库时，会严格校验路径元数据（绝不吞没权限/I/O 错误），通过 SQLite 在线备份 API 安全重放 `.db-wal` 写入同目录暂存快照并执行启动查询校验与 WAL 检查点，最后通过非覆盖原子硬链接发布至新路径（并发启动不覆盖胜出进程新数据，原旧目录文件完整保留作为安全兜底）。

## 桌面快捷键

- **内置视图直达**：`Ctrl+1` ~ `Ctrl+4`（macOS 为 `⌘1` ~ `⌘4`）分别切换至收件箱、项目、标签、旗标
- **视图循环切换**：`Alt+Up` / `Alt+Down`（或在侧边栏项获得焦点时使用 `Up` / `Down` / `Home` / `End`）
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
