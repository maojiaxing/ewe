# ewe × Sheepcote 集成架构设计

> 对应后端总架构设计：`../sheepcote/docs/designs/cloud_worker_ewe_architecture_design.md`

> **新执行协议（定稿，分阶段验证）**：受管 Agent 的协议、两仓分工与联调门槛以 [Turn Execution v1](sheepcote_turn_execution_v1.md) 为准，调度语义见 [TurnScheduler](turn_scheduler_design.md)。以下现状与历史 RPC 不能用作新接口契约。

## 当前实现：Supervisor + Embedded Detached Worker（Sheepcote `e8af789`）

**下方第 1–7 节为历史设计，不再作为启动、安装或配置说明。** 参考[上游 Supervisor 设计](https://github.com/maojiaxing/sheepcote/blob/e8af7898f9f4c1cb22f90f27532886a840577266/crates/sheepcote-supervisor/README.md)与 [ewe 自进化总设计 P0](rsi_design.md#p0独立后台与可靠重接)。

- 连接模式解析：支持 `--connection-mode auto|managed|embedded`（环境变量 `EWE_CONNECTION_MODE`，默认 `auto`），不区分 Desktop/Web 特殊路径；`--dev-defaults` 不连本地 Worker。
  - `managed_external`（Mode A）：检测到外部 `StandardPaths` 实例或显式 `managed` 时，沿用 `SupervisorClient.service_status(Worker)`；首次发现管理端点不存在且非系统托管、无旧数据时才允许执行用户级 `sheepcote supervisor start`。
  - `embedded_local`（Mode B + detached 守护进程）：未检测到外部实例或显式 `embedded` 时，由 `EmbeddedSupervisor` 在 `$XDG_RUNTIME_DIR/ewe`（回退 `<state_dir>/run`）按需拉起 detached `ewe _run-worker`（状态目录复用 `<state_dir>/sheepcote`，`machine_id` 持久化为 `m_<ulid>`，配置读取 `<config_dir>/worker.toml` 并为缺失项填充默认 Shell 白名单与工作区根目录），并在首次开终端时由 `EmbeddedHolderEnsurer` 按需拉起 detached `ewe _run-holder`；首版不挂载 `remote_dialer`。
- 业务面：两种模式均通过对应 `runtime_dir` 的 `WorkerRpc`（`LocalIpc`）完成 Framed 握手，核对 `system.status` 的 `role=worker`、`managed=true`、`ready=true` 和 `generation`。`ConnectionSnapshot` 上报 `connection_mode`、`worker_version` 与 `worker_update_available`；嵌入式 Worker 版本与宿主不一致时只提示，由用户确认是否更新。Cloud 客户端仅使用 `<state_dir>/sheepcote/client_token.json`。
- 生命周期：ewe 退出只关闭客户端连接，不停止独立 Worker / Holder；重启后 `EmbeddedSupervisor` 优先 `adopt` 原进程（保持 PID、PTY 与会话不中断）。断线重连不隐式重启服务或重发有副作用请求；显式停机通过校验后的 OS 优雅信号关闭。
- 首次迁移：先完成或取消在途任务，等待旧 PTY 退出，停止旧节点；备份原 Worker 数据、配置及凭据。在 Sheepcote 统一配置中核对 `[worker].state_dir`（使用绝对路径）、`allowed_exec_prefixes`、`machine_allowed_roots` 和节点身份。不要把 UI 状态目录当作 IPC 目录。若旧位置仍有 `worker_sessions.redb`、`node_token.json` 或 `worker.toml`，ewe 不执行隐式冷启动。请手动运行 `sheepcote supervisor start`，使用 `sheepcote supervisor status`、`sheepcote worker status` 并核对历史会话后再使用。系统托管时由 OS 启动。不要启动新旧两套 Worker。

### Linux 真实进程回归（历史示例）

以下命令对应 `6d447de:tests/worker_lifecycle.rs` 中默认忽略的 `supervisor_lifecycle`，使用两个真实二进制和临时 HOME 测试服务启停。当前工作树没有该测试目标；[本机受管回归](turn_scheduler_design.md#81-版本配对与本轮证据) 不替代 Supervisor 验证。

```bash
cargo build --manifest-path ../sheepcote/Cargo.toml --locked -p sheepcote --bins
SHEEPCOTE_TEST_BIN_DIR="$PWD/../sheepcote/target/debug" \
  cargo test --locked -p ewe --test worker_lifecycle -- --include-ignored
```

---

**以下为迁移前的架构记录。**

## 1. 集成目标与边界

`ewe` 作为个人工作台壳层（Desktop / Web），通过 `ewe-bridges` 屏蔽本地与云端差异，对 `ewe-core`、`ewe-shell` 与所有 Mod 保持**单一 `Bridge` trait 与统一 `HostRegistry`**：

- **离线 / 单机默认开箱即用**：不配置 `--cloud-url` 时，由 `ewe` 自动拉起并附着本机独立的 `ewe --internal-worker` 守护进程（`sheepcote-runtime` `feature = "worker"`），经本机 `LocalIpc`（Unix Domain Socket / Windows Named Pipe）通信；零外部服务、零 `redb`、零网络监听端口，开箱使用本机终端（独立 detached `holder` 保活）、文件/命令与本机自动扫描出的 ACP Agent。
- **误关窗口不中断任务（核心保活边界）**：`WorkerRuntime` 与 `ewe` UI 进程解耦独立运行。误关闭或重启 `ewe` 桌面窗口时：
  - 本机终端 PTY 存活于 `ewe --internal-holder`；
  - 正在运行的 ACP Agent Turn、`machine.exec` 命令与 Cloud 反向隧道存活于 `ewe --internal-worker`；
  - 重开 `ewe` 后自动附着现有 `LocalIpc`，恢复终端与会话列表，并通过 `agent.turn_attach { after_seq }` 断点续传输出与未决审批。
- **在线 / Cloud 无缝升级**：配置 `--cloud-url` 并完成认证后，本机独立 Worker 通过反向隧道向 Cloud 注册为受管设备（离线期间已开的终端与 Agent 会话自动被 Cloud Adopt 纳管），`ewe-bridges` 控制面切向 Cloud，获得多机视图、跨端 Session 接管、能力选择器任务分发与全局 Store/Inbox。
- **断网自动降级**：Cloud 中断时，本机 `machine_id` 的请求与事件回退到本地 `LocalIpc` Worker，本机终端与本地 Agent 不中断；网络恢复后后台自动指数退避重连，并按游标对账切回。

### 总体进程与通信拓扑

```text
┌─────────────────── ewe (Desktop / Web UI 进程，可随时关闭/重启/多开) ───────────────────┐
│  ewe-core (Projects / Bots / Agents / Terminals / LiveSnapshotStore / HostRegistry)    │
│  ewe-shell (Layout / Theme / Mods)                                                     │
│  ewe-bridges (Sheepcote 双模路由：LocalOnly ↔ CloudConnecting ↔ CloudConnected ↔       │
│               CloudDegraded，向 ewe-core 暴露统一 Bridge + BridgeStream)                │
└──────────────────────────┬─────────────────────────────────────┬───────────────────────┘
                           │ LocalIpc (sheepcote.sock / Pipe)    │ WSS /v1/websocket
                           │ Plain system.hello -> Framed升级    │ (role = member)
                           ▼                                     ▼
┌─────────── ewe --internal-worker (独立 detached 进程) ────────┐   ┌────────────────────┐
│  worker.lock 排他锁（兼容外部 systemd/launchd 托管的 core）    │   │  Sheepcote Cloud   │
│  WorkerRuntime (无 redb，无入站网络监听)                       │   │  - Auth / MultiUser│
│   ├─ AgentDiscovery + HarnessManager (ACP Agent 进程池与日志)  │   │  - Adopt / Relay   │
│   ├─ FilesystemService / machine.exec + WorkerLocalSandbox     ├──▶│  - Selector / Inbox│
│   ├─ LocalEventRing (events.subscribe / events.poll)           │WSS│  - Store / EventBus│
│   └─ CloudUplink (反向隧道 /v1/tunnel/{machine_id}, role=node) │   └────────────────────┘
└──────────────────────────┬────────────────────────────────────┘
                           │ LocalIpc (holder.sock / Pipe)
                           ▼
┌─────────── ewe --internal-holder (独立 detached PTY 进程) ─────┐
│  holder.lock + portable-pty + 环形输出缓冲（worker 升级亦不丢）  │
└───────────────────────────────────────────────────────────────┘
```

---

## 2. Cargo 依赖与构建配置

直接引用 `sheepcote` 的 `worker` feature crate（暂不另建独立 `sheepcote-worker` 包），避免引入 `redb` / `sheepcote-storage` 及 `axum` / `russh` 服务端：

```toml
# crates/ewe-bridges/Cargo.toml
[features]
default = ["sheepcote"]
sheepcote = [
    "dep:sheepcote-proto",
    "dep:sheepcote-core",
    "dep:sheepcote-runtime",
    "dep:sheepcote-transport",
]

[dependencies]
sheepcote-proto = { git = "https://github.com/maojiaxing/sheepcote.git", branch = "main", default-features = false, optional = true }
sheepcote-core = { git = "https://github.com/maojiaxing/sheepcote.git", branch = "main", optional = true }
sheepcote-runtime = { git = "https://github.com/maojiaxing/sheepcote.git", branch = "main", default-features = false, features = ["worker"], optional = true }
sheepcote-transport = { git = "https://github.com/maojiaxing/sheepcote.git", branch = "main", default-features = false, features = ["websocket-client"], optional = true }
```

根包 `Cargo.toml`（在 `bridge-sheepcote` feature 下）：
- 额外引入 `sheepcote-holder`、`sheepcote-runtime`（`worker`）、`sheepcote-transport`（`websocket-client`），供 `ewe --internal-holder` 与 `ewe --internal-worker` 两个隐藏快速路径使用（**零额外二进制分发**）。
- **显式声明跨依赖特性（禁止依赖传递特性碰巧生效）**：
  - `tracing = { version = "0.1", features = ["log"] }`：保证即使关闭 `web`（不引入 `axum`），`sheepcote` 的 `tracing` 日志仍统一汇入 `ewe` 的 `env_logger`。
  - `tokio` 显式开启 `"signal"` feature（供 `--internal-holder` / `--internal-worker` 优雅响应信号）。
- 同步配置 `libghostty-vt-sys` 的 dev 优化 profile（`libghostty-vt` 底层使用 Zig 编译，Debug 模式突发终端输出慢约 100 倍）：
  ```toml
  [profile.dev.package.libghostty-vt-sys]
  opt-level = 3
  debug = false
  ```
- **默认启用**：`desktop` 与 `web` feature 均默认依赖 `bridge-sheepcote`，因此无论完整构建还是 `--no-default-features --features web` 纯 Web 构建均开箱携带独立 Sheepcote Worker 桥接。

---

## 3. 入口、独立 Worker 进程与生命周期（`src/main.rs` & `src/bootstrap.rs`）

### 3.1 两个隐藏快速路径（零额外二进制）
在 `src/main.rs` 最前面（初始化 `env_logger`、NSH/GUI/Web 之前）拦截两个内部守护入口：

1. **PTY 保活进程 `ewe --internal-holder --state-dir <path>`**：
   - 直接运行 `sheepcote_holder::run_holder_daemon(&state_dir, ring_capacity, shutdown_rx)` 并退出（Unix 同时监听 `SIGINT` 与 `SIGTERM`）。
   - `WorkerRuntime::new(...)` 传入 `custom_holder_spawner`，以 detached（Unix `setsid` / Windows `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`）方式拉起 `current_exe() --internal-holder --state-dir <dir>`。
2. **独立 Worker 进程 `ewe --internal-worker --state-dir <path> [--config <path>]`**：
   - 获取 `<runtime_dir>/worker.lock` 非阻塞排他文件锁（已有实例运行时立即退出码 `0` 或返回已有实例状态，杜绝同目录双 Worker 互踢 `holder.sock` 与 Cloud `machine_id` 顶号）。
   - 在 Tokio 运行时内构造 `WorkerRuntime::new(...)`，依次执行：
     1. `worker.terminals.reconcile_existing_holder().await` 接回存活 PTY；
     2. `worker.harness.spawn_background_discovery()` 异步扫描本机 ACP Agent；
     3. 启动 `sheepcote_transport::serve_local_ipc(&sheepcote_dir, worker.clone(), worker.clone(), shutdown_rx)` 监听本机 `LocalIpc`；
     4. 若存在有效设备凭据（`node_token.json`），自动调用 `worker.connect_cloud(dialer)` 建立反向隧道；
     5. 绑定 `ConfigReloader` 支持通过 `system.reload` 热更新沙箱配置与动态重连/断开 Cloud 上行。
   - **兼容器外托管**：若用户已通过 `systemd --user` / `launchd` 独立运行 `sheepcote core --state-dir <dir>`，`ewe` 只需复用相同 `state_dir`（或传 `--worker-state-dir <dir>`），即可通过标准 `LocalIpc` 直接附着，无需拉起内部 Worker。

### 3.2 持久化目录布局、设备 ID 与 CLI 参数
所有 Sheepcote 本机运行态统一收拢到 `paths.state_dir.join("sheepcote")` 下：
- `<state_dir>/sheepcote/machine_id`：首次启动生成并持久化全局唯一 ID（`m_<ulid>`），离线与上云全程复用同一 ID（绝不硬编码 `"local"`），UI 仅展示为“本机（设备名）”。
- `<state_dir>/sheepcote/node_token.json`：Worker 反向隧道凭据（`cloud_url`、`machine_id`、`principal_id`、`bearer_token`、`cloud_tls_fingerprint`）。
- `<state_dir>/sheepcote/client_token.json`：`ewe` UI 面向 Cloud `/v1/websocket` 的用户客户端凭据（详见 §6.2 角色隔离说明）。
- `<runtime_dir>/worker.lock`、`holder.lock`、`sheepcote.sock`、`holder.sock`：单机运行锁与本地 IPC 端点。
- **CLI 参数**：
  - 新增 `--cloud-url`（保留 `--hub-url` 兼容别名）；
  - 新增 `--worker-state-dir`（可选，覆盖默认 `<state_dir>/sheepcote`，便于附着外部 `sheepcote core`）；
  - 新增 `--quit-worker`（可选维护子命令/标志：优雅停止当前 `state_dir` 下的后台独立 Worker）。

### 3.3 单一 Tokio Runtime 与两阶段启动（消除无 Reactor Panic）
`WorkerRuntime::new` 内部多个服务会调用 `tokio::spawn`，必须在 Tokio 上下文中执行；即使 `ewe` 主进程改为客户端附着独立 Worker，统一 Runtime 也能避免桌面端与 Web 端重复构建 Runtime：

1. **统一创建 Runtime（`src/main.rs`）**：在跳过内部守护快速路径后，创建唯一 `tokio::runtime::Runtime` 并进入上下文（`let _enter = rt.enter()`），将 `rt.handle().clone()` 传入 `AppContext::init`、`desktop::run` 与 `web::serve`。
2. **同步装配阶段（`AppContext::init`）**：
   - 读取/生成 `<state_dir>/sheepcote/machine_id`；
   - 构造轻量的 `Arc<Sheepcote>` 桥接路由客户端（**不**在同步期阻塞建连，也**不**在主进程内构造 `WorkerRuntime`）；
   - 注册 `SheepcoteModule` 到 `HostRegistry`。
3. **异步连接与对账阶段（`spawn_bridge_projector`）**：
   - 连接本机独立 Worker：先尝试 `LocalIpcStream::connect(&sheepcote_dir, LocalEndpointKind::Rpc)`；若未运行，则 detached 拉起 `current_exe() --internal-worker --state-dir <sheepcote_dir>` 并按 `50ms -> 200ms`（上限 `5s`）轮询重连；
   - 发送 Plain NDJSON `system.hello { framed: true, ... }`，无损升级为 `FramedStreamTransport` 并调用 `spawn_framed_session`；
   - 校验版本兼容性（§3.4），订阅本地事件流并拉取初始快照（`terminal.list`、`agent.session_list`、`agent.profile_list`），对仍在运行的本机 Agent Turn 自动重新 `agent.turn_attach`；
   - 若配置了 `--cloud-url` 且存在有效凭据，按 §4.3 协调流程切入 Cloud。

### 3.4 独立 Worker 的版本升级、退出与审批边界
1. **Stale Worker（升级后后台残留旧版 Worker）**：
   - 在 `system.hello` 响应中核对 `server_version`（或二进制指纹）；
   - 版本不一致且 `active_terminals_unmanaged` 为 0、活跃 Agent Turn 与 `exec` 为 0 时，通过 `LocalIpc` 触发优雅重启并拉起新版 Worker（`holder` 里的 PTY 会被新版无缝接回）；
   - 若有正在运行的 Agent Turn 或 `exec`，保留旧 Worker 正常服务并在 UI 提示“有任务运行中，完成后可重启本地 Worker”。
2. **“关闭窗口” vs “完全退出”与空闲回收**：
   - 默认关闭桌面窗口仅退出 UI 进程，Worker 与 `holder` 继续后台保活（若有活跃 Agent Turn，关闭前可提示“Agent 仍在后台运行”）；
   - 菜单/托盘与 CLI 提供“完全退出（停止本地 Worker）”；
   - 可选保守空闲回收策略：**仅当**未连接 Cloud、无活跃 PTY、无活跃 Agent Turn、且 0 个 `LocalIpc` 客户端连接持续超过阈值（如 10 分钟）时，Worker 自动退出；连接 Cloud 或有任意活跃任务时常驻。
3. **无 UI 时的 Agent 权限审批超时**：
   - `HarnessManager` 默认 `agent_detach_grace_s = 0`（断连永不取消 Turn），但 `DEFAULT_PERMISSION_TIMEOUT_MS = 120_000`（2 分钟超时自动拒绝）；
   - 在线模式下，用户可在手机/Web 端直接接管审批；离线模式下，重开 `ewe` 在超时前 `agent.turn_attach` 会自动重推 `PermissionRequested`；后续可结合 OS 系统通知提醒用户回到 `ewe` 审批。

---

## 4. `ewe-bridges` 改造（`crates/ewe-bridges/src/sheepcote/`）

### 4.1 协议复用与传输层实现
1. **复用 `sheepcote-proto`**：移除漂移的手写类型，直接使用 `sheepcote_proto::frame::Frame` 与 `sheepcote_proto::methods::*`，仅保留薄的 `EventEnvelope -> DomainEvent` 与 `AgentTurnStreamEnvelope -> AgentStreamEvent` 投影函数。
2. **两类真实传输层（`transport.rs`）**：
   - **`LocalIpcFramedClient`**：连接本机 `LocalIpcStream`，完成 Plain NDJSON `system.hello { framed: true }` 升级并封装为 `FramedStreamTransport`（含自动拉起 `ewe --internal-worker` 的 `ensure_worker_connected`）；
   - **`WebSocketClientTransport`**：复用 `sheepcote_transport::http::client::connect_ws_direct` 连接 Cloud `/v1/websocket`，配合 TLS 指纹固定（首次 TOFU 记录、后续严格校验）与 15s `system.ping` 保活。

### 4.2 会话绑定的流句柄（`BridgeStream`）
现有 `Bridge::attach_stream(channel: u32)` 与 `send_turn_decision(channel: u32, ...)` 存在两个根本缺陷：① `local_session` 与 `cloud_session` 各自独立从 `1` 分配 channel 号，切模期间裸 `u32` 会路由到错误会话；② 缺少 PTY 双向字节输入与 `FrameKind::Resize` 支持。

因此将 `Bridge` 的流接口升级为**会话绑定的不透明流句柄**：
- 新增 `Bridge::open_stream(&self, method: &str, params: Value) -> BoxFuture<'_, Result<BridgeStream>>`：在同一个 `SessionHandle` 上原子执行 RPC（如 `terminal.attach`、`agent.turn_attach`、`machine.exec_stream`）并绑定 `register_channel(ch)`，彻底消除跨会话 channel 碰撞与早到帧竞争。
- `BridgeStream` 提供：`channel_id()`、`send_data(Vec<u8>)`、`send_resize(u16, u16)`、`send_turn_decision(TurnControlDecision)`、`recv()`、`close()`。
- `Bridge::endpoint(&self)` 改为返回 `String`（或新增 `connection_state(&self) -> ConnectionState`），避免 `RwLock<String>` 无法动态返回 `&str`。

### 4.3 双模路由、双连接协调与双游标状态机

```text
  LocalOnly ──(配置 --cloud-url 且有有效凭据)──▶ CloudConnecting ──(本机隧道就绪 + 对账完成)──▶ CloudConnected
      ▲                                                │                                            │  ▲
      │ (用户主动登出)                            (失败)│                                      (断网)│  │ (重连 + 本机上线 + poll对账)
      └────────────────────────────────────────────────┴────────────────────────────────────────────▼  │
                                                                                              CloudDegraded
                                                                                           (本机回退 LocalIpc)
```

| 状态 | 控制面 RPC / 新建流路由 | 事件流来源与游标（防重放与防漏） |
|---|---|---|
| **`LocalOnly`** | 本机 `machine_id`（或省略 `machine`）→ 本地 `LocalIpc` Worker；非本机请求返回离线错误 | 仅消费本地 `LocalEventRing`，每帧推进 `local_cursor` |
| **`CloudConnecting`** | 过渡态：仍按 `LocalOnly` 服务本机，同时触发独立 Worker 建反向隧道并连 Cloud WS，等待本机 `machine.register_tunnel` 完成（监听 `MachineConnectionChanged { machine_id == self.machine_id, online: true }`） | 暂不切换事件源，避免隧道未就绪时出现本机误报离线窗口 |
| **`CloudConnected`** | 统一走 Cloud 客户端（本机请求经 Cloud 路由回本机 Worker，保证全局审计与多端一致） | **仅消费 Cloud 事件流，暂停本地事件投影**；每帧推进 `cloud_cursor` |
| **`CloudDegraded`** | 本机 `machine_id` 自动回退到本地 `LocalIpc` Worker；远端机器明确返回云端离线错误 | 切回本地事件流（推进 `local_cursor`）；后台以带抖动指数退避（`1s -> 2s -> 5s -> 15s -> 30s`）自动重连 Cloud，恢复时用 `cloud_cursor` 调 `events.poll` 对账，遇 `ResyncRequired` 触发一次全量快照拉取后再切回 `CloudConnected` |

**在途流切换策略**：
- `LocalOnly -> CloudConnected`：已绑定的本地流可平滑保持运行至结束，或对 Agent Turn 按 `after_seq` 在 Cloud 侧无缝接管；
- `CloudConnected -> CloudDegraded`：本机终端通过 `LocalIpc` 重新 `terminal.attach`（依托 `holder` 环形缓冲无损续接），远端终端在 UI 标记“云端离线/只读”直至恢复。
- **离线手动直连远端 Worker（`HashMap<MachineId, Client>`）**：明确延后至 Stage 4 之后，避免 MVP 阶段提前引入 `russh` 与多套直连凭据管理。

---

## 5. `ewe-core` 宿主接口、业务域闭环与事件投影

### 5.1 宿主方法（`crates/ewe-core/src/host.rs`）
- 保留通用桥接原语 `v1.cloud.{rpc,stream.send,events.poll}` 与兼容别名 `v1.hub.*`，**但仅向受信任的内置 `frame/*` 授权**；普通业务 Mod 通过领域方法调用，避免任意 Mod 借 `v1.cloud.rpc` 绕过权限直接调用 `machine.exec` / `filesystem.write`。
- 补充只读状态查询方法（或经 `LiveSnapshotStore` 主题暴露）：`v1.connection.get`、`v1.agent.profiles.list`、`v1.terminal.{run,kill,list}`。

### 5.2 Agent 对话主链路对齐（`crates/ewe-core/src/agent/`）

> 取消后在原会话续发、队列所有权、Busy 处理与重连核对的目标行为见[TurnScheduler 运行时设计](turn_scheduler_design.md)。取消 RPC 返回不代表 Worker 已释放会话锁。

解决当前 `v1.agent.send` 直接发送非标准参数导致 `InvalidParams` 且无流式输出的问题：
1. **会话模型扩展**：在 `Conversation` 增加 `backend_session_id: Option<String>`、`machine_id: Option<String>`、`profile_id: Option<String>`；离线模式下由 `ewe-core` 将对话历史轻量持久化到 `paths.data_dir/conversations/`（因 Worker 不含 `redb`）。
2. **映射规则**：
   - `Conversation` 与 `AgentSessionRecord` 按 `(machine_id, profile_id, cwd)` 1:1 映射；切换 `profile_id` 或切换 `Project` 导致 `cwd` 变化时自动调用 `agent.session_open` 创建新后端会话；
   - `permission_mode`: `"manual"` → `ApprovalMode::Hybrid`（或 `Interactive`），`"auto"` → `ApprovalMode::Policy`；默认 `AgentAccessLevel::Workspace`。
3. **标准发送流水线**：
   - 若本机无任何 `available && auth_status == Ready` 的 ACP Agent Profile，不发起无效 RPC，向前端返回明确引导状态（区别于无 `bridge-sheepcote` 时的纯预览模式）；
   - 按序执行 `agent.session_open`（如尚未绑定）→ 将 `Project.instructions`、`Bot.system_prompt` 与用户输入装配为 `Vec<AgentPromptBlock>` 调用 `agent.turn_start` → 立即通过 `open_stream("agent.turn_attach", { session_id, turn_id })` 挂载流并记录 `BridgeStream`；
   - 后台流消费任务持续解析 `AgentTurnStreamEnvelope`：`TextDelta` → `append_assistant_delta`、`ToolCall` → `append_tool_step`、`PermissionRequested` → 写入 `pending_permissions` 供 `v1.agent.approve` 经绑定流回发 `PermissionResponse`、`TurnCompleted` → 更新最终状态与用量统计。

### 5.3 领域事件与 UI 快照投影（`crates/ewe-core/src/bridge.rs` & `snapshot.rs`）
- `DomainEvent` 补充：
  - `ConnectionStateChanged { mode: BridgeMode, cloud_url: Option<String> }`
  - `AgentProfilesChanged { machine_id: String, profiles: Value }`
  - `TerminalExited { machine_id: String, terminal_id: String, exit_code: Option<i32>, signal: Option<String> }`（同步从 `TerminalManager` 清理/标记退出）
- `LiveSnapshotStore` 新增主题 `topics::CONNECTION` 与 `topics::AGENT_PROFILES`；`spawn_bridge_projector` 收到事件后不仅打日志，还必须写入 `LiveSnapshotStore` 并在 Desktop（`src/desktop/bridge.rs`）与 Web（`src/web/mod.rs`）同步广播对应前端事件，驱动离线降级条与 Agent 列表实时更新。

---

## 6. 安全沙箱、鉴权与跨仓库待确认边界

### 6.1 本机安全边界（开箱可用 + 最小暴露）
1. **`allowed_exec_prefixes`（解决默认全拒绝）**：`sheepcote` 的 `WorkerLocalSandbox::validate_exec` 在列表为空时拒绝所有 `terminal.run` / `machine.exec*` 且不支持 `"*"`。独立 Worker 启动时必须加载 `<config_dir>/worker.toml`（或 `settings.json` 中的 `worker` 节），**默认自动探测并注入本机交互式 shell**（Unix `$SHELL` 及其 basename、`zsh`/`bash`/`sh`；Windows `pwsh.exe`/`cmd.exe`）确保终端开箱可用；`machine.exec` 的额外命令白名单由用户显式配置。
2. **`machine_allowed_roots`（防止全量暴露 `$HOME`）**：默认优先纳入已登记的 `Projects` 工作区路径与用户显式授权目录；若用户选择以 `$HOME` 为根，需保护敏感路径（如 `~/.ssh`、`<state_dir>/sheepcote` 凭据目录）不被远端 `filesystem.*` 读写。
3. **`ewe web` 加固**：当前 `src/web/mod.rs` 使用 `CorsLayer::permissive()` 且 `/ws`、`/api/command` 无鉴权。接入本机 Worker 后，当 `--addr` 绑定非 loopback（如 `0.0.0.0:8080`）时必须强制要求鉴权 Token 并收紧 CORS Origin，严禁未认证跨站访问触发本机终端/文件能力。

### 6.2 Cloud 认证、角色隔离与跨仓库未确认项（需与 `sheepcote` 协同）

| # | 未确认/待协同边界 | 现状与风险 | 推荐落地策略 |
|---|---|---|---|
| **1** | **Cloud 角色权限分离（`node` vs `member`）** | `sheepcote@0db4ecc` 的 `CloudPolicyEngine` 规定：`role = "node"` 仅允许 `machine.register_tunnel`/`events.emit`/`inbox.*`/`store.*`，**禁止** `terminal.*`/`filesystem.*`/`agent.session_*`/`agent.turn_*`；`role = "member"` 相反，**禁止** `machine.register_tunnel`。单一 `node_token.json` 无法同时驱动 Worker 隧道与 `ewe` UI 客户端。 | **推荐方案 A（最小权限）**：配对/登录同时签发两份凭据——`node_token.json`（`role: ["node"]`, `allowed_machines: [machine_id]`，仅供 Worker 隧道）与 `client_token.json`（`role: ["member"]`, `owner_user_id`，供 `ewe` UI）；**备选方案 B**：由 Cloud 签发复合角色 `roles: ["node", "member"]` 设备凭据（实现简单但设备失陷风险更高）。 |
| **2** | **Device Flow 尚未在 `sheepcote` 服务端落地** | `sheepcote@0db4ecc` 仅暴露 `POST /v1/enroll`（一次性短令牌 + SSH 公钥），尚无 `/v1/auth/device/start` 与 `/v1/auth/device/poll`。 | Stage 3 过渡期先在 `ewe` 支持读取凭据文件与 `--enroll-token` 命令行入网；待 `sheepcote` 补齐 Device Flow 后接入浏览器一键登录配对。 |
| **3** | **独立 Worker 动态触发上云/断开** | `sheepcote/src/cli/core.rs` 仅在进程启动时读一次 `node_token.json`，尚无运行中由 `LocalIpc` 触发 `connect_cloud` / `disconnect_cloud` 的标准 RPC。 | 在 `ewe --internal-worker` 挂载自定义 `ConfigReloader`：UI 更新/删除 `node_token.json` 后调用 `system.reload`，由 reloader 对比凭据变化并动态调用 `worker.connect_cloud(dialer)` 或 `worker.disconnect_cloud()`（不中断已有终端与 Agent）。 |
| **4** | **切换 Cloud / 换号时的 `machine_id` 策略** | 更换 Cloud 实例或重新绑定到另一个账号时，是否复用原 `machine_id` 还是重新生成未定。 | 同一账号重连复用原 `machine_id`（保持会话归属连续）；切换 Cloud URL 或显式解绑换号时清理 `node_token.json`、`client_token.json` 与固定 TLS 指纹，并按需轮换 `machine_id` 以防跨租户冲突。 |

---

## 7. `ewe` 侧分阶段实施清单

| 阶段（对应 Sheepcote Phase） | `ewe` 侧改动范围 | 验收标准 |
|---|---|---|
| **Stage 1（对应 Phase 1b）** | `Cargo.toml`、`crates/ewe-bridges/Cargo.toml`、`src/main.rs` | 引入 `sheepcote-runtime(worker)` + `sheepcote-holder` + `sheepcote-transport(websocket-client)`；显式开启 `tracing/log` 与 `tokio/signal`；`cargo tree` 不含 `redb`/`russh`；`ewe --internal-holder` 与 `ewe --internal-worker` 可独立启动；单一 Tokio Runtime 启动无 panic |
| **Stage 2（对应 Phase 2）** | `crates/ewe-bridges/src/sheepcote/*`、`crates/ewe-core/src/{agent,bridge,terminal,snapshot}.rs`、`src/bootstrap.rs` | `ewe` 通过 `LocalIpc` 自动拉起/附着独立 Worker；默认 shell 白名单下本机终端可用；完整打通 `agent.session_open` → `turn_start` → `turn_attach` 流式对话与审批；**误关 `ewe` 重开后，本机 PTY 与正在运行的 Agent Turn 均不中断并可续传**；多开 `ewe` 共享同一 Worker 无冲突 |
| **Stage 3（对应 Phase 3 & 4）** | `crates/ewe-core/src/host.rs`、`ewe-bridges`、`src/{desktop,web}/` | 落地 `node`/`member` 凭据管理（先支持 `enroll` 凭据文件，再接 Device Flow）；通过 `system.reload` 驱动独立 Worker 动态 `connect_cloud`；离线开的终端/Agent 会话 Adopt 上云后可被浏览器端接管；非 loopback `ewe web` 具备鉴权与 CORS 保护 |
| **Stage 4（对应 Phase 5）** | `ewe-bridges` 四态状态机（含 `CloudConnecting`）+ 双游标 + UI 状态提示 | 拔网线/停 Cloud 时本地终端与 Agent 不断、无重复 `DomainEvent`、UI 实时展示降级条与发现的 Agent 清单；网络恢复后后台自动指数退避重连，按 `cloud_cursor` 对账（含 `ResyncRequired` 全量兜底）切回 `CloudConnected` |
