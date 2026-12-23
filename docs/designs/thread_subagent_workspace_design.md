# ewe `Thread` / `Subagent` 语义拆分与 Workspace 布局改造设计文档

**状态**：Final（定稿）  
**前置约束**：
- **零历史兼容包袱**：不为了兼容旧版 `conversations.json`、旧 `SubagentOrigin` 字段或旧 MCP 工具别名而妥协架构设计；启动检测到旧 schema 版本时自动备份旧文件并干净初始化。
- **Sheepcote 协议零污染**：Sheepcote 是下层通用 Agent Session / Turn 运行时与传输层，**绝不向 Sheepcote 透传任何 ewe 产品语义**（`Thread` / `Subagent` / `bot_tag` / `title` / `parent_tool_call_id` 等全部由 ewe 宿主自管）。
- **极简两栏原生外壳**：宏观布局框架**只保留 `Sidebar` 与 `Workspace`**（彻底移除顶栏 `studio-topbar` 与底栏 `studio-statusbar`），并在 Desktop 端（macOS / Windows）通过 NSH 原生 `TitleBarStyle::Hidden` 与顶部 40px Header 无缝融合。
- **严格遵循 ewe Theme 与安全边界**：所有 UI 颜色走 `theme()` 语义 Token；权限上限严格遵守 `rsi_design.md` 与 fail-closed 原则。

---

## 1. 背景与现状诊断

当前 ewe 内部并存两套子代理实现（定义于 `crates/ewe-core/src/agent.rs:183` 的 `SubagentOrigin`），两者均被强行塞进同一张 `AgentManager.conversations` 主会话表，共享 `parent_conversation_id` 与侧边栏树：

| 维度 | A 类：`SubagentOrigin::Hosted` | B 类：`SubagentOrigin::EmbeddedReadOnly` |
|---|---|---|
| **来源** | `src/subagent_mcp.rs`（`ewe-subagent` MCP），由子进程走捷径直连本机 Sheepcote Worker LocalIpc 调 `agent.session_open` | 外部 Agent 后端（Claude Code / Pi 等）进程内部自带的 Agent/Subagent 工具，经 ACP `subagent_update` 投影 |
| **当前承担角色** | **一机制两用**：<br>1. `@ewe` 非阻塞派发 `@coordinator`（`studio-sidebar.tsx:468` 硬编码提升为 `IN FLIGHT` 一级卡片）；<br>2. `@coordinator` 派发 `Explorer` / `Developer` / `Designer` / `Reviewer`（挂为侧栏缩进子行） | 纯粹的父回合内隔离执行器（不可独立多轮对话，生命周期依附父进程，完成后返回摘要） |
| **当前展示** | 点进去是完整会话（含 Composer），可多轮追问与纠偏 | 点进去是伪 `Conversation`，把 Composer 替换成「由父会话托管（只读观测）」灰条（`conversation/index.tsx:160,683`） |

这导致了四类根源性问题：
1. **产品心智分裂**：侧栏长得一样的子行，点进去一个能多轮交互，一个是只读灰条；一次任务拉起多个短命执行器会迅速污染侧边栏与持久化列表。
2. **状态机被伪会话补丁拖重**：`crates/ewe-core/src/agent.rs:1443–2770` 超过 1300 行代码专职伪会话合成、背景态启发式猜测与重启自愈（`heal_stale_embedded_subagents`），全仓散落 `isEmbeddedSubagent`、`!parent_conversation_id`、`has_legacy_studio_marker` 等防污染特判。
3. **编排控制面绕开宿主导致语义泄漏进 Sheepcote**：`src/subagent_mcp.rs` 直连 Sheepcote，被迫将 `@bot · title` 编码塞进 `role_label` 再正则拆解，并维护 `SubagentMcpContext` 与 `families_snapshot_path` 等跨进程同步文件。
4. **外壳冗余且右侧栏写死静态 Tab**：`studio-topbar`（38px）+ `studio-statusbar`（24px）+ 独立系统标题栏层层吃掉垂直空间；`conversation/inspector.tsx` 与 `studio.json` 的静态 5-Tab `toolbox` 叠床架屋，且各右侧 Mod 各自复制粘贴 `RIGHT_STACK_TABS`，无法像 Claude Desktop 那样按对话类型提供专属 Panel。

---

## 2. 核心设计原则与六条架构不变量

### 2.1 产品语义与底层载体正交解耦

| 产品语义（用户看到什么） | 底层载体（如何执行） | 典型场景 | 左侧 Sidebar | 交互方式 | 完成后上下文 |
|---|---|---|---|---|---|
| **Thread**（独立完整会话） | 仅 `Hosted`（Sheepcote 独立 Session） | 用户对话、`@ewe` → `@coordinator`、拆分长议题、Promote 升级项 | **有**（一等条目） | 完整 Composer，多轮追问、决策卡确认、中途纠偏 | 完整持久化 |
| **Subagent（宿主托管）** | `Hosted`（Sheepcote 独立 Session） | `@coordinator` 派发跨 `model_family` / 跨权限的 `Explorer` / `Developer` / `Designer` / `Reviewer` | **无**（仅在父 Thread 卡片显示状态胶囊） | 主消息内联卡片 + `workspace-side` 的 `Subagents` 面板观测 / 审批 / 停止；**支持一键 Promote 为 Thread** | 固化摘要 + 受上限约束的精简只读回放 |
| **Subagent（后端内生）** | `Embedded`（外部 ACP `subagent_update`） | Claude Code / Pi 等后端自带的 `Agent` 工具 | **无**（与 Hosted 统一呈现） | 主消息内联卡片 + `Subagents` 面板只读观测 / 透传审批 / 可选定向取消 | 随父进程结束，固化摘要 + 精简只读回放 |

### 2.2 六条架构不变量

1. **Sidebar 纯化为 Thread 列表**：左侧边栏只列面向用户的一等 `Thread`，任意条目点进去均具备完整多轮对话能力，彻底消灭“只读伪会话”。
2. **Subagent 收口于当前 Workspace 内部**：所有 Subagent 归属父 Thread 的 `subagent_runs`，**永远不进入 `AgentManager.conversations`**；查看过程在右侧 `workspace-side` 打开，**不切走主对话**。
3. **极简两栏骨架 + 双右侧抽屉分层 + 纯容器 `workspace-side`**：宏观布局只保留 **`Sidebar` 与 `Workspace`**，Desktop 上与 40px Header 原生融合（左上角导航组零跳动原地锚定、折叠态带后台状态圆点）；右侧清晰区分为「**轻量 `Details` 属性抽屉**（不切分顶栏）」与「**重型 `workspace-side` 并行工作面**（贯穿顶栏、纯容器 `PanelSlot`、通过 `layout.json` 的 `panel_slot.profiles` 与 Bot frontmatter 正向引用装配、含空态启动器、支持声明 `expandable: true` 的 Panel 铺满整个 `Workspace`）」。
4. **Sheepcote 零感知 ewe 语义**：编排 MCP（`ewe orchestrator mcp`）退化为薄 stdio 适配器，经宿主 **`Orchestrator Endpoint`** 由 ewe 宿主统一裁定权限上限（`child_max_access`）与模型家族并调用 Sheepcote 纯通用 RPC。
5. **权限审批强制上浮不丢失**：任意后台 Subagent 触发 `waiting_permission` 时，待审状态与操作入口同步呈现在四处——**父 Thread 侧栏卡片（`waits on you`）、主消息流内联卡片、`Subagents` 面板、全局 `Inbox（Review）`**。
6. **厚壳层（`ewe-shell`）、薄平台（`desktop` / `web`）**：布局求值、5 态融合顶栏安全区与断点计算、Mod 发现/校验/编译调度（`ModCatalog`）、以及副本级 RPC 鉴权/路由/状态广播投影（`ModSessionGateway`）全部收口至 **`crates/ewe-shell`**；`ewe-platform/{desktop, web}` 仅保留 OS 窗口 / 原生槽位 / HTTP+WS 传输适配，彻底消除双端重复实现与漂移风险。

---

## 3. 直接删除的遗留债务清单

