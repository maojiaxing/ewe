# ewe 自进化计划：从 Mod 热加载到跨重启任务恢复

**状态：P0 适配中，当前优先完善仓库 `defaults/` 中已有功能。P1 / DevTools 已完成 M1–M5（Unix Web 只读自省、草稿与检查、隔离预览与夹具、UI 查询/受限交互与固定验收、受信任启用与崩溃恢复）及 M6 主干（桌面共享 `SharedDevTools` 与构建/槽位观测、`ewe dev mcp`、只读面板 `frame/devtools`）；后续统一采用「Web 预览 + Rust 直连 CDP 无头验证 + 桌面原生签包复核」路线，详见 [DevTools 当前任务清单](devtools_design.md#114-当前任务清单)。** 参考 [HazAT/ultimate](https://github.com/HazAT/ultimate) 的使用体验：用户在对话中提出需求，Agent 修改正在使用的工作台，验证结果，再回到原会话报告。优先让 Agent 可靠地补全用户指定的功能，不默认授予自动合并、安装或更新权限。

初始基线：`ewe@aeffb4b`。现已接入 [Sheepcote `e8af789`](https://github.com/maojiaxing/sheepcote/commit/e8af7898f9f4c1cb22f90f27532886a840577266)（支持 `ConnectionMode::Auto`：检测到外部 Mode A Supervisor/Worker 时优先连接，否则通过 `EmbeddedSupervisor` 按需拉起 detached `ewe _run-worker` / `_run-holder`），见 [Cargo.lock](../../Cargo.lock) 和[集成与迁移说明](sheepcote_integration_design.md)。P0 的进程与会话恢复不等于 P3 的任务恢复。

## 1. 架构决策

**让修改 ewe 的 Agent 在 ewe 进程之外执行。** 更新 Mod 不重启宿主；更新 ewe 不重启 Sheepcote；只有更新 Sheepcote 本身才需要排空 Worker。三条路径分别验收。

```text
用户 → ewe Desktop / Web → ShellEngine、Mods、布局、开发诊断
              │
              │ 业务连接：Local IPC 或 Cloud，断开后重新订阅并对账
              ▼
       Sheepcote Worker → ACP Agent、MCP、命令、文件操作
              │
              └────────→ Holder → 交互式 PTY

本机受信任的管理入口 → Sheepcote Supervisor → 监管 Cloud / Worker / Holder
```

- **ewe** 负责需求与验收条件、扩展发现、界面验证、隔离开发、变更审阅和自身版本切换。复用 `HostRegistry`，不另建常驻进程监管器。
- **Sheepcote** 负责执行、进程监管、PTY 保活和自身 Runtime 更新。通用任务日志与恢复能力优先在上游补齐；ewe 保存开发任务所需的工作区、版本与验收信息。
- **管理与业务分离**：Supervisor 不负责启动任意 ewe 构建产物。普通 Agent、Mod 和 Web 业务连接不得直接执行生命周期管理操作。开发构建不绕过上游发布验签。

## 2. 恢复边界

| 场景 | 可以依赖的条件 | ewe 应做什么 |
|---|---|---|
| ewe 关闭、崩溃或换版 | Worker 存活时原 Turn 可继续，也可能已在离线期间结束 | 重连后核对会话、终态和审批，只重接仍可用的流 |
| Supervisor 自身重启或崩溃 | 按目标设计，健康的 Worker 和 Holder 不随之退出 | 保留正常业务连接；不要重复启动节点 |
| Worker 计划更新 | 先排空 Agent、MCP、命令及传输；超时恢复接单并延期。兼容的 Holder 保留 PTY | 显示维护状态，重连后重新订阅；不承诺迁移原 Turn |
| Worker 异常退出 | 服务可重新拉起；存活 Holder 中的 PTY 可重新附着 | 区分服务恢复与任务恢复。结果不明时标记待核对，不自动重发 |
| Holder 崩溃或机器重启 | 不保证原 PTY 存活；机器重启后不能依赖原进程 | 报告丢失的资源；从已验证的任务检查点继续，而非重放输入 |

[现有 AgentManager](../../crates/ewe-core/src/agent.rs) 从 `conversations.json` 恢复历史；[启动流程](../../src/bootstrap.rs) 已按 `agent.session_list` 查找活动 Turn 并调用 `agent.turn_attach`，但没有传 `after_seq`。相邻上游 `local_sessions.rs` 恢复会话时会清除旧的活动 Turn 标记。**会话记录存在，不代表任务仍在运行；没有活动 Turn，也不代表任务已成功。**

## 3. 实施顺序与验收

P0 与上游同步推进。P1 的 Mod 开发与验证不依赖 Supervisor 发布，可先在现有宿主上完成。P2 依赖 P0 的重接能力和 P1 的验证能力；P3 解决执行进程本身消失后的恢复。

### P0：独立后台与可靠重接

- [x] 更新 Cargo 依赖、[启动入口](../../src/main.rs)和 [Sheepcote Bridge](../../crates/ewe-bridges/src/sheepcote/)。移除 `--internal-worker`、`--internal-holder`、父进程退出清理和旧启动器；开发版与发布版使用同一套生命周期。
- [x] 需要本机节点时通过 Launcher 确保 Supervisor 运行，按用户意图启动 Worker。关闭 ewe 不停止节点，断连不覆盖用户主动停止的决定。首次迁移先核对旧进程、会话库、身份和凭据；有活动 PTY 时延期，不静默创建空库。
- [ ] 启动与断线重连复用同一套对账流程：重新握手、订阅、刷新终端和会话列表、核对离线期间的结果与未决审批。旧连接的迟到事件不得覆盖新连接状态。
- [ ] 按后端会话和 Turn 保存已应用的 `seq`，与对应消息一致落盘。重接传 `after_seq`，重复事件去重，缺口优先补取；无法补齐则明确提示。仅恢复仍有效的审批，不重发命令、写入、按键或审批决定。

**验收**：改写 [worker_lifecycle.rs](../../tests/worker_lifecycle.rs) 中“调试版退出即销毁 Worker”的旧断言。用真实进程覆盖 ewe 重启时 Turn 仍运行、已完成、等待审批三种情况；确认 Worker PID 不变、可恢复输出不重不漏、未决审批可处理。另测 Worker 崩溃与用户主动停止，不能误报成功或擅自重启。

### P1：优先改进默认工作台，按需再开发独立扩展

详见 [P1 场景与工作流](mod_self_evolution_design.md)和 [ewe DevTools 实现方案](devtools_design.md)。后者定义本机协议、运行观测、预览隔离、验证证据、正式启用与 M1–M6 验收门槛。

**当前主线**：在受信任的 Git 工作区直接修改 `defaults/` 里的 Chatbox、侧栏、Frame、布局、主题与快捷键。验收看实际页面、交互回归和可审阅的源码 diff，而不是检查是否安装了新 Mod。

- [x] `ewe web --dev-defaults` 直接监听仓库源码，使用示例数据与临时状态，不回写源码或覆盖个人配置。沿用 DevTools 观测构建、挂载与错误。
- [ ] 为已有默认功能逐项补真实浏览器回归；涉及真实 Agent 或终端的功能另做受控联调。

**次要路径**：以下会话统计场景用于验证独立扩展能力，非默认开发流程。

- [x] 补全 [AGENTS.md](../../defaults/AGENTS.md) 与 SDK 示例，让 Agent 能找到实际生效的 Mod、布局和类型声明。区分出厂 `defaults/`、用户 XDG 配置和启动时重建的 `frame/`，避免改错副本。
- [x] P1a / M1：通过本机配对与受限 IPC 读取运行版本、有效路径、三层布局、Mod 来源与加载版本、编译/挂载/运行诊断及事件；[双页面浏览器测试](../../tests/devtools-web.cjs)覆盖编译失败时旧帧保留与新页面无旧帧。
- [x] P1b / M2–M3：人工授权后在隔离草稿中准备会话统计 Mod，核对权限、布局、SDK、真实打包和候选摘要；支持定向隔离预览、固定夹具与丢弃，不污染生产配置。
- [x] P1c / M4–M5（Web `frame_dom` 闭环）：支持预览 UI 查询/受限交互、`session-count-reactivity` 固定验收（`2 → 3 → 0` + 亮暗主题）、脱敏会话计数投影、宿主交互终端启用确认、发布日志、正式复核与崩溃回退恢复。
- [x] P1d / M6（桌面观测、MCP 与只读面板）：接入桌面统一 `SharedDevTools`、`DesktopModRegistry` 与 `desktop/bridge` 观测、macOS/Windows 原生槽位实现、`ewe dev mcp` stdio 适配器及内置只读 `frame/devtools` 面板。
- [ ] **统一无头浏览器验证与裁剪截图（Phase A）**：通过 Rust 轻量 CDP 客户端（复用 `tokio-tungstenite`，不引入 Playwright/Node、Release 不开 `nsh-platform-*/dev`）驱动独立无头预览页（`/__dev/preview.html` + `Fetch.enable` 断网封锁），补齐 `dev.ui.capture` 裁剪截图与 `evidenceSource=browser` 独立证据。
- [ ] **桌面闭环与跨平台收口（Phase B–C）**：桌面 `--devtools` 自动拉起 loopback Web 预览、`activation.rs` 接 `DesktopModRegistry` 签包与原生槽位复核、实机验证 macOS/Windows、补齐 Windows Named Pipe / Win32 文件锁与 Agent 独立授权句柄。
- [ ] **项目级扩展与回归（Phase D）**：增加可随仓库提交的 `.ewe/` 项目扩展（首次加载前明确征得信任、展示来源及请求权限，未授权不执行项目代码、不覆盖个人配置），补全真实浏览器与故障恢复回归。

**独立扩展验收**：只通过对话创建面板，无需重启 ewe；新建会话后统计值正确变化。注入一次 TSX 编译错误和一次无效布局，确认旧界面可用、Agent 能读取错误并修复。重开项目后仍能找到获准加载的扩展。

### P2：在原会话中切换 ewe Core

首个场景：增加一个 Rust 宿主能力、SDK 声明和使用该能力的 Mod，构建新版 ewe 后由原 Agent 验证。

- [ ] 在独立 Git worktree 开发，记录基线提交，运行格式、相关 crate 测试和目标平台构建。展示 diff、验证结果和新增权限，由用户确认合并与切换，不覆盖现有未提交改动。
- [ ] 先允许人工确认启动候选版本。候选使用隔离的可写状态做预检，验证宿主启动、Bridge、Mod 加载和新功能；避免新旧实例同时写入同一份会话或配置。
- [ ] 正式切换保留上一个可用构建。确认旧实例释放写入权后，新版接管并重连原 Worker。启动或验收失败时，仅在数据兼容时回退；不自动用旧备份覆盖新数据。
- [ ] 人工流程稳定后再评估轻量 ewe Launcher。切换结果必须可由 ewe 进程之外的执行方确认，不能依赖已退出的旧实例完成回退。

**验收**：成功路径中 ewe 版本变化，Worker 与原运行中 Turn 不变，Agent 可调用并验证新增能力。失败路径中候选启动失败或功能检查不通过，旧版仍可用，用户工作区和会话不丢失。

### P3：从检查点恢复任务

- [ ] 与上游约定持久化任务记录：任务 ID、目标、会话与 Turn、工作区和提交、已验证步骤、待核对操作、剩余验收条件。区分执行中、等待审批、等待升级、结果未知与已完成。
- [ ] 发生中断时先检查实际文件、提交、构建产物和操作结果，再决定继续、重试或请求人工确认。原 Turn 不可用时以新 Turn 接续同一任务，不伪装为原回合恢复。
- [ ] 涉及 Sheepcote 自身升级时，先持久化检查点并结束当前 Turn，再由受信任的管理入口发起更新。避免 Agent 等更新完成、更新又等 Agent 排空。升级或回滚后先核对实际版本，再继续验证。
- [ ] 在单任务恢复可靠后，再加入长期项目记忆、子 Agent 委派和并行开发。暂不扩展 PTY Holder 托管 ACP；确有跨 Worker 换版保留原 Agent 进程的需求时，再单独评估 Agent Host。

**验收**：分别在构建完成后、写入已发生但结果未回传时中断 Worker，并覆盖机器重启后的恢复。任务能从已验证步骤继续；无法确定结果时暂停确认，不重复执行有副作用的操作，不自动批准旧请求。

## 4. 待上游确认

1. Turn 在 ewe 离线期间结束后，如何查询权威终态、补取剩余事件并识别回放缺口？若历史已不可得，P0 必须显示不完整状态。
2. Supervisor 的本地管理客户端如何区分用户主动停机、维护排空与异常掉线？首次安装和旧数据映射由哪一侧负责？
3. P3 的任务日志由哪个上游组件持有，如何在没有 ewe 窗口时触发恢复，并避免多端重复接管同一任务？
