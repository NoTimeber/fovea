# Fovea

Fovea 是一款开源、本地优先、轻量的 GTD 任务管理软件，当前优先构建 Windows 桌面版（`v0.1`），随后扩展至 macOS 与 iOS。

## 架构分层

项目遵循**四层单向依赖架构**（上层只依赖下层），通过 Cargo Workspace 将纯 Rust 核心库与 Tauri 桌面外壳物理拆分：

1. **界面层（`src/`，Vue 3 + TypeScript + Vite）**：负责三栏桌面界面展示与键盘交互；关闭主窗口退驻托盘时随 WebView2 一同销毁，再次打开时按需重建。
2. **外壳与命令层（`src-tauri/`，Tauri 2）**：薄桥 IPC 命令转发、SQLite 启动托管、单实例锁、系统托盘常驻与主窗口销毁/重建生命周期。
3. **领域层（`crates/fovea-core/src/domain/`，纯 Rust）**：零 Tauri 依赖，涵盖 7 实体模型、UTC 审计时间戳与本地浮动排期时间（推迟默认 `00:00`、截止默认 `23:59`）、属性向下继承与正交任务状态类型。
4. **数据层（`crates/fovea-core/src/storage/`，纯 Rust + SQLite）**：本地单文件 SQLite（启用 WAL 模式与外键约束）、`PRAGMA user_version` 事务迁移、7 张核心表及 WAL 安全的在线备份 API。

## 目录结构

```text
.
├── Cargo.toml                         # Cargo Workspace 根配置
├── package.json                       # 前端与 Tauri CLI 脚本配置
├── vite.config.ts                     # Vite 配置（固定端口 1420，输出 dist/）
├── src/                               # Vue 3 + TypeScript 三栏桌面界面
│   ├── api/client.ts                  # Tauri IPC 调用与浏览器降级封装
│   ├── types/fovea.ts                 # 前后端对齐的数据契约与内置视图元数据
│   └── components/                    # AppSidebar / TaskStage / TaskInspector
├── src-tauri/                         # Tauri 2 桌面外壳（托盘、单实例、IPC 命令）
│   ├── tauri.conf.json
│   ├── capabilities/default.json
│   ├── icons/
│   └── src/                           # lib.rs / commands.rs / state.rs / tray.rs / window.rs
└── crates/fovea-core/                 # 纯 Rust 领域与 SQLite 数据核心（零 Tauri 依赖）
    ├── src/domain/                    # models.rs / state.rs / time.rs
    ├── src/storage/                   # mod.rs / migrations.rs / 0001_initial_schema.sql
    └── tests/storage_tests.rs         # SQLite WAL、软删除、计数与在线备份测试
```

## 常用开发与验证命令

前置环境：Windows 10/11（自带 WebView2）、Visual Studio C++ Build Tools、Rust 工具链、Node.js 与 `pnpm`。

```powershell
# 1. 安装前端与 Tauri CLI 依赖
pnpm install

# 2. 启动桌面端开发模式（Vite 1420 + Tauri 2 窗口）
pnpm tauri dev

# 3. 仅启动前端浏览器预览（自动降级为本地 Mock）
pnpm dev

# 4. 前端类型检查与生产构建（产出 dist/）
pnpm typecheck
pnpm build

# 5. 运行 Rust 全工作区测试与构建
cargo test --workspace
cargo build --workspace
```

## 许可证

[MIT](https://opensource.org/licenses/MIT)