| 模块 / 文件 | 删除内容 | 删除原因 |
|---|---|---|
| `crates/ewe-core/src/agent.rs` | `SubagentOrigin`、`ensure_embedded_subagent_*`、`heal_stale_embedded_subagents`、`has_legacy_studio_marker`、`parse_hosted_role_and_bot`、`SubagentMcpContext`、`SubagentBotPreset`、`families_snapshot_path` | 伪会话补丁与跨进程状态文件胶水整体归零（预计净删 1500+ 行） |
| `src/subagent_mcp.rs` | 2200+ 行直连 Sheepcote 的独立编排逻辑 | 替换为薄 `src/orchestrator_mcp.rs`（~200 行） |
| `crates/ewe-shell/sdk/agent.ts` | `SubagentOrigin`、`hasLegacyStudioMarker`、16 层父链递归推导 `sessionScopeOf` | `scope`、`thread_type`、`origin` 全部显式持久化 |
| `defaults/mods/conversation/index.tsx` | `renderSubagentReadonlyBar`、`renderSubagentContextBar`、`isEmbeddedReadOnly()` 隐藏 Composer 分支 | Chat Pane 只服务一等 Thread |
| `defaults/mods/conversation/inspector.tsx` | 整个文件（内嵌 268px Inspector） | 与 `defaults/mods/context/` 合并为统一 `defaults/mods/details/` |
| `defaults/mods/context/` | 整个旧 Mod | 并入 `defaults/mods/details/` |
| `defaults/mods/studio-topbar/` | 整个 38px 顶栏 Mod | 只保留 Sidebar + Workspace，导航与融合标题栏归位 |
| `defaults/mods/studio-statusbar/` | 整个 24px 底栏 Mod | 只保留 Sidebar + Workspace；连接态、活跃计数与全局 Stop 收口至 Sidebar 底部 |
| `defaults/layouts/studio.json` | 独立 Studio 布局副本 | 与 `defaults/layouts/main.json` 合二为一；`[Chat │ Studio]` 改为无感 Sidebar 模式切换，不再整树重载 |
| `defaults/mods/navigator/studio-sidebar.tsx` | `extractSubagentRows` 子代理树、`@ewe` 子会话强行提升特判 | 侧栏只列 Thread，子代理状态收敛为卡片胶囊 |
| `defaults/mods/navigator/index.tsx` | `.filter((s) => !s.parent_conversation_id)` | 主表已无伪子会话 |
| `defaults/mods/{activity,memory,toolbox,tasks}/index.tsx` | 各自内部复制粘贴的 `RIGHT_STACK_TABS` 硬编码头部 | Panel 头部 Tab 栏由 `workspace-side` 统一外壳渲染，各 Panel 回归纯内容组件 |
| `crates/ewe-shell/src/engine.rs` & `paths.rs` | `toolbox_hidden` 硬编码字段；旧 `REMOVED_DEMO_MODS` 补齐 `studio-topbar` / `studio-statusbar` / `context` | 由 `PanelSlot` 状态统一接管；升级旧用户配置时不残留已删 Mod |

---

## 4. 领域模型与状态机设计（`crates/ewe-core`）

### 4.1 Thread（主表只存一等会话）

持久化快照增加 `schema_version = 2`：启动读取旧版 `conversations.json` 且版本不匹配时，自动备份为 `conversations.v1.bak.json` 并干净初始化（避免升级崩溃）。

```rust
// crates/ewe-core/src/agent.rs

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    Chat,
    Studio,
}

/// 仅作为默认常量约定，绝不使用封闭 enum；任意新类型通过配置/Mod 直接扩展，0 行 Rust 改动
pub const THREAD_TYPE_CHAT: &str = "chat";
pub const THREAD_TYPE_PROJECT: &str = "project";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadOrigin {
    User,
    Spawned {
        parent_thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
    Promoted {
        parent_thread_id: String,
        subagent_run_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub scope: SessionScope,
    /// 开放的对话类型 ID（如 "chat" / "project" / "ewe" / "coordinator" / "artifacts" / "mod.research"）
    /// 对应 `layout.json` 中 `panel_slot.profiles`（或 Bot frontmatter 的 `workspace_side`）配方；核心层对其值零硬编码
    pub thread_type: String,
    /// 开放的运行时能力/状态标签（如 "has:artifacts"、"has:diff"），供类型配方中的条件引用求值
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability_tags: Vec<String>,
    pub origin: ThreadOrigin,           // 显式血缘，取代 parent_conversation_id + subagent_origin
    pub title: String,
    pub updated_at: u64,
    pub project_id: Option<String>,
    pub active_bot_tag: Option<String>,
    pub model_family: Option<String>,
    pub pinned_model: Option<String>,
    pub effort_override: Option<String>,
    pub last_model_provenance: Option<crate::model_families::ResolvedModelProvenance>,
    pub model: Option<String>,
    pub available_models: Vec<AgentModelOption>,
    pub effort: Option<String>,
    pub available_efforts: Vec<AgentEffortOption>,
    pub permission_mode: String,
    pub branch: Option<String>,
    /// 本 Thread 自身上下文窗口占用（绝不叠加 Subagent 上下文）
    pub context_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub context_window: Option<u64>,
    pub tokens_per_sec: Option<f32>,
    pub diff_added: u64,
    pub diff_removed: u64,
    pub concluded: bool,
    pub turn_state: Option<AgentTurnState>,
    /// 仅当本 Thread 回合被被动中断且仍有活跃 Hosted SubagentRun 时置 true，全部终态后自动唤醒
    pub awaiting_subagents_resume: bool,
    pub auto_resume_count: u8,
    pub active_turn_id: Option<String>,
    pub projected_seq: u64,
    pub session_projected_seq: u64,
    pub history_incomplete: bool,
    pub active_channel: Option<u32>,
    #[serde(skip)]
    pub session_channel: Option<u32>,
    pub backend_session_id: Option<String>,
    pub machine_id: Option<String>,
    pub profile_id: Option<String>,
    pub cwd: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub pending_permissions: Vec<PendingPermission>,
    /// 隶属于本 Thread 的全部一次性执行器（Hosted 与 Embedded 统一收口）
    pub subagent_runs: Vec<SubagentRun>,
}
```

