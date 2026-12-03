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
├── Cargo.toml                           # Cargo Workspace 根配置与软渲染优化 Profile
├── Cargo.lock                           # 桌面二进制锁文件
├── 开源 GTD 任务管理软件 需求文档.md      # 产品与技术架构需求规格
└── crates/
    ├── fovea/                           # 极薄可执行入口（fovea / fovea.exe）
    │   ├── Cargo.toml
    │   └── src/main.rs
    ├── fovea-app/                       # CPUI 0.1.3 简体中文三栏桌面界面层
    │   ├── Cargo.toml
    │   └── src/
    │       ├── lib.rs                   # 窗口配置（Options）与 run() 入口
    │       ├── app.rs                   # FoveaApp 三栏布局与 Offscreen 无头测试
    │       ├── views.rs                 # F-50 内置视图定义与默认 Keymap
    │       ├── paths.rs                 # 跨平台本地 SQLite 路径解析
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

## 常用开发与验证命令

前置环境：Rust（Edition 2024）工具链与平台 C/C++ 链接器（Windows 为 MSVC Build Tools，无需 Node.js 或 WebView2）。

```powershell
# 启动桌面端应用（默认构建 crates/fovea；dev 依赖已启用 opt-level = 2 确保软渲染满帧）
cargo run

# 运行全工作区测试（包含 fovea-core 领域/SQLite 测试与 fovea-app Offscreen 无头 UI 测试）
cargo test --workspace

# 静态检查（零 warning 门禁）
cargo clippy --workspace --all-targets -- -D warnings

# 构建 Release 轻量单可执行文件
cargo build --release
```

## 开源许可证

本项目采用 [MIT](https://opensource.org/licenses/MIT) 许可证开源。界面层仅以独立依赖库形式使用 `Apache-2.0` 授权的 `cpui` 框架生态，无任何 `GPL` 依赖或外部 GPL 业务源码。
