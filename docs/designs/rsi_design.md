# ewe 自进化总设计（RSI Design）

**当前基线**：`ewe@6a3f988` · Sheepcote `b22dfba`（`ConnectionMode::Auto`：`managed_external` / `embedded_local`）· NSH `0.9.0`。  
**核心目标**：参考 [HazAT/ultimate](https://github.com/HazAT/ultimate) 及其实践总结（[Ultimate](https://danielgriesser.com/posts/ultimate/)），让用户在对话中提出需求，Agent 修改正在使用的工作台或宿主核心、在隔离环境中验证真实行为，再回到原会话报告结果。  
**设计底线**：优先让 Agent 可靠交付用户指定功能；**保留显式信任边界、隔离验证与人工确认**，不默认授予无人值守的自动合并、自动推送、自动升级或原地覆盖用户配置权限。

> 关联文档：
> - 本机协议与 DevTools 契约：[DevTools 实现方案（`devtools_design.md`）](devtools_design.md)
> - Sheepcote 进程与集成边界：[Sheepcote 集成说明（`sheepcote_integration_design.md`）](sheepcote_integration_design.md)

---

## 1. 总体架构与安全边界

**让修改 ewe 的 Agent 在 ewe 进程之外执行。** 更新 Mod 不重启宿主；更新 ewe Core 不重启 Sheepcote Worker；只有更新 Sheepcote 自身才需要排空 Worker。三条路径分层解耦、分别验收。

```text
用户 ──→ ewe Desktop / Web（ShellEngine、Mods、布局、受信任审批栏、DevTools）
              │
              │ 业务连接：Local IPC / EmbeddedSupervisor，断线后凭 after_seq 重连对账
              ▼
       Sheepcote Worker（独立常驻进程）──→ ACP Agent / MCP（受控会话句柄）/ 命令 / 文件
              │
              └──────────→ Holder ──→ 交互式 PTY

进程外切换器（ewe _handoff）──→ 隔离预检（--preflight）→ 锁交接（ewe.lock）→ 健康回执 / 失败回退
本机受信任管理入口 ───────────→ Sheepcote Supervisor ──→ 监管 Worker / Holder 生命周期
```

### 四条不可突破的红线

1. **协调与执行分离**：仓库内置硬只读协调者 `@ewe`（`.agents/bots/ewe.md`，强制 `disallowedTools: [write, edit]`，启动与 `turn_attach` 恢复时由宿主重建拦截），只负责评估、选路、派发子 Agent 与验收，不亲自改代码。
2. **管理与业务分离**：普通 Mod、Web 业务连接和未授权 Agent 不得触发进程生命周期控制、正式启用、项目信任批准或核心切换；审批仅在受信任宿主终端或外壳审批栏（`#trusted-approval-bar`）完成。
3. **五类事实严格区分**：**源码变更 → 构建成功 → 实例挂载 → 有效可见 → 行为正确**，不得把编译通过或文件保存汇报为已上线；无法验证项必须显式列为 `unverified`。
4. **数据与配置隔离**：开发构建默认 `--dev-defaults` 隔离在 `target/ewe-dev/`，不污染 `~/.config/ewe`；项目级 `.agents/bots/*.md` 与 `.ewe/mods/*` 必须经 `ProjectTrustStore`（BLAKE3 清单摘要）显式授权后才加载。

---

## 2. 故障与恢复边界

| 场景 | 可以依赖的条件 | ewe 的权威处理策略 |
|---|---|---|
| ewe 关闭、崩溃或换版 | Worker 存活时原 Turn 可继续，或已在离线期间结束 | 重连后按 `(session_id, turn_id, after_seq)` 发起 `turn_attach` 补全与对账，重连期暂缓无 `seq` 广播；重建只读 Bot 拦截 |
| Supervisor 重启或崩溃 | 健康 Worker / Holder 不随之退出 | 保留正常业务连接，不重复拉起节点 |
| Worker 计划更新 | 先排空传输与任务；兼容 Holder 保留 PTY | 上报 `worker_update_available` 由用户确认；升级前先落盘 P3 检查点并结束当前 Turn |
| Worker 异常退出 | 服务可重新拉起；存活 Holder PTY 可重附 | 区分服务恢复与任务恢复；通过 `RecoveryAudit` 对工作区与 Git 做只读核对，结果不明停在 `UnknownOutcome` |
| Holder 崩溃或机器重启 | 不保证原 PTY 与原 Turn 存活 | 报告丢失资源；从 `TaskCheckpoint` 已验证步骤以新 Turn 接续，绝不重放有副作用操作或自动批准旧审批 |

---

## 3. 分层架构与当前实现（P0–P3）

### P0：独立后台与可靠重接
- **已实现**：
  - Sheepcote `b22dfba` 接入，移除旧 `--internal-worker` / `--internal-holder`；支持 `ConnectionMode::Auto`（外部受管 `managed_external` 与按需 detached `embedded_local`；`ewe` 退出不停止 Worker/Holder，重开 `adopt` 原进程）。
  - `AgentManager` 按会话与 Turn 持久化 `after_seq`，`src/bootstrap.rs` 在启动与断线重连时统一调用 `agent.turn_attach(after_seq)` 续接流，重连对账期间暂缓无 `seq` 广播，并重建 `@ewe` 只读拦截策略。
  - 暴露 `worker_update_available` 到 `ConnectionSnapshot` 与 `conversation` 状态。
- **待补齐**：真实进程端到端回归（覆盖 ewe 重启时 Turn 运行中 / 已完成 / 等待审批、事件去重与缺口提示、Worker 崩溃与用户主动停止边界）及上游权威终态查询对齐。

### P1：默认工作台热迭代、独立 Mod 闭环与项目信任

#### 3.1 主线：默认工作台热迭代
在受信任的 Git 工作区直接改进仓库 `defaults/`（`mods/`、`frame/`、`layouts/`、`themes/`、`keys.json`），不走新建独立 Mod 或 `draft create`：
- 非 Release 构建检测到仓库 `defaults/` 时默认开启 `--dev-defaults`（数据/状态隔离在 `target/ewe-dev/`、保持 Sheepcote Bridge 可用，离线示例会话追加 `--mock`）。
- 验收看真实页面渲染、交互回归和可审阅的源码 diff。

#### 3.2 次线：独立 Mod 自进化闭环（自省 → 隔离草稿 → 预览验证 → 受信任启用）
仅用于用户明确要求的独立扩展（`ewe_dev_*` MCP 受控会话句柄或本机配对 CLI `ewe dev … --json`），**默认关闭、按目标实例与槽位短期授权、无面向 Agent 的自动批准命令**：

```text
自省 inspect → 隔离草稿 draft → 校验快照 check (BLAKE3 revision) → 隔离预览 preview → 宿主验证 verify → 受信任人工确认 activate → 正式实例复核
                                 └──────────── 失败：返回对应版本诊断，最多自动修复 2 轮 ────────────┘
```

- **自省（读取正在执行的真实版本）**：由宿主汇总配置、构建与端侧回执（区分 `sourceRevision`、`builtRevision`、`mountedRevision` 与 `load_id`），无回执时标 `unknown`；默认不暴露聊天正文、环境变量、令牌或全屏截图。
- **草稿与不可变快照**：草稿位于活动监听目录之外；`check` 将允许文件复制为宿主持有的只读快照，拒绝路径越界、符号链接、原生代码和越权声明；从当前布局派生新布局并校验，基于同一快照串行构建，产出绑定快照+布局+SDK 的不可变 `revision`。
- **隔离预览与统一无头验证**：统一走独立无头预览路由（`/__dev/preview.html` + 一次性 Ticket）与 Rust 轻量 CDP 客户端（`Fetch.enable` 断网封锁，仅放行本机运行时与目标 bundle，绝不向候选广播生产会话）；桌面按需拉起独立 `_dev-preview` 子进程，平时不占 Web 端口。
- **五层宿主证据（不信任 Mod 自报成功）**：

| 层级 | 要回答的问题 | 宿主证据 |
|---|---|---|
| 构建 | 新代码能否加载？ | manifest、权限、布局校验与实际 bundle/签包结果 |
| 挂载 | 目标窗口跑的是不是本次版本？ | 对应 `load_id` 回执、匹配 `revision`、无关联运行时错误 |
| 可见 | 面板是否真正显示在目标槽位？ | 槽位未隐藏、绘制区域非零、非停放实例 |
| 行为 | 数据变化后渲染是否正确？ | 宿主推送固定夹具（如 `2 → 3 → 0` 会话 + 亮暗主题），读取渲染/浏览器断言或裁剪图 `artifactId` |
| 正式生效 | 启用并重开后能否继续使用？ | 正式窗口版本/可见回执、原活动会话未变、重开可用 |

- **不覆盖落盘与自动回退**：仅新增独立命名 Mod 与派生布局；启用前受 `ConfigLock` 文件锁与 `activation.json` 预写日志保护，若基线变化返回 `base_changed`；桌面走 `DesktopModRegistry::rebuild_one()` 签出 `.nshpkg` 并复核原生挂载，失败自动切回原布局并保留诊断。

#### 3.3 项目级扩展与信任门控
- 已落地 `ProjectTrustStore`（`crates/ewe-core/src/trust.rs`）：扫描工作区 `.agents/bots/*.md` 与 `.ewe/mods/*`（跳过符号链接、提取声明的 `capabilities.host`）并计算确定性 BLAKE3 摘要；未批准或摘要变更时登记为待确认项，经受信任审批栏批准后才加载。

#### 3.4 P1 当前状态与缺口
- **已实现**：`--dev-defaults`、DevTools M1–M6、Phase A（Rust CDP、`/__dev/preview.html` 断网隔离、`dev.ui.capture`、`evidenceSource=browser`）、Phase B1–B2（按需 `_dev-preview` 与桌面签包复核）、Phase C1–C2（Windows Named Pipe / 重解析点 / 独占锁原语、MCP 独立会话句柄注入）、Phase D1（桌面内嵌 WebView 预览选项）、`ProjectTrustStore` 与 Web 审批栏、`@ewe` 与 4 份演进 Skill。
- **待补齐**：macOS / Windows 真机原生槽位与 IPC 实测、桌面端受信任审批栏对齐、CDP 故障/僵尸回收与 `--dev-defaults` 端到端浏览器回归。

### P2：原会话内切换 ewe Core
- **已实现**：`src/handoff.rs` 与 `src/main.rs` 已提供核心原语：
  - `InstanceLock`（`<data_dir>/ewe.lock` 跨进程独占锁，防止新旧实例双写 `conversations.json`）；
  - `--preflight` 隔离预检（在临时目录校验宿主初始化、布局、Mod 加载与必需宿主方法注册，产出 `PreflightReport`）；
  - `DATA_SCHEMA_VERSION` 校验（阻止不兼容迁移后盲目回退旧版覆盖新数据）；
  - 独立进程外切换器 `ewe _handoff`（等待旧实例刷盘释锁以退出码 `42` 退出 → 启动新版等待健康回执 → 失败自动回退旧版并在重启后向活动会话报告原因）。
- **待补齐**：打通“独立 worktree 构建 → `--preflight` → 用户确认触发 `ewe _handoff` → 重连原 Worker 验证新增能力 → 失败回退”的端到端验收闭环；换版成功重连后在会话流插入 `Reloaded (vX → vY)` 分割线。

### P3：任务检查点与中断恢复
- **已实现**：`crates/ewe-core/src/task.rs` 已提供独立于 `conversations.json` 的原子持久化检查点（`<state_dir>/tasks/<task_id>.json`）：
  - 6 态状态机：`Running / WaitingApproval / WaitingUpgrade / UnknownOutcome / Completed / Failed`；
  - 记录 `VerifiedStep`、`PendingSideEffect`（含幂等键与期望值）、`remaining_acceptance`、工作区与目标提交/Worker 版本；
  - `RecoveryAudit` 对真实工作区、Git HEAD/脏状态与运行版本做只读核对，无法证实副作用时停留 `UnknownOutcome` 请求人工确认；已注册 `TaskModule` 宿主方法。
- **已补齐**：前端 `conversation` 已支持 `v1.tasks.changed` 实时推送与 `TaskCheckpoint` / `UnknownOutcome` / `WaitingUpgrade` 人工确认与新 Turn 续接 UI；升级入口在存在活跃 Turn 时拒绝热更；`tests/worker_lifecycle.rs` 已覆盖“落盘检查点 → 拒绝活跃 Turn 升级 → 结束 Turn → 升级并核对版本 → 新 Turn 续接”与“中断 `UnknownOutcome` 暂停人工确认”真实进程回归。

---

## 4. P4 工作台与高阶自进化演进（参考 Ultimate）

在 P0–P3 底座与安全闭环稳固后，吸收 [Ultimate](https://danielgriesser.com/posts/ultimate/) 在日常高频自迭代中的关键体验设计，重点提升“人机交互效率、多任务并行与跨会话持续积累”。

### 4.1 独立可切换的自进化工作台布局（`main` ↔ `studio`）

复用 `ShellEngine` 原生多布局（`defaults/layouts/*.json`）、独立交互状态（`state_dir/layouts/<name>.json`）与 `layout.switch` 命令，新增专用布局 `studio.json`，与日常聊天布局 `main.json` 随时往返切换：

- **V1（纯 `defaults/` 交付，零新增宿主接口）**：
  - 三栏结构：左栏 `navigator`（后续可加按运行态 / Bot / Worktree 筛选），中栏 `conversation`，右栏默认展开（`hidden: false`）并用 `stack` 承载运行/构建诊断、预览状态与任务检查点（复用 `v1.devtools.panel.get` 等只读数据）。
  - 在 `defaults/frame/palette/`、`defaults/keys.json` 及 `navigator` 提供清晰的 `main ↔ studio` 切换入口。
- **V2（按真实痛点补齐的工程前提）**：
  - **切换保草稿**：Web 端切换不同结构布局会重建非 `frame:` iframe（`assets/web/index.html`）；后台 Turn 与历史不丢，但需为 composer 未发送草稿和滚动位置增加轻量持久化。
  - **同屏双对话 / Side Chat**：扩展 `conversation` 支持读取 `block.content.props` 绑定指定会话或 `@ewe` 旁路视图，解除单一全局 `active_conversation_id` 限制。
  - **单键往返与布局记忆**：按需为 `ShellEngine` 补极小的 `layout.toggle_between` 或持久化上次激活布局。

### 4.2 轻量项目级 Memory（无向量库、可溯源、可裁剪）

参考 Ultimate `extensions/lineage/memory.ts` 的克制设计，避免引入重型向量数据库，直接在项目/工作区维度提供受限条数的结构化长期记忆：

- **数据模型**：单项目上限 **150 条**，原子写入受管 JSON（如 `<state_dir>/memory/<project_id>.json`），每条包含：
  - `slug`（kebab-case 唯一键，≤48 字符）
  - `kind`：`decision` | `fact` | `lesson` | `archive`
  - `line`：单行摘要（≤120 字符）
  - `body`：详细正文（≤2000 字符；`archive` ≤10000 字符）
  - `source`（可选）：原始会话/消息定位引用，便于溯源核验
  - `updated`：更新时间戳
- **两级加载与原子维护**：平时仅向模型注入单行索引 `slug [kind] — line (YYYY-MM-DD)` 节省 Token，按需再展开 `body`；通过整批校验的 `add / update / delete` 原子写入，并鼓励在定期审计或旁路会话中合并/删除过期条目。

#### 4.2.1 参考机制：Anthropic Dreaming（供 T7 实现借鉴）

Anthropic Claude Managed Agents 的 [Dreams](https://platform.claude.com/docs/en/managed-agents/dreams)（research preview，beta header `dreaming-2026-04-21`）与本节的 Memory 解决的是同构的"记忆熵增"问题，可作为 T7 落地时的参考：

- **它解决的问题**：Agent 会话中每次写记忆都是 `local and incremental`（局部、增量），多会话累积后必然出现**重复、矛盾、过期**条目——这正是 ewe Memory 需要"定期合并/删除过期条目"的同一熵增来源。
- **Dreaming 机制**：一个**异步后台作业**，输入 = 既有 memory store + 1~100 个历史会话 transcript，输出 = 一个**全新的、重新组织的 store**：
  - **合并重复**、用最新值替换**过时/矛盾**条目、浮现单会话看不到的**新洞察**；
  - **输入 store 永不修改**，产物可审查、可丢弃；
  - 可选 `instructions` 引导蒸馏方向（如"聚焦代码风格偏好，忽略一次性调试笔记"）；
  - 生命周期 `pending → running → completed / failed / canceled`，可定时（如 cron）触发。
- **对 ewe 的借鉴（保留克制底线）**：
  - 把 Memory 维护拆成两层：**会话内增量写入**（`add / update / delete`，受整批校验与原子写保护）＋ **定期"重写式"整理**（后台/旁路，读历史会话 + 现有 store，产出候选新 store，经人工审查后再替换）；
  - 整理产物**只写新文件、不原地覆盖**，保留 `source` 溯源与 `archive` 归档，契合"输入不改、产出可审查"的信任边界；
  - 用 `kind`（`decision / fact / lesson / archive`）与 `slug` 充当蒸馏方向，等价于 dream 的 `instructions`；
  - **不照搬**：不引入无人值守自动合并或自动替换——整理结果仍需 `@ewe` 定期审计或用户确认后生效（对齐 §4.4 底线）。

### 4.3 高阶协作与减熵原语

- **结构化决策卡片**：将 `.agents/bots/ewe.md` 的评估先行协议（编号选项 + 推荐项）在 `conversation` 渲染为可点选卡片，减少人工确认的打字摩擦。
- **`worktree + _dev-preview` 并行预览**：`@ewe` 派发 worktree 子任务后，除测试与 CDP 截图外返回临时可交互 Web 预览地址，支持用户在合入前直接点选验证。
- **工具失败轻量留痕与定期减熵**：记录 `ewe_dev_*` / MCP 工具失败码、重试轮次与耗时，供 `@ewe` 定期审计，反向精简易错 SDK、冗余界面与模糊规则。
- **Side Chat 与被动 Note**：支持从主会话带热上下文派生临时旁路对话（结束可选“汇总回注”或“丢弃”）；提供不唤醒对方 Turn 的轻量上下文提示（Note），在多分支并行时低噪音同步主干变更。
- **多模型分层与受控落地角色**：按角色路由模型（强模型协调规划、性价比模型实现、独立模型审查、轻量模型生成标题/摘要）；固定受控落地流程负责跑齐测试、解冲突与生成待审变更单，最终合入仍由用户确认。

### 4.4 明确不照搬的部分

- 不引入无人值守自动合并、自动推送、自动升级或无确认原地替换。
- 在 P0–P3 端到端回归与实机验证收口前，不建设多机 Tailscale 互发现或重型时间线可视化。

---

## 5. 按当前进度的可执行任务清单

### 已完成主干基线
- [x] **P0 底座**：Sheepcote `b22dfba` 独立常驻进程接入、`ConnectionMode::Auto`、`after_seq` 持久化与 `turn_attach(after_seq)` 重连对账、`@ewe` 只读拦截恢复、`worker_update_available` 状态透传。
- [x] **P1 底座**：`--dev-defaults` 源码热加载、DevTools M1–M6、Phase A（Rust CDP 无头预览断网隔离与 `dev.ui.capture` 裁剪截图）、Phase B1–B2（按需 `_dev-preview` 与桌面签包复核）、Phase C1–C2（Windows IPC/锁原语与 MCP 独立会话句柄）、Phase D1（桌面内嵌 WebView 预览）、`ProjectTrustStore` 与 `.ewe/mods/` 信任加载、Web 受信任审批栏、`@ewe` Bot 与 4 份演进 Skill。
- [x] **P2 原语**：`InstanceLock`、`--preflight` 隔离预检、`DATA_SCHEMA_VERSION` 迁移保护、健康回执与 `ewe _handoff` 进程外切换/失败回退机制。
- [x] **P3 原语**：`TaskCheckpointStore` 独立原子持久化、6 态状态机、`RecoveryAudit` 只读工作区与 Git 核对、`TaskModule` 宿主接口。

### 近期优先（收口 P0–P3 闭环与质量门槛）
- [x] **T1（P0 回归）**：在 `tests/worker_lifecycle.rs` 补齐真实进程回归，覆盖 ewe 重启时 Turn 运行中 / 已完成 / 等待审批、事件去重与回放缺口提示、Worker 崩溃与用户主动停止边界。
- [x] **T2（P1 跨端与回归）**：已完成桌面端受信任审批栏（对齐 Web `#trusted-approval-bar`）、真实 Chromium 的 CDP 超时/强杀僵尸回收与恢复回归，以及 `--dev-defaults` 端到端浏览器热加载回归；**macOS 真机已实测**：原生槽位（`sidebar`/`conversation`/`frame:devtools` 挂载确认、可见性与几何）、Unix socket 本机 DevTools 配对与只读检查、原生启用→复核→手动 `rollback` 与校验失败自动回退，期间修复了 FSEvents 路径规范化导致的热重载失效、原生槽位几何/可见性不随布局刷新、首帧 `host.call` 早于槽位登记导致挂载未确认，以及 macOS 测试路径/特性门控问题；**Windows 真机已实测**：`slot_windows.rs` 原生槽位挂载确认/真实几何/可见性与窗口缩放刷新、热重载（合法切换、语法错误保留旧实例与恢复再切换）、Windows Named Pipe（仅限当前用户 SID 的 ACL）配对与只读检查、按需 `_dev-preview` + Chrome 优先 CDP 断网隔离验收与裁剪截图、原生 `.nshpkg` 签包启用→复核→手动 `rollback` 及运行期失败自动回滚清理，期间修复了 `WinSlotRuntime` 跨线程 `HWND_MESSAGE` 死锁、首帧先 `adopt` 后显示主窗口导致 `visible=false`、`ModInstancePool::replace` 持 `snapshots` 锁回调 `spawn` 导致热重载同线程自死锁、Windows 无头浏览器冷启动超时与 Job Object 进程树回收、以及启用失败/拒绝状态缺少 `viewId` 导致 `activate status` 返回 `target_unavailable` 的问题。
- [x] **T3（P2 端到端切换）**：已在 `src/handoff.rs` / `src/main.rs` 补齐 `--old-version` / `--reloaded-from` 与换版成功后的 `Reloaded (vX → vY)` 会话系统标记，并在 `tests/handoff_e2e.rs` 跑通 `--preflight` 隔离预检 → `ewe _handoff` 锁交接切换 → 复用原 detached Worker 与 `Reloaded` 标记 → 候选崩溃自动回退并报告原因的真实进程闭环。
- [x] **T4（P3 恢复闭环）**：已在 `host_events::TASKS_CHANGED`（Web / Desktop 壳层）与 `defaults/mods/conversation/` 打通 `TaskCheckpoint` / `UnknownOutcome` / `WaitingUpgrade` 人工确认与新 Turn 续接入口，在 `src/bootstrap.rs` 增加活跃 Turn 期间拒绝热更 Worker 的门控，并在 `tests/worker_lifecycle.rs` 跑通“落盘检查点 → 结束当前 Turn → 管理入口升级 → 核对版本续接”与中断 `UnknownOutcome` 真实进程回归。

### 下一阶段（P4 工作台与高阶自进化体验）
- [x] **T5（工作台布局 V1）**：新增 `defaults/layouts/studio.json`（默认展开 380px 右栏 `stack`，承载 `frame/devtools`、`tasks`、`toolbox` 三个可切页签，并修复 Web 端 `stack` 定宽渲染）、新增 `defaults/mods/tasks/`（独立检查点审计/续接/忽略面板）、`ShellEngine` 新增 `layout.toggle_between` 命令，并在 `palette` / `keys.json`（`mod+shift+l`） / `navigator` 提供 `main ↔ studio` 切换入口。
- [x] **T6（确认效率与切换体验）**：为 `conversation` 增加按会话持久化草稿（复用 `v1.storage.*`，切 `main ↔ studio` 布局与切会话自动保留）、增加结构化决策卡片渲染（`defaults/mods/conversation/decision-card.tsx` 解析 ```` ```ewe-decision ```` 并支持点选/确认发送/填入草稿与本机 `previewUrl` 链接卡片，同步更新 `.agents/bots/ewe.md`）；在 `ewe-devtools` / `ewe dev` / `ewe dev mcp` 打通 `dev.preview.open` 的可复用 10 分钟 `previewUrl` 与 `dev.preview.worktree`（`ewe_dev_worktree_preview`）临时隔离预览链接回报。
- [x] **T7（轻量自省与记忆）**：已在 `ewe-devtools` 统一分发层实现 `TelemetryStore`（滚动保留最近 200 条失败样本 + 按 method/errorKind 聚合耗时与计数）并暴露 `dev.telemetry.summary` / `ewe dev telemetry` / `ewe_dev_telemetry`；在 `ewe-core::memory` 实现三层作用域（`global` / `ewe` / `<project_id>`）结构化 Memory（每作用域 ≤150 条、`slug/kind/line/body/source`、原子批 CRUD、按对话类型自动组合注入非空 L1 Prompt 索引、`v1.memory.*` 宿主方法与 `ewe memory --scope` CLI）及 Dreaming 重写式候选存储（`candidate.json` 独立落盘、diff 对比与人工确认 apply/discard）；在 Studio 右栏新增 `defaults/mods/memory/` 面板支持作用域切换（内置 `Global` 与 `ewe (Studio)` + 项目列表）、筛选、编辑与候选 diff 审批，并同步更新 `.agents/bots/ewe.md`。
- [ ] **T8（并行协作原语）**：按需扩展 `conversation` 多实例 `props` 绑定以支持 Side Chat（汇总回注 / 丢弃），并在会话/调度层引入不唤醒 Turn 的被动 Note 与多模型分层路由。

---

## 6. 待上游（Sheepcote）确认

1. Turn 在 ewe 离线期间结束后，权威终态查询、剩余事件补取与回放缺口标识的稳定协议契约；历史不可得时 ewe 必须显式展示不完整状态。
2. Supervisor 本地管理客户端区分“用户主动停机 / 维护排空 / 异常掉线”的标准状态码，以及首次安装/旧数据迁移归属。
3. P3 持久化任务日志长期是否上移至上游组件持有，以及多端同时在线时如何避免重复接管同一恢复任务。