### 4.2 SubagentRun（含用量与变更统计）

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentCarrier {
    Hosted {
        backend_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access: Option<String>,
        background: bool,
    },
    Embedded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
        can_cancel: bool,
        background: bool,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub diff_added: u64,
    pub diff_removed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRun {
    pub id: String,
    pub parent_turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub carrier: SubagentCarrier,
    pub state: AgentTurnState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provenance: Option<crate::model_families::ResolvedModelProvenance>,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub usage: SubagentUsage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_permissions: Vec<PendingPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_thread_id: Option<String>,
    /// 完整过程流（全局广播时剥离，仅 Subagents 面板按需拉取/订阅）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript: Vec<ChatMessage>,
}
```

**统计口径不变量**：
- **Context Window 进度条**：仅统计父 Thread 自身 `context_tokens / context_window`（不叠加 Subagent 上下文）。
- **总消耗核算（Details / Sidebar 统计）**：聚合「父 Thread + 其下 `Hosted` `SubagentRun.usage`」（`Embedded` 已由外部父进程计入，不重复累加）。

### 4.3 `ToolStep` 强类型跳转指针

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepLink {
    Thread { thread_id: String },
    Subagent { run_id: String },
}
```

### 4.4 本地路由索引、父子级联生命周期与 Worktree 归属

`AgentManager` 内部维护纯内存路由表（启动时从 `conversations` 与 `subagent_runs` 重建）：

```rust
enum BackendSessionRoute {
    Thread { conversation_id: String },
    Subagent { conversation_id: String, run_id: String },
}
```

| 触发事件 | 确定性行为 |
|---|---|
| **Sheepcote 推送任意通用事件** | 仅凭 `backend_session_id` 查 `BackendSessionRoute` 精准分流，零依赖 Sheepcote 侧任何 ewe 字段 |
| **父 Turn 被用户点击 Stop / Cancel** | 立即吊销该 Turn 签发的 Orchestrator Endpoint Token；**级联取消**本 Turn 启动的所有同步前景 `SubagentRun`（`background: false`）；`background: true` 的 Hosted Subagent 保留运行并在 UI 显式可见（用户可单独点停止） |
| **同步 `subagent_run` 等待中触发 `waiting_permission`** | 保持与 Orchestrator Endpoint 的等待通道存活（带周期心跳防超时），同步将审批上浮至 UI 四处；用户批准/拒绝后 Subagent 自动续跑至终态再返回摘要给父 LLM，避免假失败死锁 |
| **父 Thread 超时中断（`awaiting_subagents_resume`）** | 仅绑定当前 Thread 下仍活跃的 Hosted `SubagentRun`；全部终态后自动唤醒父 Thread；**绝不绑定非阻塞 `thread_spawn` 派发出的子 Thread** |
| **用户删除父 Thread** | 强制向 Sheepcote 取消该 Thread 下全部活跃 Hosted `SubagentRun` 并清理 `BackendSessionRoute`，防止孤儿 Session 空烧 Token |
| **一键 Promote（仅 Hosted）** | 原子新建 `Conversation`（`origin: Promoted`），复用 `backend_session_id`、继承 `cwd`（含 worktree 归属权）/ `project_id` / `transcript`，重绑 `BackendSessionRoute`，并在原 `SubagentRun` 写入 `promoted_thread_id` |
| **Worktree 归属（未 Promote）** | 保留 `SubagentRun.cwd` 显示在卡片与详情区，归父 Thread 审查合并后由流程清理 |
| **宿主崩溃/重启自愈** | 启动加载 `schema_version = 2` 快照时：所有非终态 `Embedded` Subagent 直接置为 `interrupted`；非终态 `Hosted` Subagent 向 Sheepcote 核查存活，失联则置为 `interrupted` 并清理悬空 `awaiting_subagents_resume`，绝不永久卡死 `running` |
| **Embedded 审批归属回落** | ACP `permission_request` 携带可匹配 `SubagentRun` 的关联 ID 时挂入 `subagent_runs[].pending_permissions`；若外部后端未带关联 ID，自动回落至父 `Conversation.pending_permissions`（四处告警与 Inbox 照常生效，不丢审批） |
| **终态 `transcript` 留存策略** | 运行中完整保留；终态固化 `summary`，单 `SubagentRun` 保留精简步骤与文本上限，单 Thread 保留最近 20 条详细回放、更早仅留元信息 + `summary` |

---

## 5. 编排控制面与 MCP 协议设计（Sheepcote 零 ewe 语义）

### 5.1 架构分层、`Orchestrator Endpoint` 与安全边界

废除 MCP 子进程直连 Sheepcote 的捷径，统一收口为 **「薄 stdio MCP → 独立常开 `Orchestrator Endpoint` → ewe 宿主裁定 → Sheepcote 纯通用 RPC」**：

```text
LLM (运行在 Worker 进程中)
  │  stdio JSON-RPC 2.0
  ▼
ewe orchestrator mcp（薄转发层，src/orchestrator_mcp.rs，~200 行）
  │  读取短期会话句柄文件（Unix 0600 / Windows 当前用户 ACL）
  ▼
Orchestrator Endpoint（宿主编排端点，独立于 DevTools 开关，随 AgentManager 生命周期常开）
  ├─ 传输层（已拍板）：127.0.0.1:0（OS 随机空闲端口）HTTP/1.1 JSON-RPC + 分块心跳流
  │   • 每 Turn 签发一次性 256-bit Bearer Token，写入 `state_dir/orchestrator/<turn_id>.json`（Unix 0600 / Windows 当前用户 ACL）；启动时清理历史残留句柄，Turn 结束即吊销并删文件
  ├─ 鉴权、深度与并发护栏：
  │   • Token 绑定 (parent_conversation_id, turn_id, caller_depth, child_max_access)
  │   • 严格保持 fail-closed 权限上限：@ewe/@coordinator 自身硬只读，但可按宿主签发的 child_max_access
  │     上限（受项目信任授权约束）派发 workspace 执行器；无上限或普通只读会话一律拒绝提权
  │   • 深度规则：0 = 用户根 Thread，1 = Spawned Thread / Subagent，2 = 叶子（零注入编排工具）
  │   • 并发与超时护栏：单 Thread 并发活跃 Subagent 上限默认 6；长等待心跳间隔 10s，无审批执行超时上限 30m（处于 `waiting_permission` 期间冻结超时计时）
  ├─ 调 Sheepcote 纯通用 RPC：
  │   agent.session_open(profile_id, cwd, access, parent_session_id, mcp_servers)
  │   ──▶ 零 ewe 语义字段！Sheepcote 协议零修改！
  ├─ 拿到 backend_session_id 后，先在 ewe 本地登记并建立 BackendSessionRoute 索引
  └─ 发起 agent.turn_start；后续事件由本地路由表精准回投
```

- **远端 Worker 边界**：当前阶段远端 SSH/Cloud Worker 因无法直连本机 `Orchestrator Endpoint`，默认不注入 `ewe-orchestrator` MCP（Fail-closed）；后续若需远端编排，通过 Sheepcote 通用控制隧道中继至宿主 `Orchestrator Endpoint`，接口语义完全不变且不污染 Sheepcote 协议。
- **Sheepcote 侧唯一改动**：`crates/ewe-bridges/src/sheepcote/daemon.rs` 受控子命令白名单更新为 `orchestrator mcp`（`ewe-orchestrator`）。

### 5.2 MCP 工具清单（无旧名别名）

`ewe-orchestrator` MCP 根据父会话角色与深度动态裁剪 `tools/list`：

| 工具组 | 工具名 | 核心参数 | 语义与行为 | 下发角色 |
|---|---|---|---|---|
| **Thread 组** | `thread_spawn` | `prompt`, `title`, `bot_tag?`, `model_family?`, `model?`, `effort?`, `cwd?`, `tool_call_id?` | 创建面向用户的独立完整 Thread，立即出现在 Sidebar，**非阻塞**返回 `{ thread_id, turn_id }` | `@ewe`（主工具）；`@coordinator`（可选，用于拆分独立长议题） |
| | `thread_message` | `thread_id`, `prompt`, `steer?` | 向已派发的子 Thread 补充指令或中途纠偏 | 持有 `thread_spawn` 的会话 |
| | `thread_cancel` | `thread_id`, `reason?` | 取消子 Thread 当前活跃回合 | 同上 |
| | `thread_status` | `thread_id` | 查询子 Thread 状态与最新摘要 | 同上 |
| **Subagent 组** | `subagent_run` | `prompt`, `role_label`, `title?`, `access?` (`read_only`\|`workspace`), `model_family?`, `model?`, `effort?`, `cwd?`, `background?`, `tool_call_id?` | 拉起隔离执行器并挂入父 Thread 的 `subagent_runs`；默认带心跳等待终态返回提炼摘要（`background: true` 立即返回 `{ run_id, state }`） | `@coordinator` 及具备编排能力的普通 Thread（depth=2 叶子零注入） |
| | `subagent_wait` | `run_id`, `timeout_ms?` | 等待后台 Subagent 终态并返回提炼摘要（`waiting_permission` 时立即返回状态） | 同上 |
| | `subagent_message` | `run_id`, `prompt`, `steer?` | 验收不达标时要求该 Subagent 返工/补齐证据 | 同上 |
| | `subagent_cancel` | `run_id`, `reason?` | 取消运行中的 Subagent | 同上 |

### 5.3 Bot 协作规范更新（`.agents/bots/`）
- **`.agents/bots/ewe.md`**：仅持有 `thread_*` 工具，分诊后一律用 `thread_spawn(bot_tag: "coordinator", title, prompt)` 非阻塞派发独立 Thread。
- **`.agents/bots/coordinator.md`**：持有 `subagent_*`（及按需 `thread_spawn`），侦察/规划/设计/开发/审查默认全部走 `subagent_run` 收口在当前 Workspace 内，仅拆分独立长期议题时才调用 `thread_spawn`。

---

## 6. 极简两栏 Workspace 布局、Desktop Header 融合与 `PanelSlot` 容器设计

### 6.1 宏观线框图：只保留 `Sidebar + Workspace`，Desktop 40px 顶部与系统标题栏融合

**彻底移除 `studio-topbar`（38px）与 `studio-statusbar`（24px）**，整窗体从顶到底只有最纯粹的两栏架构，右侧按重量拆分为「轻量 `Details` 抽屉（不切分顶栏）」与「重型 `workspace-side` 并行工作面（竖线贯穿 40px 顶栏直到底部）」：

```text
┌─────────────────────────┬──────────────────────────────────┬───────────────────────┐
│ ☰ [│] < >   [Chat│Stud] │ 搜索筛选栏改造 ···          [≡:] │ +  [Subagents(2)]     │ ◀ 40px 融合顶栏
│ (macOS左让交通灯)  drag  │ (drag-region)                    │     [⤢] [│●] [— □ ×]  │   TitleBarStyle::Hidden
├─────────────────────────┼──────────────────────────────────┴───────────────────────┤
│                         │  workspace-primary (flex: 1)     │ workspace-side (400px)│
│  + New                  │  • pane-chat (+ 内嵌可选 260px   │ 纯容器 PanelSlot      │
│  🔍 Search              │    Details 属性抽屉，不切顶栏)    │                       │
│  ✦ @ewe        (Studio) │  • pane-review  (Inbox/审批)     │ • 有激活 Panel 时：    │
│  📥 Inbox (3)           │  • pane-tasks   (断点恢复)       │   渲染当前对话类型     │
│  ⏱ Tasks · ⚙ System     │  • pane-system  (DevTools/系统)  │   专属并行工具面板     │
│                         │                                  │   (如 Subagents /     │
│  feat_fsbk ⌄ (按项目/   │  ┌─(居中最大阅读宽度 ~760px)──┐  │    Activity / Memory /│
│   搜索筛选栏改造    ···  │  │ [非阻断浮层告警卡(按需)]    │  │    Toolbox / Diff)    │
│     [● 2 agents]        │  │                             │  │                       │
│   接口鉴权重构           │  │ User / Assistant 消息流      │  │ • 未选 Panel 空态时：  │
│     waits on you (1)    │  │ ▸ Worked for 2m 10s · 1 err │  │   居中快捷启动器：     │
│                         │  │ ┌─────────────────────────┐ │  │   Subagents  Ctrl+1   │
│  pi-chameleon ⌄         │  │ │ ⚙ Developer · coding    │ │  │   Memory     Ctrl+2   │
│   上次合并冲突原因       │  │ │   running · 18s  [查看] │ │  │   Toolbox    Ctrl+3   │
│                         │  │ └─────────────────────────┘ │  │   ... (按配方列出)     │
│                         │  ├─────────────────────────────┤  │                       │
│                         │  │ + Type / for commands   [↑] │  │                       │
│                         │  └─────────────────────────────┘  │                       │
│  ─────────────────────  │  📁 repo · 💻 Local · 🌿 branch  │  claude · High · ⇄    │ ◀ Composer下方内联环境条
│  ● local · 3 active [■] │                                  │                       │
└─────────────────────────┴──────────────────────────────────┴───────────────────────┘
```

### 6.2 Desktop 5 态零跳动 Header 融合方案（基于 NSH 0.10.1 原生能力）

经核查 `nsh-core-0.10.1` 与 `nsh-platform-windows` / `nsh-platform-macos` 源码，NSH 已原生内置完整的跨平台隐藏标题栏融合支持：

1. **宿主窗口声明（`crates/ewe-platform/src/desktop/`）**：
   - 主窗口启用 `TitleBarOptions { style: TitleBarStyle::Hidden, height: Some(px(40.0)), controls: TitleBarControls::System }`；
   - **Windows 10/11**：自动接管 `WM_NCCALCSIZE` / `WM_NCHITTEST`，右上角叠加绘制遵循亮暗主题的原生 Win11 Caption Buttons，完整支持 Snap Layouts；
   - **macOS**：内容区延伸至全窗口高度，左上角原生展示交通灯按钮；
   - **Web 端**：安全区自动为 `{ top: 0, left: 0, right: 0 }`，同一套 40px Header 组件零条件分支复用。
2. **原生窗口拖拽区（`desktop={{ windowDrag }}`）**：
   - 经核查 `nsh-core-0.10.1/src/ops.rs:4384`，NSH TSX 正确属性为 **`desktop={{ windowDrag: true }}`**（所有 40px 顶栏背景）与 **`desktop={{ windowDrag: false }}`**（所有可点击按钮/Tab/胶囊/输入框）；`crates/ewe-shell/sdk/` 的 `View` 组件需确保完整透传 `desktop` prop 至底层 NSH 节点。
   - 双击顶栏空白处最大化/还原，右键呼出系统窗口菜单；Web 端忽略 `desktop` prop 且固定下发 `windowChromeInset = { left: 0, right: 0, height: 40 }`。
3. **左上角全局导航组（`WindowNavCluster`）零跳动原地锚定 + 折叠态状态圆点**：
   - 共享的左端 4 键 **`☰`（菜单）· `[│]`（展开/收起 Sidebar）· `<`（后退）· `>`（前进）**（macOS 下紧排在交通灯右侧 `left ≈ 78pt` 处）在 Sidebar 展开与隐藏时保持**像素级相同的屏幕 X 坐标**，杜绝界面跳动；
   - 当 Sidebar 折叠隐藏时，`[│]` 图标右上角自动承载后台状态圆点（`[│]•`）：有任意后台 Thread 或 Subagent 处于 `waiting_permission` 时亮**琥珀色圆点**，有活跃运行或新完成更新时亮**强调色圆点**，确保收起侧栏不漏审、不漏通知。
4. **完整 5 态桌面融合顶栏矩阵**（宿主经 `v1.window.chrome.changed` 实时分配贴边安全区 `windowChromeInset.{left, right}`）：

| 窗口状态 | 左上 40px | 中间 40px | 右上 40px |
|---|---|---|---|
| **A. 仅 Sidebar** | `☰ [│] < >` … `[Chat│Studio]` | `标题 ···` + `drag` | `[≡: Details] [│ Side] [— □ ×]` |
| **B. + 轻量 Details 抽屉** | 同上 | 同上（**不切分顶栏**） | `[≡: Details●] [│ Side] [— □ ×]` |
| **C. + 重型 Side Pane** | 同上 | `标题 ···` … `[≡:]` `│` `+` + Tabs … | `[⤢] [│ Side●] [— □ ×]` |
| **D. Sidebar 隐藏 + Side Pane** | `☰ [│]• < >` 原地无跳动 | `标题 ···` … `[≡:]` `│` `+` + Tabs … | `[⤢] [│ Side●] [— □ ×]` |
| **E. Side Pane 铺满 Workspace** | Sidebar 展开/隐藏各自原地保持 | `+` + 动态 Panel Tabs + `drag` | `[⤡] [│ Side●] [— □ ×]` |

### 6.3 双右侧抽屉分层与 `workspace-side` 纯容器机制

#### 1) 轻量 `Details` 属性抽屉 vs 重型 `workspace-side` 并行工作面
- **轻量 `Details` 抽屉（`defaults/mods/details/`，~260px，由 `[≡:]` 按钮开关）**：
  - 属于当前 Thread 的静态环境/属性抽屉，展开在 `workspace-primary` 的 40px Header **下方**（不切分顶栏、不铺满 Workspace）；
  - 内容极度克制：`Environment`（Local/Worker、目录、分支、Instructions / `AGENTS.md`、Memory 快捷入口、Model Provenance 与父自身 Context 用量）、`Changes` 汇总（`+added -removed`）及 Active Subagents 摘要（点击直接展开重型 `workspace-side` 的 `Subagents`）。
- **重型 `workspace-side` 并行工作面（`PanelSlot`，~360–420px，由 `[│]` 按钮开关）**：
  - 竖向分割线**贯穿顶部 40px Header 直到底部**；`ewe-shell` 在编译 `effective_layout` 时将其展开为标准布局子树：
    ```text
    Column (id: "workspace-side", size: 400px 或 expanded 时铺满 expandTarget)
     ├─ Block (height: 40px, mod: "frame/panel-header")  // 左 [+] + 已打开 Tabs + drag；右 [⤢/⤡] + [│●] + 右侧安全区
     └─ Stack (flex: 1)                                  // 空态启动器 或 按 ThreadType 配方动态挂载的 Panel Mods
    ```
  - 桌面与 Web 渲染器**零新增原生 UI 绘制代码**，完全复用现有 `Column` / `Stack` / `Block` 管线与 `theme()`；
  - **空态即快捷启动页**：当用户点 `[│]` 打开 `workspace-side` 但尚未选中具体 Panel（或关闭了所有 Tab）时，内容区居中展示当前 `thread_type` 配方中所有可用 Panel 的图标、名称与快捷键列表，一键启动。

#### 2) 正向组合模型：Panel 是纯粹可复用积木，由实际对话类型引用组合
**绝不在 Panel 里反写自己归属哪些对话类型**——依赖方向严格保持单向：`ThreadType 配方 → Panel Mod`。

- **Panel Mod（`defaults/mods/<id>/mod.json`）只声明自身元信息与能力，对对话类型零感知**：
  ```json
  {
    "id": "subagent-pane",
    "name": "Subagents",
    "version": "0.1.0",
    "panel": {
      "title": "Subagents",
      "icon": "layers",
      "shortcut": "mod+shift+a",
      "expandable": true
    }
  }
  ```
  - `expandable`（默认 `true` 用于并行工作面 Panel，如 `subagent-pane`、`activity`、`memory`、`toolbox`、`artifact-preview`、未来 `changes`/`files`/`terminal`/`preview`；无需全屏的面板可显式设为 `false`）。

- **零新增目录，直接收口在 `layout.json` 的 `panel_slot.profiles` 与 Bot frontmatter（唯一真相源，正向引用所需 Panels，0 行 Rust 改动）**：
  - **通用对话类型（`default` / `project` / `ewe` / `coordinator` / `artifacts` 等）**：直接写在 `defaults/layouts/{studio,main}.json` 的 `workspace-side` 节点 `profiles` 中，天然复用现有布局校验、热重载、用户覆写与 `last_good` 回滚机制；
  - **Bot 驱动的对话类型（如 `.agents/bots/analyst.md`）**：`crates/ewe-core/src/bot.rs` 引入轻量标准 YAML 解析库（`serde_yml`）升级 frontmatter 解析，完整支持嵌套 `workspace_side` 声明（新增带专属工作面的 Bot 连 `main.json` 都不用改）：
    ```yaml
    ---
    name: analyst
    workspace_side:
      default_open: true
      default_panel: sql-charts
      panels:
        - mod: sql-charts
        - mod: subagent-pane
          when: hasSubagents
    ---
    ```
  - **三级解析优先级**：当前激活 Bot frontmatter `workspace_side`（若有） > 当前 `main.json` 中 `panel_slot.profiles[thread.thread_type]` > `panel_slot.profiles["default"]`；
  - **`ewe-shell` ↔ `ewe-core` 联动桥接（`WorkspaceContextSnapshot`）**：`LayoutEngine` 保持不直接持有 `AgentManager` 引用；由平台宿主（Desktop / Web）在 `AgentManager` 状态变化或窗口尺寸变化时调用 `LayoutEngine::update_workspace_context(WorkspaceContextSnapshot { active_conversation_id, thread_type, active_bot_tag, has_subagents, capability_tags, bot_workspace_side, viewport_width })`，触发 `PanelSlot` 重新编译展开并广播 `v1.workspace.panels.changed`；
  - **`ewe-devtools` 自进化草稿原生对接 `PanelSlot`**：`crates/ewe-shell/src/draft.rs` 与 `crates/ewe-devtools` 的默认目标槽位从硬编码 `"toolbox"` 升级为原生支持 `PanelSlot("workspace-side")`——草稿作为临时 Panel 注入 `workspace-side` 隔离预览与验收，用户确认启用后自动写入用户配置布局的 `panel_slot.profiles`；
  - **Panel 引用项字段**：`{ mod, id?, title?, shortcut?, when?, props? }`——支持省略 `when`（常驻）、`"hasSubagents"`、`"tag:<name>"`、`"onDemand"`，并允许不同类型向同一 Panel（如 `memory`）传入不同 `props`；
  - **Panel 组件契约**：纯内容 NSH Mod，不画 40px 顶栏，通过 `useWorkspacePanel(slotId, panelId)` 订阅 `{ conversationId, payload, expanded }`（支持在 400px 侧栏上下排与铺满 `expanded: true` 时双栏自适应排版）；空态自动挂载内置 `frame/panel-launcher`；
  - **新建 Thread 时的 `thread_type` 确定链**（零硬编码）：显式传入 `thread_type` > 所选 Bot frontmatter 声明的 `thread_type`（或 Bot `name`）> 绑定了 `project_id`/`cwd` 时默认 `"project"` > 兜底 `"chat"`；
  - **Active Surface 联动**：切至非 Chat 主视图（`pane-review` / `pane-tasks` / `pane-system`）时，`workspace-side` 与 `Details` 抽屉默认自动隐藏并退出 `expanded`（除非该 Surface 自身配置了 `profiles` 项）；切回 `pane-chat` 时自动恢复原 Thread 记忆态。

#### 3) 铺满 Workspace（`expanded`）、抽屉共存断点与切换记忆规则
- **铺满（`expanded`）与安全回落**：
  - 点击 `workspace-side` Header 上的 `⤢`（或快捷键）开启 `expanded: true` 时，`workspace-side` 占满整个 `workspace` 矩形（抑制同级 `workspace-primary`，左侧 Sidebar 保持原展开/隐藏状态不变；若 Sidebar 隐藏则左上角 `WindowNavCluster` 原地保留）；点击 `⤡` 或 `Esc` 立即还原；
  - 切到 `expandable: false` 的 Panel、或从 Sidebar 切去其他 Thread / `Review` / `Tasks` / `System` 时自动退出 `expanded`；
- **自适应宽度断点（已拍板）**：
  - **`viewport_width ≥ 1360px`（宽屏）**：允许轻量 `Details` 抽屉（260px）与重型 `workspace-side`（400px）同时展开并存；
  - **`960px ≤ viewport_width < 1360px`（常见笔记本屏）**：`Details` 与 `workspace-side` **自动互斥**（打开其一自动收起另一者），保证 Chat 主区始终拥有充裕阅读宽度；
  - **`viewport_width < 960px`（窄屏）**：打开 `workspace-side` 或 `Details` 自动以覆盖整个 `workspace` 方式呈现，避免压扁主聊天区。
- **状态记忆**：按 `conversationId`（回落至对应 `panel_slot.profiles` 或 Bot frontmatter 的 `defaultPanel` / `defaultOpen`）记忆 `activePanelId`、`open` 及 `detailsOpen` 状态（`expanded` 保持瞬态不跨会话持久化）。未登记的新 `thread_type` 自动安全回落至 `profiles["default"]`。

### 6.4 单一统一默认布局定义（`defaults/layouts/main.json`，合并原 `studio.json`）

合并原 `main.json` 与 `studio.json` 为**唯一默认布局 `defaults/layouts/main.json`**。顶栏 `[Chat │ Studio]` 分段胶囊**只切换 Sidebar 视图模式与新建对话默认 `scope`**，不再触发 `layout.switch` 整树重建——彻底消除切换闪烁、滚动位置重置与未发送草稿丢失（`layout.switch` 能力仍保留供用户自定义布局使用）。

```json
{
  "name": "main",
  "title": "ewe",
  "options": {
    "compactNavigator": {
      "kind": "switch",
      "label": "紧凑导航栏",
      "default": false,
      "set": { "navigator": { "size": { "px": 220 } } }
    }
  },
  "root": {
    "type": "row",
    "id": "app-root",
    "flex": 1,
    "resizable": true,
    "background": "background",
    "children": [
      {
        "type": "block",
        "id": "navigator",
        "size": { "px": 264 },
        "hidden": false,
        "background": "chrome",
        "content": {
          "mod": "navigator",
          "props": {
            "primaryStackId": "workspace-primary",
            "sideSlotId": "workspace-side"
          }
        }
      },
      {
        "type": "row",
        "id": "workspace",
        "flex": 1,
        "resizable": true,
        "background": "background",
        "children": [
          {
            "type": "stack",
            "id": "workspace-primary",
            "flex": 1,
            "background": "background",
            "active": "pane-chat",
            "children": [
              {
                "type": "block",
                "id": "pane-chat",
                "flex": 1,
                "background": "background",
                "content": {
                  "mod": "conversation",
                  "props": { "sideSlotId": "workspace-side" }
                }
              },
              {
                "type": "block",
                "id": "pane-review",
                "flex": 1,
                "background": "background",
                "content": {
                  "mod": "review",
                  "props": { "primaryStackId": "workspace-primary", "sideSlotId": "workspace-side" }
                }
              },
              {
                "type": "block",
                "id": "pane-tasks",
                "flex": 1,
                "background": "background",
                "content": {
                  "mod": "tasks",
                  "props": { "embedded": false, "primaryStackId": "workspace-primary" }
                }
              },
              {
                "type": "block",
                "id": "pane-system",
                "flex": 1,
                "background": "background",
                "content": {
                  "mod": "frame/devtools",
                  "props": { "embedded": false, "surface": true, "primaryStackId": "workspace-primary" }
                }
              }
            ]
          },
          {
            "type": "panel_slot",
            "id": "workspace-side",
            "slot": "workspace-side",
            "expandTarget": "workspace",
            "size": { "px": 400 },
            "hidden": true,
            "background": "background",
            "profiles": {
              "default": {
                "defaultOpen": false,
                "panels": [
                  { "mod": "subagent-pane", "when": "hasSubagents" },
                  { "mod": "toolbox" }
                ]
              },
              "ewe": {
                "defaultOpen": true,
                "defaultPanel": "activity",
                "panels": [
                  { "mod": "activity" },
                  { "mod": "memory", "props": { "scope": "ewe" } },
                  { "mod": "toolbox" }
                ]
              },
              "coordinator": {
                "defaultOpen": false,
                "defaultPanel": "subagent-pane",
                "panels": [
                  { "mod": "subagent-pane" },
                  { "mod": "memory" },
                  { "mod": "toolbox" }
                ]
              },
              "project": {
                "defaultOpen": false,
                "defaultPanel": "subagent-pane",
                "panels": [
                  { "mod": "subagent-pane", "when": "hasSubagents" },
                  { "mod": "memory", "props": { "scope": "project" } },
                  { "mod": "toolbox" }
                ]
              }
            }
          }
        ]
      }
    ]
  }
}
```

### 6.5 核心视图交互规范

1. **Sidebar（`defaults/mods/navigator/`）**：
   - **顶部 40px 融合顶栏**：左端渲染共享 `WindowNavCluster`（`☰` · `[│]` · `<` `>` 历史前进/后退，按 `windowChromeInset.left` 避让 macOS 交通灯），右端放置紧凑 **`[Chat │ Studio]` 双态分段胶囊**（带另一模式待审/活跃提醒圆点），空白区 `windowDrag`；
   - **轻量化顶部单行入口**：`+ New`、`Search`、`@ewe`（Studio）、`Inbox`（带待审计数）、`Tasks`、`System` 等统一单行图标 + 文字，去除笨重边框与色块；
   - **极简分组 Thread 列表**：只列一等 `Thread`，Chat 模式下按 Project / 仓库折叠分组，Studio 模式下按 `IN FLIGHT` / `CONCLUDED` 分组；默认单行标题（hover 现 `···`），仅对活跃/待审/含运行中 Subagent 的条目呈现琥珀色 `waits on you` 或 `● 2 agents` 胶囊（点击直接展开右侧 `subagent-pane`）；
   - **极简底脚一行**：连接态（`local/worker`）· 总活跃数 · 全局 Stop · 设置入口（彻底替代原 24px 通栏底栏）。
2. **Chat Pane（`defaults/mods/conversation/`）**：
   - **顶部 40px 融合顶栏**：Sidebar 隐藏时左端原地显示 `WindowNavCluster`（含 `[│]•` 后台状态圆点），接 `会话标题 ···` + `drag` 空白；右端固定放 **`[≡:]`（轻量 Details 抽屉开关）**，且在 `workspace-side` 折叠时紧接 **`[│]`（并行工作面开关）** 与 Windows 三键安全区；
   - **内联轻量 `Details` 抽屉（~260px）**：由 `[≡:]` 控制在 40px Header 下方平滑滑出（复用 `defaults/mods/details/` 组件），展示 Environment / 分支 / Instructions / Memory 入口 / Context 用量 / Changes 汇总；
   - **消息流体验升级**：居中最大阅读宽度（~760px）+ 顶部非阻断式浮层告警卡（连接异常/回退提示，含可折叠 `> Details` 与操作按钮）；长执行过程支持 `Worked for ... >` 极简折叠汇总行与 `Session was interrupted / Try again` 恢复卡片；`ToolStep` 按 `step.link` 分流为 **Subagent Run Card**（含内联审批按钮与「查看过程」唤起右侧 `subagent-pane`）与 **Thread Dispatch Card**（跳转子 Thread）；
   - **Composer 下方 24px 内联 Thread 环境条**：左端 `📁 项目目录` · `💻 Local/Worker` · `🌿 分支名`，右端 `模型名` · `Effort` · 权限开关，与输入框焦点自然融为一体。
3. **Subagents Pane（`defaults/mods/subagent-pane/`）**：
   - 作为纯内容 Panel 挂载在 `workspace-side` 内，支持点击顶栏 `⤢` 铺满整个 `workspace` 深度排查；
   - 展示运行列表、流式过程、worktree `cwd` 标记、`usage/diff`、停止、内联审批及 Hosted 专属 **「转为独立 Thread」**。
4. **Inbox / Review（`defaults/mods/review/`）**：
   - 统一聚合所有 `thread.pending_permissions` + `thread.subagent_runs[].pending_permissions`（带父 Thread 标题与 Subagent 角色标签），操作分别调用 `v1.agent.approve` 或 `v1.agent.subagent.approve`。
5. **顶栏全局控件与默认快捷键（`defaults/keys.json`）**：
   - **`☰` 应用菜单**（Desktop / Web 统一）：新建 Thread、命令面板（`Mod+K`）、切换亮/暗主题、设置、重载配置、打开 System / DevTools；
   - **`<` / `>` 浏览历史栈**：仅记录「Thread 切换」与「主 Surface（Chat / Inbox / Tasks / System）切换」（不记录右侧 Tab 切换），栈深度上限 `50`，删除 Thread 时自动剔除失效项；
   - **默认快捷键**：`Mod+B`（展开/收起 Sidebar）、`Mod+Shift+D`（轻量 `Details` 抽屉）、`Mod+\`（重型 `workspace-side` 开关）、`Mod+Shift+Enter`（`workspace-side` 铺满/还原，`Esc` 退出铺满）、`Alt+Left` / `Alt+Right`（后退/前进）。

---

## 7. `ewe-shell` 职责收口与 `desktop` / `web` 平台层收薄架构

### 7.1 现状诊断：双端平台层过厚且高度重复
当前 `crates/ewe-platform/src/desktop/`（4424 行）与 `crates/ewe-platform/src/web/`（4650 行）承载了大量本应跨端唯一的壳层逻辑，导致每加一个新能力都要在 Desktop 和 Web 各写一遍：
- **Mod 发现、路径安全校验、源码指纹、诊断构造、构建调度与版本缓存**：`desktop/mod_registry.rs`（660 行）与 `web/mods.rs`（611 行）几乎镜像重复；
- **Mod 启动参数注入、副本级方法拦截（`v1.snapshot.read`/`v1.storage.*`/`v1.command.next`）、权限门控、脱敏状态广播与 `Observations` 埋点**：`desktop/bridge.rs`（562 行）与 `web/mod.rs`（`send_full_state` / `dispatch_ws_call` / `get_or_open_copy_storage` ~450 行）两套独立维护；
- 若把本次新增的 `PanelSlot` 联动、5 态 `windowChromeInset` 计算、三段视口断点、导航历史栈再放进 `ewe-platform`，双端漂移只会进一步扩大。

### 7.2 收薄后的三层职责边界

```text
crates/ewe-core       纯领域内核（Thread/Subagent 状态机、Bot YAML、Project、Memory、HostRegistry、Orchestrator Endpoint）
       ▲
crates/ewe-shell      完整应用壳层与跨端统一网关（单一事实源，零平台依赖）
  ├─ engine / layout  ShellEngine、PanelSlot 编译展开与 profiles 解析、expandTarget 铺满、WorkspaceContextSnapshot
  ├─ chrome           5 态融合顶栏贴边安全区分配、WindowNavCluster 归属、三段视口断点（≥1360 / <1360 / <960）
  ├─ workspace        50 步 < / > 浏览历史栈、Chat|Studio Sidebar 模式记忆、Details 互斥状态
  ├─ mods::catalog    统一 ModCatalog（目录发现、路径校验、指纹/版本追踪、Bundle/NshPkg 调度、Observations 埋点）
  ├─ gateway          统一 ModSessionGateway（launch_params 构造、副本级 RPC 权限裁决/存储/快照/转发、
  │                   按 Mod 权限范围脱敏的状态事件帧生成器、领域变更联动协调器）
  └─ module           ShellModule（所有 v1.layout.* / v1.workspace.* / v1.theme.* 一次注册进 HostRegistry）
       ▲
crates/ewe-platform   超薄平台适配层（只做 OS / 传输协议翻译，零业务状态机）
  ├─ desktop/         ① 创建 NSH 窗口（TitleBarStyle::Hidden）并上报原始 title_bar_insets + viewport_width
  │                   ② 将 ShellEngine::effective_layout() 渲染为 NSH 树并托管 HostChannel 管道转发
  │                   ③ 仅保留 .nshpkg 签名产物落盘与 OS 原生能力桥接
  └─ web/             ① Axum HTTP/WS 服务、鉴权与 CSP 安全边界
                      ② 静态资源（assets/web/）与 NSH WASM 分发、按需吐出 ModCatalog JS bundle bytes
                      ③ 将 WS 帧与浏览器 viewport_width 透传给 ModSessionGateway / ShellEngine
```

### 7.3 五项关键上收落点
1. **`ewe-shell::mods::catalog::ModCatalog`**：吸收 `desktop/mod_registry.rs` 与 `web/mods.rs` 的公共骨架（`validate_segment`、路径规范化、源码指纹、`build_diagnostic`、缓存版本递增与 `Observations` 上报）；Desktop 仅保留 `.nshpkg` 落盘适配器，Web 仅保留 JS bundle 字节输出，合计消除 ~900 行重复代码。
2. **`ewe-shell::gateway::ModSessionGateway`**：吸收 `desktop/bridge.rs` 与 `web/mod.rs` 的副本级桥接逻辑——对外仅暴露 3 个纯接口：
   - `launch_params(block_id, block_props)` → 统一注入 `__ewe_theme`、`windowChromeInset`、`panelContext`；
   - `initial_events(approved_methods)` / `dirty_events(topics, approved_methods)` → 统一产出标准 `(event_name, Value)` 帧列表（含 `uses_redacted_agent_projection` 脱敏与 `SubagentRunSummary` 裁剪）；
   - `dispatch_call(copy_ctx, method, params)` → 一站式完成 `is_host_method_allowed` 鉴权、副本级 `v1.snapshot.read` / `v1.storage.*` / `v1.command.next` 路由、`HostRegistry` 转发及 `Observations` 计时记录。
3. **`ewe-shell::chrome::WindowChromeState`**：Desktop 只汇报两个原始系统参数（`platform_title_bar_insets: { left, right, height }`、`viewport_width`），Web 只汇报 `viewport_width`（系统 insets 恒为 0）；`ewe-shell` 统一算出每个贴边 Block 的 `insetsByBlockId`、`navOwnerBlockId`、三段视口断点与 `Details` 互斥裁决，双端行为 100% 一致且可纯 Rust 单测。
4. **`ewe-shell::workspace` & `ShellModule`**：所有 `v1.workspace.panel.*`、`v1.workspace.history.go` 与 `v1.window.chrome.get` 均在 `ewe-shell::module` 一次注册进 `HostRegistry`，Desktop 和 Web **零新增 RPC 路由代码**。
5. **领域变更协调上收**：`AgentManager` 变更 → 构造 `WorkspaceContextSnapshot` 推入 `ShellEngine` → 触发 `PanelSlot` / `WindowChrome` 重算 → 由 `ModSessionGateway` 产出增量事件广播给所有已连接传输端（Desktop `HostChannel` 池与 Web `WebSocket` 池共享同一条通知链）。

---

## 8. Host RPC、能力白名单与前端 SDK 契约

> 所有新增 RPC 均在 **`ewe-core` / `ewe-shell::module` 一次性注册进共享 `HostRegistry`**，经 `ewe-shell::gateway::ModSessionGateway` 自动贯通 Desktop 与 Web 双端，并同步更新 `crates/ewe-shell/src/draft.rs` 能力白名单（`classify_host_capability`）。

| 接口 / 事件 | 载荷 | 说明 |
|---|---|---|
| `v1.agent.changed`（事件） | `Conversation` 内仅携带轻量 `subagent_runs: SubagentRunSummary[]`（**不含 `transcript`**） | 侧栏、消息卡片、Inbox、折叠态圆点零开销订阅 |
| `v1.agent.subagent.get`（RPC） | `{ conversationId, runId }` → `SubagentRun`（含完整 `transcript`） | `Subagents` 面板选中某项时按需拉取 |
| `v1.agent.subagent.changed`（事件） | `{ conversationId, runId, run / delta }` | 仅由挂载的 `Subagents` 面板订阅并节流渲染 |
| `v1.agent.subagent.cancel`（RPC） | `{ conversationId, runId, reason? }` | 按 `carrier` 分发至 Sheepcote 或 ACP 定向取消 |
| `v1.agent.subagent.approve`（RPC） | `{ conversationId, runId, requestId, decision }` | 按 `carrier` 分发至独立 session 或父通道透传审批 |
| `v1.agent.subagent.promote`（RPC） | `{ conversationId, runId }` → `AgentState` | 仅 Hosted 可用；原子升级为左侧栏一等 Thread |
| `v1.workspace.panels.list`（RPC） | `{ slot, conversationId? }` → `{ panels, openTabs, activePanelId, open, expanded, canExpand }` | 查询当前 Surface & `thread_type` 配方解析出的可用 Panel、已打开 Tab 与容器状态 |
| `v1.workspace.panel.open`（RPC） | `{ slot, panelId?, payload?, expanded? }` | 幂等展开容器；指定 `panelId` 时切换并透传载荷，省略时展开至空态快捷启动器或恢复上次 Tab |
| `v1.workspace.panel.expand`（RPC） | `{ slot, expanded: boolean }` | 切换当前可展开 Panel 的「铺满整个 Workspace / 还原分栏」 |
| `v1.workspace.panel.close`（RPC） | `{ slot, panelId? }` | 指定 `panelId` 时关闭单个 Tab（全关后回落至空态启动器）；省略时收起整个容器并重置 `expanded = false` |
| `v1.workspace.panels.changed`（事件） | `{ slot, conversationId, panels, openTabs, activePanelId, open, expanded, canExpand, payload? }` | 切 Thread / 切 Surface / 切铺满态 / Tab 变更时刷新 |
| `v1.workspace.history.go`（RPC） | `{ delta: -1 \| 1 }` | 驱动顶栏 `<` / `>` 会话与主视图浏览历史前进/后退 |
| `v1.window.chrome.changed`（事件） | `{ insetsByBlockId: Record<string, { left: number, right: number, height: number }>, sidebarHidden: boolean, sideOpen: boolean }` | Desktop 端布局显隐变化时动态更新各贴边 40px Header 的系统安全区与 `WindowNavCluster` 归属 |

---

## 9. 分阶段实施计划与验收矩阵

### Phase 1：核心领域模型重建、`ewe-shell` 职责收口与平台层收薄、`Orchestrator Endpoint` 与 Desktop Header 融合
- **`crates/ewe-core/src/{agent.rs, bot.rs}`**：引入 `serde_yml` 升级 Bot frontmatter 解析支持嵌套 `workspace_side`；落地开放 `thread_type: String` + `capability_tags`、`ThreadOrigin`、`SubagentCarrier`、`SubagentRun`（含 `usage`/`diff`）、`SubagentRunSummary`、`StepLink`、`schema_version = 2` 自动备份升级、`BackendSessionRoute`、父子级联取消、审批心跳与重启自愈、`v1.agent.subagent.*` RPC 及独立常开 `Orchestrator Endpoint`（`127.0.0.1:0` + 一次性 256-bit Bearer Token + 分块心跳 + `child_max_access` fail-closed + 深度/并发护栏）；删除 1500+ 行旧伪会话与同步文件胶水。
- **`crates/ewe-shell/src/{layout.rs, engine.rs, chrome.rs, workspace.rs, gateway.rs, mods/catalog.rs, module.rs, draft.rs, paths.rs, mods/builder.rs}`**：
  - 上收公共壳层能力：落地 `ModCatalog`（统一 Mod 发现/校验/指纹/构建/缓存）与 `ModSessionGateway`（统一 `launch_params`、副本级 RPC 鉴权/路由/存储、脱敏状态事件帧生成与 `Observations` 埋点）；
  - 落地 `LayoutNode::PanelSlot`（内置 `profiles` 映射）与编译展开（`Column[HeaderBlock(40px) + DynamicStack(含空态 panel-launcher)]`）、`expandTarget` 铺满求值、`WorkspaceContextSnapshot` 联动、`chrome.rs`（5 态贴边安全区 + `WindowNavCluster` 归属 + 三段视口断点 `≥1360` / `<1360` 互斥 / `<960` 覆盖）、`workspace.rs`（50 步 `<`/`>` 历史栈 + `Chat|Studio` 模式状态）、`ModManifest.panel`（仅声明 `title`/`icon`/`shortcut`/`expandable`）；
  - 在 `ShellModule` 一次注册 `v1.workspace.panel.*`、`v1.workspace.history.go`、幂等 `layout.{show, hide}` 并更新 `classify_host_capability` 白名单；移除 `toolbox_hidden` 硬编码并将 `draft.rs` / `ewe-devtools` 升级为原生对接 `PanelSlot("workspace-side")`；更新 `REMOVED_DEMO_MODS`。
- **`crates/ewe-platform/src/{desktop/, web/}`（显著收薄）**：
  - 删除 `desktop/mod_registry.rs`、`desktop/bridge.rs` 与 `web/mods.rs`、`web/mod.rs` 中已上收至 `ModCatalog` / `ModSessionGateway` 的重复代码（目标净减 1200+ 行平台层重复逻辑）；
  - Desktop 端启用 `TitleBarStyle::Hidden`（`height: 40`, `controls: System`），仅上报原始 `title_bar_insets` 与 `viewport_width` 并透传 `desktop={{ windowDrag }}`；
  - Web 端仅保留 HTTP/WS/CSP/WASM 静态分发与 `viewport_width` 上报，所有 RPC 与状态帧透传至 `ewe-shell::gateway`。
- **`crates/ewe-shell/sdk/`**：更新 TS SDK（含 `useWorkspacePanel` Hook 与 `View` 的 `desktop` prop 透传）与声明生成。
- **验收**：`cargo test -p ewe-core -p ewe-shell -p ewe-devtools -p ewe-platform` 全绿（覆盖路由、重启自愈、级联取消、权限上限 fail-closed、并发与深度护栏、Promote、Bot YAML `workspace_side` 与 `panel_slot.profiles` 解析、`PanelSlot` 展开与铺满几何求值、`ModCatalog` 与 `ModSessionGateway` 跨端一致单测、`chrome.rs` 5 态安全区与三段断点单测及 `ewe-devtools` `PanelSlot` 草稿闭环单测）。

### Phase 2：单一统一默认布局、5 态融合 Header 与 UI 全面切换
- 新建 `defaults/frame/panel-header/`（40px 统一容器 Header：左 `+` + Tabs，右 `[⤢/⤡]` + `[│●]` + 右侧安全区）、`defaults/frame/panel-launcher/`（空态居中快捷启动页）、`defaults/mods/subagent-pane/`、`defaults/mods/details/`（轻量 260px 属性抽屉）及共享 `WindowNavCluster`（`☰ [│]• < >` 原地锚定）；
- 删除 `defaults/layouts/studio.json`、`defaults/mods/conversation/inspector.tsx`、`defaults/mods/context/`、`defaults/mods/studio-topbar/`、`defaults/mods/studio-statusbar/`，以及各右侧 Mod 内部重复的 `RIGHT_STACK_TABS`；
- 重构唯一默认布局 `defaults/layouts/main.json` 为纯粹两栏 `Sidebar + Workspace`（含完整 `workspace-primary` Stack 与 `workspace-side` `profiles`），同步更新 `defaults/keys.json` 快捷键；
- 升级 `navigator`（40px 融合顶栏 + `[Chat│Studio]` 无感模式切换胶囊 + 轻量单行入口 + 分组折叠 Thread 列表 + 极简底脚状态）、`conversation`（40px 融合顶栏 + 轻量 `Details` 抽屉 + 非阻断浮层告警 + `Worked for ... >` 折叠行 + Composer 下方 24px 内联环境条）、`review`（聚合 Thread + Subagent 审批），并同步升级 `--mock` 离线夹具涵盖多种 `thread_type` 与完整 Subagent 状态。
- **验收**：
  - `cargo test -p ewe-platform --features web compiles_all_shipped_mods_and_frames_for_web` 通过；
  - Desktop 与 Web 双端 `--dev-defaults` 按 `ui-inspect` 验收：亮/暗主题、5 态融合顶栏（Sidebar 折叠零跳动 + `[│]•` 后台圆点、Windows 11 三键/macOS 交通灯无缝避让与 `desktop={{ windowDrag }}`）、`[Chat │ Studio]` 零重载无感切换、轻量 `Details` 抽屉不切分顶栏、重型 `workspace-side` 贯穿顶栏（含空态快捷启动器与 `⤢/⤡` 铺满还原）、三段视口断点（`≥1360` 并存 / `<1360` 互斥 / `<960` 覆盖）、切对话类型动态切换专属 Panel 配方、切 Review/Tasks/System 自动收起右侧栏、审批四处同步上浮、Hosted Subagent 一键 Promote。

### Phase 3：薄 MCP 适配器与 Bot 提示词升级
- 新增 `src/orchestrator_mcp.rs`（接入宿主 `Orchestrator Endpoint`），删除 `src/subagent_mcp.rs`；
- 更新 `crates/ewe-bridges/src/sheepcote/daemon.rs` 白名单为 `orchestrator mcp`；
- 更新 `.agents/bots/ewe.md` 与 `.agents/bots/coordinator.md`。
- **验收**：MCP 单测（含 `child_max_access` 安全用例）全绿 + 真实 Sheepcote Bridge 端到端闭环验证（`@ewe` → `thread_spawn(@coordinator)` → `subagent_run(Explorer/Developer)` → 右侧观测/铺满 → 审批 / Promote）。

### Phase 4（可选进阶）：Workspace 多 Pane 自由编排与双 Thread 分屏
- 解耦 `conversation/store.ts` 对单一全局 `activeConversationId` 的依赖；
- 支持 Alt/Option 点击侧栏双开 Thread 分屏，以及 `Subagents` 与 `Details` 并排同时展示。
