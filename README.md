# ewe (`/juː/`) — Your Personal Shell

基于 `longbridge/nsh 0.9.0`、参考 `herdr-app` 架构打造的跨端（macOS / Windows / Web）个人壳层与 Mod 宿主，支持通过可插拔 `ewe-bridges` 对接 `sheepcote` 等后端系统。

## Workspace 架构（3 核心 Crate + 薄双端适配）

1. **`crates/ewe-core`（业务领域核心 + 宿主能力总线）**
   - `host.rs`：去中心化 `HostModule` 与唯一 `HostRegistry`（Desktop 与 Web 共享同一套 `v1.*` 分发总线，零重复路由）。
   - `bridge.rs`：后端无关的 `Bridge` trait、`DomainEvent`、`TerminalStatus`、`AgentTurnState` 与 `TurnControlDecision`。
   - `snapshot.rs` & `copy_store.rs`：**`LiveSnapshotStore`** 按需脏检测与 **`COPY_SEQ`** 副本存储隔离（`store-<hash>.json` + `CopyCommandRouter`）。
   - `project.rs` / `bot.rs` / `terminal.rs` / `agent.rs`：核心业务域（Projects、`@tag` Bots、终端会话、Agent 对话与权限审批状态机）。
2. **`crates/ewe-shell`（跨端统一 UI 壳层，Desktop & Web 复用）**
   - `paths.rs`：遵循 XDG Base Directory 规范的目录体系（`$XDG_CONFIG_HOME/ewe`、`$XDG_DATA_HOME/ewe`、`$XDG_STATE_HOME/ewe`、`$XDG_CACHE_HOME/ewe`）与默认配置种子初始化。
   - `layout.rs` / `theme.rs` / `keys.rs`：声明式布局树（`PaneFrame`、XDG state 调和、`options/set`、`last_good` 回滚）、Claude 风格 `light` / `night` 双主题与 23 个语义 Token 自动推导、统一 `keys.json` 快捷键绑定。
   - `mods/`：`installed.json` 指纹同步、`frame/` 强制重建、`ModInstancePool` 保活池、跨端 Mod 编译与权限审计（默认 `bundler` 输出 JS bundle，桌面端可选 `nshpkg` 签包）。
   - `engine.rs` & `module.rs`：`ShellEngine` 与 `ShellModule`（将全部 UI 壳层能力注册到 `HostRegistry`）。
3. **`crates/ewe-bridges`（可插拔外部系统桥接层）**
   - `feature = "sheepcote"`：`sheepcote` OpenRPC（Channel 0 + 15s 心跳）与 `Ch >= 1` 帧化二进制流桥接，实现 `ewe_core::bridge::Bridge` 与 `SheepcoteModule`。
   - 未来可按需平级新增 `herdr` 等其他桥接，核心层与 UI 壳层零改动。
4. **根包 `ewe`（薄组装层 + 双端适配）**
   - `src/bootstrap.rs`：统一装配 `ewe-core`、`ewe-shell`、`ewe-bridges` 与 `HostRegistry`。
   - `src/desktop/`（`feature = "desktop"`）：NSH 原生布局渲染、macOS/Windows 槽位与 `HostChannel <-> HostRegistry` 桥接。
   - `src/web/`（`feature = "web"`）：Axum HTTP/WS 协议适配（控制面委派 `HostRegistry`）+ 编译期内嵌 `assets/web/`（支持 `--web-dir` 覆盖热调试）。
   - `defaults/mods/*`（含 `chatbox`、`workspace`、`sidebar`、`tabbar`、`statusbar`、`inspector`）与 `defaults/frame/*`（`palette`、`settings`）。

## 快速使用

```bash
# 1. 运行核心与壳层单元测试
cargo test -p ewe-core -p ewe-shell

# 2. 启动桌面宿主（可选同时开启 Web 服务与 Sheepcote 桥接）
cargo run -- --hub-url ws://127.0.0.1:9000 --web-addr 0.0.0.0:8080

# 3. 以纯 Web 服务模式运行（无头服务器推荐：使用内嵌 assets/web 资源）
cargo run --no-default-features --features web,bridge-sheepcote -- web --addr 0.0.0.0:8080
```
