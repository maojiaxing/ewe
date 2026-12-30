# ewe `Thread` / `Subagent` 语义拆分与 Workspace 布局改造设计文档

**状态**：Final（已按代码库审校与架构拍板修订定稿）  
> **调度约定已更新**：新架构以 [TurnScheduler](turn_scheduler_design.md) 和 [Turn Execution v1](sheepcote_turn_execution_v1.md) 为准。本文旧的 `cascade_cancel`、`session_detach_parent`、整线程等待与隐式级联方案仅作历史说明，不是 Sheepcote 新增需求。
>
> **工具约定已更新**：本文各节及实施清单中的 `Orchestrator Endpoint`、`ewe-orchestrator`、`ewe orchestrator mcp`、会话句柄复用和按角色下发工具的描述仅记录旧方案。目标 `ewe-tools` 由 ToolServer 转发，ToolBroker 按本轮授权鉴权分发；`thread_*`、`subagent_*` 也按操作装入 Toolbox。以[执行模式与 Run 通用工具设计](run_capabilities_and_execution_modes_design.md) §4、§6、§11 为准。

**前置约束**：
- **零历史兼容包袱**：不为了兼容旧版 `conversations.json`、旧 `SubagentOrigin` 字段或旧 MCP 工具别名而妥协架构设计；启动检测到旧 schema 版本时自动备份旧文件并干净初始化，同时同步升级 `src/handoff.rs::DATA_SCHEMA_VERSION = 2` 阻止不兼容回退。
- **Sheepcote 零 ewe 产品语义**：Sheepcote 是下层通用 Agent Session / Turn 运行时与传输层，**绝不向 Sheepcote 透传任何 ewe 产品语义**（`Thread` / `Subagent` / `bot_tag` / `title` / `parent_tool_call_id` 等全部由 ewe 宿主自管）；仅向 Sheepcote 补充 2 项通用底层会话生命周期原语（`session_open.cascade_cancel: Option<bool>` 与 `agent.session_detach_parent`），继续利用其独立并发槽隔离。
- **极简两栏原生外壳 + 顶层宿主 40px 融合顶栏（方案 A）**：宏观布局框架**只保留 `Sidebar` 与 `Workspace`**（彻底移除顶栏 `studio-topbar` 与底栏 `studio-statusbar`）；Desktop（Windows / macOS）与 Web 均由**顶层宿主外壳统一渲染 40px 融合顶栏**（所有业务子 Mod 统一位于 `y = 40` 下方），彻底规避 Windows Win32 `WS_CHILD` HWND Airspace 遮挡系统三键与子窗口 `WM_NCHITTEST` 失效问题，并支持全屏/宽屏三段融合顶栏 ↔ 非全屏/窄侧栏二段下沉顶栏的自动切换。
- **严格遵循 ewe Theme 与安全边界**：所有 UI 颜色走 `theme()` 语义 Token；权限上限严格遵守 `rsi_design.md` 与 fail-closed 原则。

---

## 1. 背景与现状诊断

当前 ewe 内部并存两套子代理实现（定义于 `crates/ewe-core/src/agent.rs:183` 的 `SubagentOrigin`），两者均被强行塞进同一张 `AgentManager.conversations` 主会话表，共享 `parent_conversation_id` 与侧边栏树：

| 维度 | A 类：`SubagentOrigin::Hosted` | B 类：`SubagentOrigin::EmbeddedReadOnly` |
|---|---|---|
| **来源** | `src/subagent_mcp.rs`（`ewe-subagent` MCP），由子进程走捷径直连本机 Sheepcote Worker LocalIpc 调 `agent.session_open` | 外部 Agent 后端（Claude Code / Pi 等）进程内部自带的 Agent/Subagent 工具，经 ACP `subagent_updated` 投影 |
| **当前承担角色** | **一机制两用**：<br>1. `@ewe` 非阻塞派发 `@coordinator`（`studio-sidebar.tsx:468` 硬编码提升为 `IN FLIGHT` 一级卡片）；<br>2. `@coordinator` 派发 `Explorer` / `Developer` / `Designer` / `Reviewer`（挂为侧栏缩进子行） | 纯粹的父回合内隔离执行器（不可独立多轮对话，生命周期依附父进程，完成后返回摘要） |
| **当前展示** | 点进去是完整会话（含 Composer），可多轮追问与纠偏 | 点进去是伪 `Conversation`，把 Composer 替换成「由父会话托管（只读观测）」灰条（`conversation/index.tsx:160,683`） |

这导致了四类根源性问题：
1. **产品心智分裂**：侧栏长得一样的子行，点进去一个能多轮交互，一个是只读灰条；一次任务拉起多个短命执行器会迅速污染侧边栏与持久化列表。
2. **状态机被伪会话补丁拖重**：`crates/ewe-core/src/agent.rs`（已达 15,700+ 行）中超过 1300 行代码专职伪会话合成、背景态启发式猜测与重启自愈（`heal_stale_embedded_subagents`），全仓散落 `isEmbeddedSubagent`、`!parent_conversation_id`、`has_legacy_studio_marker` 等防污染特判。
3. **编排控制面绕开宿主导致语义泄漏进 Sheepcote**：`src/subagent_mcp.rs`（2250 行）直连 Sheepcote，被迫将 `@bot · title` 编码塞进 `role_label` 再正则拆解，并维护 `SubagentMcpContext` 与 `families_snapshot_path` 等跨进程同步文件。
4. **外壳冗余且右侧栏写死静态 Tab**：`studio-topbar`（38px）+ `studio-statusbar`（28px）+ 独立系统标题栏层层吃掉垂直空间；`conversation/inspector.tsx` 与 `studio.json` 的静态 4-Tab `toolbox` 叠床架屋，且各右侧 Mod 各自复制粘贴 `RIGHT_STACK_TABS`，无法按对话类型提供专属 Panel。

---

## 2. 核心设计原则与六条架构不变量

### 2.1 产品语义与底层载体正交解耦

| 产品语义（用户看到什么） | 底层载体（如何执行） | 典型场景 | 左侧 Sidebar | 交互方式 | 完成后上下文 |
|---|---|---|---|---|---|
| **Thread**（独立完整会话） | 仅 `Hosted`（Sheepcote 独立 Session） | 用户对话、`@ewe` → `@coordinator`、拆分长议题、Promote 升级项 | **有**（一等条目） | 完整 Composer，多轮追问、决策卡确认、中途纠偏 | 完整持久化 |
| **Subagent（宿主托管）** | `Hosted`（Sheepcote 独立 Session） | `@coordinator` 派发跨 `model_family` / 跨权限的 `Explorer` / `Developer` / `Designer` / `Reviewer` | **无**（仅在父 Thread 卡片显示状态胶囊） | 主消息内联卡片 + `workspace-side` 的 `Subagents` 面板观测 / 审批 / 停止；**运行中/待审批/终态均支持一键 Promote 为 Thread** | 固化摘要 + 最近 20 条保留完整回放 |
| **Subagent（后端内生）** | `Embedded`（外部 ACP `subagent_updated`） | Claude Code / Pi 等后端自带的 `Agent` 工具 | **无**（与 Hosted 统一呈现） | 主消息内联卡片 + `Subagents` 面板只读观测 / 透传审批 / 可选定向取消 | 随父进程结束，固化摘要 + 最近 20 条保留完整回放 |

### 2.2 六条架构不变量

1. **Sidebar 纯化为 Thread 列表**：左侧边栏只列面向用户的一等 `Thread`，任意条目点进去均具备完整多轮对话能力，彻底消灭“只读伪会话”。
2. **Subagent 收口于当前 Workspace 内部**：所有 Subagent 归属父 Thread 的 `subagent_runs`，**永远不进入 `AgentManager.conversations`**；查看过程在右侧 `workspace-side` 打开，**不切走主对话**。
3. **极简两栏骨架 + 顶层宿主 40px 融合顶栏（方案 A）+ 双右侧抽屉分层**：
   - 宏观布局只保留 **`Sidebar` 与 `Workspace`**；顶部 **40px 融合顶栏由顶层宿主外壳统一渲染**（Desktop 在 `renderer.rs` 顶层 NSH 视图树中原生绘制并与 `TitleBarStyle::Hidden` 融合，Web 在 `assets/web/index.html` 外壳渲染），所有业务子 Mod 统一位于 `y >= 40` 下方；
   - 顶栏支持**宽窄双态自适应**：宽屏/全屏（或 `expanded: true`）时 `PanelTabBar` 合并进 40px 顶栏右段形成三段融合顶栏；非全屏/窄侧栏时自动退回两段顶栏，`PanelTabBar` 无缝下沉至 `workspace-side` 顶部（`y = 40..80`）；
   - 右侧清晰区分为「**轻量 `Details` 抽屉**（`defaults/mods/details/` 独立 `Block`，位于 `y >= 40`，不切分顶栏）」与「**重型 `workspace-side` 并行工作面**（纯容器 `PanelSlot`，通过 `layout.json` 的 `panel_slot.profiles` 与 Bot frontmatter 正向引用装配、含空态启动器、支持 `expandable: true` 的 Panel 铺满 `y >= 40` 以下整个 `Workspace`）」。
4. **Sheepcote 零感知 ewe 语义**：编排 MCP（`ewe orchestrator mcp`）退化为薄 stdio 适配器，经宿主 **`Orchestrator Endpoint`**（HTTP/1.1 JSON-RPC + 分块心跳流）由 ewe 宿主统一裁定权限上限（`child_max_access`）与模型家族，并调用 Sheepcote 通用 RPC（配合 `cascade_cancel` / `session_detach_parent` 两项通用原语）。
5. **权限审批强制上浮不丢失**：任意后台 Subagent 触发 `waiting_permission` 时，待审状态与操作入口同步呈现在四处——**父 Thread 侧栏卡片（`waits on you`）、主消息流内联卡片、`Subagents` 面板、全局 `Inbox（Review）`**。
6. **厚壳层（`ewe-shell`）、薄平台（`desktop` / `web`）**：布局求值、`TopChromeViewModel` 融合顶栏状态与断点计算、Mod 发现/校验/编译调度（`ModCatalog`）、以及副本级 RPC 鉴权/路由/状态广播投影（`ModSessionGateway`）全部收口至 **`crates/ewe-shell`**；`ewe-platform/{desktop, web}` 仅保留 OS 窗口 / 顶层 40px 壳栏绘制 / 原生槽位 / HTTP+WS 传输适配，消除双端重复实现与漂移风险。

---

## 3. 直接删除的遗留债务清单

| 模块 / 文件 | 删除 / 清理内容 | 删除原因 |
|---|---|---|
| `crates/ewe-core/src/agent.rs` | `SubagentOrigin`、`ensure_embedded_subagent_*`、`heal_stale_embedded_subagents`、`has_legacy_studio_marker`、`parse_hosted_role_and_bot`、`SubagentMcpContext`、`SubagentBotPreset`、`families_snapshot_path`、`awaiting_children_resume` | 伪会话补丁与跨进程状态文件胶水整体归零（预计净删 1500+ 行） |
| `src/subagent_mcp.rs` | 2250 行直连 Sheepcote 的独立编排逻辑 | 替换为薄 `src/orchestrator_mcp.rs`（~200 行） |
| `crates/ewe-shell/sdk/agent.ts` | `SubagentOrigin`、`hasLegacyStudioMarker`、16 层父链递归推导 `sessionScopeOf` | `scope`、`thread_type`、`origin` 全部显式持久化 |
| `defaults/mods/conversation/index.tsx` | `renderSubagentReadonlyBar`、`renderSubagentContextBar`、`isEmbeddedReadOnly()` 隐藏 Composer 分支、`renderStudioMicroBar`（实时 `tok/s` 与 token/cache 微条）及旧顶栏 | Chat Pane 只服务一等 Thread；顶栏归顶层宿主，实时 `tok/s` 与 token/cache 微条不再显示 |
| `defaults/mods/conversation/inspector.tsx` | 整个文件（内嵌 268px Inspector） | 与 `defaults/mods/context/` 合并为统一独立 Block Mod `defaults/mods/details/` |
| `defaults/mods/context/` | 整个旧 Mod | 并入 `defaults/mods/details/` |
| `defaults/mods/studio-topbar/` | 整个 38px 顶栏 Mod | 顶层宿主 40px 融合顶栏替代 |
| `defaults/mods/studio-statusbar/` | 整个 28px 底栏 Mod | 只保留 Sidebar + Workspace；连接态、活跃计数与全局 Stop 收口至 Sidebar 底部 |
| `defaults/layouts/studio.json` | 独立 Studio 布局副本（含 `layout.rs` 中的 `include_str!(".../studio.json")` 测试） | 与 `defaults/layouts/main.json` 合二为一；`[Chat │ Studio]` 改为无感 Sidebar 模式切换 |
| `defaults/mods/navigator/studio-sidebar.tsx` | `extractSubagentRows` 子代理树、`@ewe` 子会话强行提升特判、顶部独立栏 | 侧栏只列 Thread，子代理状态收敛为卡片胶囊，顶部栏归顶层宿主 |
| `defaults/mods/navigator/index.tsx` | `.filter((s) => !s.parent_conversation_id)`、旧 `Projects` 占位折叠行 | 主表已无伪子会话；新建 Project 收口至 `+ New Project` 按钮与 `☰` 菜单 |
| `defaults/mods/review/index.tsx` | 旧的 `Memory Candidate Diffs` 与 `Task Checkpoints` 聚合分支及独立顶栏 | `Inbox / Review` 收敛为纯权限审批中心；Memory 候选与 Task 检查点各自回 `Memory` / `Tasks` |
| `defaults/mods/{activity,memory,toolbox,tasks}/index.tsx` & `defaults/frame/devtools/index.tsx` | 各自内部复制粘贴的 `RIGHT_STACK_TABS` / `STUDIO_STACK_TABS` 头部与各主视图独立顶栏 | Panel Tab 栏与主视图顶栏均由顶层外壳统一渲染，各 Panel / Surface 回归纯内容组件 |
| `defaults/frame/palette/index.tsx` & `defaults/keys.json` & `assets/web/index.html` | 8 条旧 `studio-surface` / `layout.toggle_between ["main", "studio"]` / `layout.toggle toolbox` 硬编码命令与旧 `Mod+Shift+L` 绑定 | 统一迁移至 `workspace-primary`、`v1.workspace.mode.*` 与 `v1.workspace.panel.*` |
| `crates/ewe-shell/src/{engine.rs, paths.rs, draft.rs}` & `crates/ewe-devtools/src/drafts.rs` | `toolbox_hidden` 硬编码字段、`toolbox` 字节比对硬编码；`REMOVED_DEMO_MODS` 补齐 `studio-topbar` / `studio-statusbar` / `context`；旧 `default_layout = "studio"` 回落 `"main"` | 由 `PanelSlot` 状态统一接管；升级旧用户配置时不残留已删 Mod 或失效布局 |

---

## 4. 领域模型与状态机设计（`crates/ewe-core`）

### 4.1 Thread（主表只存一等会话）

持久化快照增加 `schema_version = 2`，并**同步升级 `src/handoff.rs::DATA_SCHEMA_VERSION = 2`**（阻止 `ewe _handoff` 失败后盲目回退到 v1 二进制误判 v2 数据损坏）：启动读取旧版 `conversations.json` 且版本不匹配时，自动备份为 `conversations.v1.bak.json` 并干净初始化。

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
    pub diff_added: u64,
    pub diff_removed: u64,
    pub concluded: bool,
    pub turn_state: Option<AgentTurnState>,
    /// 取代原 awaiting_children_resume：仅当本 Thread 回合被被动中断或等待审批超时挂起、
    /// 且仍有活跃 Hosted SubagentRun 时置 true，全部终态后自动唤醒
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
    /// 编排自动化派生深度（0 = 用户根 Thread / 用户接管 / Promoted，1 = 自动派生子级，2 = 叶子）
    #[serde(default)]
    pub orchestration_depth: u8,
    /// Promote 复用旧 session 时锁定其已注入的 MCP 集合，避免用户首次追问触发重建 session 丢上下文
    #[serde(default)]
    pub preserve_existing_mcp_on_reuse: bool,
    pub messages: Vec<ChatMessage>,
    pub pending_permissions: Vec<PendingPermission>,
    /// 隶属于本 Thread 的全部一次性执行器（Hosted 与 Embedded 统一收口）
    pub subagent_runs: Vec<SubagentRun>,
}
```

### 4.2 SubagentRun（含流恢复、用量与变更统计）

> 同时在 `crates/ewe-core/src/bridge.rs` 的 `AgentTurnState` 中补充 `Interrupted` 变体（并更新全仓匹配分支与前端状态徽章），清晰区分用户主动 `Cancelled`、运行异常 `Failed` 与宿主/Worker 失联 `Interrupted`。

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentCarrier {
    Hosted {
        backend_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_turn_id: Option<String>,
        #[serde(default)]
        projected_seq: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_channel: Option<u32>,
        #[serde(default)]
        history_incomplete: bool,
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

**统计与展示口径不变量**：
- **Context Window 进度条（仅在 `Details` 抽屉展示）**：仅统计父 Thread 自身 `context_tokens / context_window`（不叠加 Subagent 上下文）。
- **主界面精简原则**：**不再显示**实时 `tok/s` 与 Composer token/cache 微条；`SubagentRun.usage` 仅用于 `Subagents` 面板单条运行详情与 `Changes` 变更统计（`Embedded` 变更已由父进程计入，不重复累加）。
- **ACP 嵌套孙代理拍平**：外部 ACP v2 `subagent_updated` 若携带孙级 `parent_session_id`，路由层显式拍平归入根 Thread 的 `subagent_runs`，不构造多级伪会话树。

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

> 下表为原方案。父任务停止、后台隔离、等待批次与 Promote 的新裁决见 [TurnScheduler §6.1](turn_scheduler_design.md#61-coordinator父子并行与验收)。Worker 只定向取消，不按父 Session 传播。

| 触发事件 | 确定性行为 |
|---|---|
| **Sheepcote 推送任意通用事件** | 仅凭 `backend_session_id` 查 `BackendSessionRoute` 精准分流，零依赖 Sheepcote 侧任何 ewe 字段 |
| **创建 `thread_spawn` vs `subagent_run` 的 Sheepcote 关联** | `thread_spawn` **不传 `parent_session_id`**（独立一等 Thread，不受父 Session 权限/深度/级联取消束缚）；`subagent_run` 传 `parent_session_id` 并附带 **`cascade_cancel: !background`**（走 Sheepcote 独立 `subagent_concurrency_sem` 防死锁，且 `background: true` 不会被 Sheepcote 级联误杀） |
| **父 Turn 被用户点击 Stop / Cancel** | 立即吊销该 Turn 签发的 Orchestrator Endpoint Token；**级联取消**本 Turn 启动的所有同步前景 `SubagentRun`（`background: false`）；`background: true` 的 Hosted Subagent 与独立 `Spawned` Thread 均保留运行并在 UI 显式可见 |
| **同步 `subagent_run` / `subagent_wait` 触发 `waiting_permission`** | 统一策略：发起 `agent.turn_start` 时显式传较长 `permission_timeout_ms`（默认 `600_000ms`），等待通道保持存活（10s 分块心跳并转译为 MCP `notifications/progress`），同步将审批上浮至 UI 四处；用户批复后继续跑至终态返回摘要。若在父 Turn 截止前仍未批复，优雅返回 `{ state: "waiting_permission", run_id }`，由父 Thread 置 `awaiting_subagents_resume = true` 结束本轮，待用户批复终态后自动唤醒父 Thread |
| **父 Thread 被动中断 / 挂起（`awaiting_subagents_resume`）** | 仅绑定当前 Thread 下仍活跃的 Hosted `SubagentRun`；全部终态后由 `execute_idle_parent_auto_resume` **先签发新 Orchestrator Turn Token** 再自动唤醒父 Thread；**绝不绑定非阻塞 `thread_spawn` 派发出的子 Thread** |
| **用户删除父 Thread** | **绝不级联删除**独立的 `ThreadOrigin::Spawned` / `Promoted` Thread；对本 Thread 自有 Hosted `SubagentRun` 强制执行 `agent.turn_cancel` + `agent.session_close`、清理 `BackendSessionRoute`、吊销活跃 Turn Token 并中止同步等待器 |
| **一键 Promote（仅 Hosted，运行中 / 待审批 / 终态均支持）** | 1. 调 Sheepcote `agent.session_detach_parent(backend_session_id)` 彻底解除父绑定与深度限制；<br>2. 原子新建 `Conversation`（`origin: Promoted`、`orchestration_depth: 0`、`preserve_existing_mcp_on_reuse: true`），复用 `backend_session_id`、继承 `cwd`（含 worktree 归属权）/ `project_id` / `transcript` / `projected_seq` / `active_channel`；<br>3. 若处于 `Running` / `WaitingPermission`，同步原子迁移 `active_streams` 与 `PendingPermission.conversation_id`，并重绑 `BackendSessionRoute`；<br>4. 若父 LLM 正同步阻塞等待该 run，立刻向父 LLM 返回 `{ state: "promoted", promoted_thread_id }` 解锁父回合；若其为父 Thread 等待中的最后一个活跃 Hosted Subagent，重算 `awaiting_subagents_resume`；<br>5. 在原 `SubagentRun` 写入 `promoted_thread_id`；用户后续追问时保持原 session 既有 MCP 集合，不因 MCP 差异触发重建 session 丢上下文 |
| **`subagent_message` 护栏** | 显式拒绝 `Embedded`（ACP 无对应控制帧）与 `promoted_thread_id.is_some()` 的 run；对终态 Hosted 续跑时清空 `finished_at`、重挂流消费器，并**重新强制原始 `access`** 防止权限回退或提权 |
| **Worktree 归属（未 Promote）** | 保留 `SubagentRun.cwd` 显示在卡片与详情区，归父 Thread 审查合并后由流程清理 |
| **宿主崩溃/重启自愈（不破坏 P0 断线重接）** | `AgentManager::load_or_new` 同步阶段**保留**非终态 Subagent；待 `src/bootstrap.rs` 连上 Sheepcote 后统一对账——对存活 `Hosted` Subagent 按 `projected_seq` 调 `agent.turn_attach(after_seq)` 续流，对父活跃的 `Embedded` Subagent 随父 `session_attach` 续接；仅将确认失联/已终止的置为 `AgentTurnState::Interrupted` 并清理悬空 `awaiting_subagents_resume` |
| **Embedded 审批归属回落** | `AgentTurnStreamEnvelope` 携带可匹配 `SubagentRun` 的 `scope_session_id` / `scope_tool_call_id` 时挂入 `subagent_runs[].pending_permissions`；若外部后端未带关联 ID，自动回落至父 `Conversation.pending_permissions`（四处告警与 Inbox 照常生效） |
| **终态 `transcript` 留存策略** | 运行中完整保留；单 Thread **最近 20 条** `SubagentRun` 终态后仍保留完整 `transcript`（保证 Promote 时 UI 历史与 LLM 上下文完全一致），超出 20 条上限的更早记录裁剪为元信息 + `summary` |

---

## 5. 编排控制面与 MCP 协议设计（历史方案，Sheepcote 零 ewe 语义）

### 5.1 架构分层、`Orchestrator Endpoint` 与安全边界

废除 MCP 子进程直连 Sheepcote 的捷径，统一收口为 **「薄 stdio MCP → 独立常开 `Orchestrator Endpoint` → ewe 宿主裁定 → Sheepcote 通用 RPC」**：

```text
LLM (运行在 Worker 进程中)
  │  stdio JSON-RPC 2.0（长等待期间接收 MCP notifications/progress 防超时）
  ▼
ewe orchestrator mcp（薄转发层，src/orchestrator_mcp.rs，~200 行）
  │  每次调用读取稳定的会话句柄文件 state_dir/orchestrator/<conversation_id>.json
  │  （Unix 0600 / Windows 当前用户 SID ACL，与长驻 ACP 进程跨多轮兼容）
  ▼
Orchestrator Endpoint（宿主编排端点，独立于 DevTools 开关，随 AgentManager 生命周期常开）
  ├─ 传输层（已拍板）：127.0.0.1:0（OS 随机空闲端口）HTTP/1.1 JSON-RPC + 分块心跳流
  │   • 引入轻量 HTTP Server/Client 依赖；Windows ACL 原语复用 ewe-devtools 共享模块；getrandom 签发 256-bit Bearer Token
  │   • 句柄文件固定为 `state_dir/orchestrator/<conversation_id>.json`；每次 `turn_start`（含自动唤醒）前
  │     原子覆写新的 `{ endpoint, turn_id, token }`，Turn 结束立即吊销并清空句柄文件
  │   • 服务端每 10s 写入一个分块心跳帧；`orchestrator_mcp.rs` 收到后若客户端携带 `_meta.progressToken`
  │     则立即转译发送 MCP `notifications/progress`
  ├─ 鉴权、安全边界、深度与并发护栏：
  │   • Token 绑定 (parent_conversation_id, turn_id, caller_depth, child_max_access, allowed_bots)
  │   • 严格 fail-closed 权限上限：
  │     - `ProjectTrustStore` 门控项目级 `.agents/bots/*.md` / `.agents/settings.json` / `.ewe/mods/*`；
  │     - `child_max_access` 由内置/受信任 Bot 策略 + 父会话权限上限共同裁定；
  │     - **强制收紧 `@ewe` 边界**：depth-0 硬只读协调者（`@ewe`）调用 `thread_spawn` 必须指定白名单 `bot_tag`
  │       （如 `"coordinator"`），禁止省略 `bot_tag` 创建可写 Thread（若省略一律拒绝或强制继承 `read_only`）
  │   • 深度规则：0 = 用户根 Thread / 用户直接回复的 Spawned Thread / Promoted Thread；
  │     1 = 自动派生子 Thread / Subagent；2 = 叶子（零注入编排工具）
  │   • 继承能力（承接原 subagent_mcp.rs）：
  │     - 自动向 `@coordinator` 与叶子执行器继承当前活跃的 `ewe-devtools` 受控会话句柄与提示块；
  │     - `cwd` 越界防护放行同一 Git 主仓库下的兄弟 worktree 目录（复用 `model_families.rs` worktree 解析）；
  │     - 宿主直接持有 `ModelFamilyStore` / `ModelCatalogStore` / `BotStore`，彻底消除 `families_snapshot_path`
  │   • 并发与超时护栏：单 Thread 并发活跃 Subagent 上限默认 6；长等待心跳 10s；
  │     调用 Sheepcote `turn_start` 显式传 `permission_timeout_ms = 600_000`
  ├─ 调 Sheepcote 通用 RPC：
  │   • thread_spawn: agent.session_open(profile_id, cwd, access, parent_session_id: None, mcp_servers)
  │   • subagent_run: agent.session_open(profile_id, cwd, access, parent_session_id: Some(parent), cascade_cancel: !background, mcp_servers)
  │   • Promote: agent.session_detach_parent(backend_session_id)
  │   ──▶ 零 ewe 产品语义字段！
  ├─ 拿到 backend_session_id 后，先在 ewe 本地登记并建立 BackendSessionRoute 索引
  └─ 发起 agent.turn_start；后续事件由本地路由表精准回投
```

- **边界与外部 Worker 说明**：
  - **远端 Worker**：当前阶段远端 SSH/Cloud Worker 无法直连本机 `Orchestrator Endpoint`，默认不注入 `ewe-orchestrator` MCP（Fail-closed）；后续通过 Sheepcote 通用控制隧道中继，接口语义不变。
  - **外部自管 Worker（`ConnectionMode::Managed`）**：`ewe-subagent` 更名为 `ewe-orchestrator`（子命令 `orchestrator mcp`）后，启动连接检测外部 Worker 能力并在日志/System 面板提示同步更新其 `worker.toml` 的 `allowed_session_mcp_names` 与 `allowed_exec_prefixes`。
  - **`ewe _handoff` / 重启边界**：因 `Orchestrator Endpoint` 绑定随机端口，宿主重启或 `_handoff` 换版期间若 detached Worker 内的 Turn 正在调用编排工具会返回连接中断，重连后的新 Turn 会自动写入新端口句柄并恢复编排能力。
- **Sheepcote 侧最小通用改动（零 ewe 语义）**：
  1. `crates/ewe-bridges/src/sheepcote/daemon.rs` 受控子命令白名单更新为 `orchestrator mcp`（`ewe-orchestrator`）；
  2. 上游 Sheepcote 补充 2 项通用底层原语：
     - `agent.session_open` 新增可选参数 `cascade_cancel: Option<bool>`（默认 `true`；设为 `false` 时父 `turn_cancel` 不级联取消该子会话，仍保留独立 `subagent_concurrency_sem` 隔离）；
     - 新增 `agent.session_detach_parent(session_id)` RPC，原子清除 `AgentSessionRecord.parent_session_id` 并重置其会话深度为 `0`（供 Promote 复用原 Session）。

### 5.2 MCP 工具清单（无旧名别名）

`ewe-orchestrator` MCP 根据父会话角色与深度动态裁剪 `tools/list`：

| 工具组 | 工具名 | 核心参数 | 语义与行为 | 下发角色 |
|---|---|---|---|---|
| **Thread 组** | `thread_spawn` | `prompt`, `title`, `bot_tag?`, `model_family?`, `model?`, `effort?`, `cwd?`, `tool_call_id?` | 创建面向用户的独立完整 Thread（不传 `parent_session_id`），立即出现在 Sidebar，**非阻塞**返回 `{ thread_id, turn_id }`；**depth-0 只读协调者（`@ewe`）强制校验白名单 `bot_tag`** | `@ewe`（主工具）；`@coordinator`（可选，用于拆分独立长议题） |
| | `thread_message` | `thread_id`, `prompt`, `steer?` | 向已派发的子 Thread 补充指令或中途纠偏（目标为只读 Bot 时强制附加 `access: "read_only"`） | 持有 `thread_spawn` 的会话 |
| | `thread_cancel` | `thread_id`, `reason?` | 取消子 Thread 当前活跃回合 | 同上 |
| | `thread_status` | `thread_id` | 查询子 Thread 状态与最新摘要 | 同上 |
| **Subagent 组** | `subagent_run` | `prompt`, `role_label`, `title?`, `access?` (`read_only`\|`workspace`), `model_family?`, `model?`, `effort?`, `cwd?`, `background?`, `tool_call_id?` | 拉起隔离执行器（传 `parent_session_id` + `cascade_cancel: !background`）并挂入父 Thread 的 `subagent_runs`；默认带 10s 分块心跳等待终态返回提炼摘要（`background: true` 立即返回 `{ run_id, state }`）；审批超时优雅返回 `{ state: "waiting_permission", run_id }`，被 Promote 时立即返回 `{ state: "promoted", promoted_thread_id }` | `@coordinator` 及具备编排能力的普通 Thread（depth=2 叶子零注入） |
| | `subagent_wait` | `run_id`, `timeout_ms?` | 等待后台 Subagent 终态并返回提炼摘要（与 `subagent_run` 统一：在超时范围内跨 `waiting_permission` 保持等待，超时优雅返回 `{ state: "waiting_permission", run_id }`，被 Promote 立即返回） | 同上 |
| | `subagent_message` | `run_id`, `prompt`, `steer?` | 验收不达标时要求未 Promote 的 Hosted Subagent 返工/补齐证据（强制保留原 `access`；显式拒绝 Embedded 与已 Promote 项） | 同上 |
| | `subagent_cancel` | `run_id`, `reason?` | 取消运行中的 Subagent（Hosted 走 `turn_cancel`，Embedded 走 `CancelSubagent`） | 同上 |

### 5.3 Bot 协作规范更新（`.agents/bots/`）
- **`.agents/bots/ewe.md`**：仅持有 `thread_*` 工具，分诊后一律用 `thread_spawn(bot_tag: "coordinator", title, prompt)` 非阻塞派发独立 Thread。
- **`.agents/bots/coordinator.md`**：持有 `subagent_*`（及按需 `thread_spawn`），侦察/规划/设计/开发/审查默认全部走 `subagent_run` 收口在当前 Workspace 内，仅拆分独立长期议题时才调用 `thread_spawn`。

---

## 6. 极简两栏 Workspace 布局、方案 A 融合顶栏与 `PanelSlot` 容器设计

### 6.1 宏观线框图：方案 A 顶层宿主 40px 融合顶栏 + 宽窄双态自适应

**彻底移除 `studio-topbar`（38px）与 `studio-statusbar`（28px）**。顶部 **40px 融合顶栏由顶层宿主外壳统一渲染**（Desktop 在 `renderer.rs` 顶层 NSH 树绘制，Web 在 `assets/web/index.html` 外壳绘制），所有业务 Mod 统一布局于 **`y >= 40` 下方**，并根据右侧栏有效宽度在**宽屏/全屏三段融合态**与**非全屏/窄侧栏二段下沉态**之间零闪烁自动切换：

```text
【形态 1：宽屏 / 全屏 / 铺满态（merge_side_tabs_in_header = true）—— 三段融合顶栏】
y=0  ┌───────────────────────┬──────────────────────────────────┬────────────────────────────┐
     │ ☰ [│] < >   [Chat│St] │ 搜索筛选栏改造 ···          [≡:] │ [Subagents ×] +   [⤢][│]—□×│ ◀ 顶层宿主 40px
y=40 │ (无下边框，底色融合)   ├──────────────────────────────────┼────────────────────────────┤   TitleBarStyle::Hidden
     │ + New                 │ [非阻断浮层告警卡(按需)]          │ (直接进入 Panel 内容区，    │
     │ 🔍 Search             │                                  │  省出 40px 垂直空间)        │
     │ ✦ @ewe       (Studio) │ User / Assistant 消息流          │ • Subagents 列表与流式过程  │
     │ 📥 Inbox (3)          │ ▸ Worked for 2m 10s · 1 err      │ • Activity / Memory / ...  │
     │ ⏱ Tasks · ⚙ System    │ ┌──────────────────────────────┐ │                            │
     │                       │ │ ⚙ Developer · coding         │ │                            │
     │ + New Project         │ │   running · 18s       [查看] │ │                            │
     │ pi-chameleon ⌄        │ └──────────────────────────────┘ │                            │
     │   搜索筛选栏改造  ···  │ ├──────────────────────────────┤ │                            │
     │     [● 2 agents]      │ │ + Type / for commands    [↑] │ │                            │
     │   接口鉴权重构         │ └──────────────────────────────┘ │                            │
     │     waits on you (1)  │ 📁 repo · 💻 Local · 🌿 main     │                            │
     │ ───────────────────── │                claude · High · ⇄ │                            │
     │ ● local · 3 active [■]│                                  │                            │
     └───────────────────────┴──────────────────────────────────┴────────────────────────────┘
       ▲ Mod: navigator        ▲ Stack: workspace-primary         ▲ PanelSlot: workspace-side
                                 (+ 可选独立 Block: pane-details)

【形态 2：非全屏 / 窄侧栏（merge_side_tabs_in_header = false）—— 两段顶栏 + PanelTabBar 下沉】
y=0  ┌───────────────────────┬───────────────────────────────────────────────────────────────┐
     │ ☰ [│] < >   [Chat│St] │ 搜索筛选栏改造 ···                        [≡:] [│]   —  □  ×  │ ◀ 顶层宿主 40px
y=40 │ (无下边框，底色融合)   ├──────────────────────────────────┬────────────────────────────┤
     │                       │                                  │ [Subagents ×] +        [⤢] │ ◀ 同一 PanelTabBar
y=80 │   Mod: navigator      │   workspace-primary              ├────────────────────────────┤   下沉至 y=40..80
     │                       │   (+ 可选 Block: pane-details)   │   workspace-side 内容区    │
     └───────────────────────┴──────────────────────────────────┴────────────────────────────┘
```

### 6.2 方案 A：顶层宿主 40px 融合顶栏、双态 `PanelTabBar` 与原生级联菜单

1. **为什么必须由顶层宿主承载 40px 融合顶栏（规避 Windows HWND Airspace）**：
   - 经核查 `crates/ewe-platform/src/desktop/slot_windows.rs` 与 `nsh-platform-windows-0.10.1`：每个 `WinModSlot` 是独立的 Win32 `WS_CHILD` `HWND`（`top_level = false`），且 `AppView` 不暴露 `IDCompositionVisual2`。
   - 若让子 Mod 占满 `y = 0..40` 拼接顶栏，在 Windows 上会导致三项硬故障：① 子 `HWND` 直接遮盖主窗口 Direct2D `chrome::draw` 绘制的 Win11 `— □ ×` 三键并吞掉 `WM_NCHITTEST`（Snap Layouts 失效）；② 子 `AppView` 不进入 `chrome::nc_hit_test`，导致所有 `desktop={{ windowDrag: true }}` 失效；③ 窗口顶边缩放热区（`HTTOP`）被子 `HWND` 吞掉。
   - 采用**方案 A**：主窗口启用 `TitleBarOptions { style: TitleBarStyle::Hidden, height: Some(px(40.0)), controls: TitleBarControls::System }`，40px 融合顶栏直接绘制在 `renderer.rs` 的顶层 NSH 视图树中（所有 `ModSlot` 从 `y >= 40` 开始），彻底根治三项故障；且非 Chat 主视图（`pane-review` / `pane-tasks` / `pane-system`）**自动共享**顶层 40px 顶栏，不再重复造轮子或遗漏避让。
2. **无缝衔接与宽窄双态切换规则（`ewe-shell::chrome::TopChromeViewModel`）**：
   - **Sidebar 无缝融合**：40px 顶栏左段宽 = `sidebar_width`（与下方 `navigator` 共享同一响应式宽度信号，拖拽改宽同帧对齐）、背景色 = `theme.chrome`、**不画下边框**、仅画 `1px` 右边框，肉眼与下方 Sidebar 浑然一体。
   - **宽窄双态判定**：
     ```rust
     let merge_side_tabs_in_header =
         side_open && !side_overlay && (side_width - chrome_inset_right >= 340.0);
     ```
     - `true`（全屏/宽屏或 `expanded: true`）：40px 顶栏分为左/中/右三段，右段直接挂 `PanelTabBar`（`[Tab ×] + [⤢]`）+ `[│]` + `chrome_inset_right`（Windows `138pt`）；下方 `workspace-side` 从 `y = 40` 直接渲染内容；
     - `false`（非全屏/窄侧栏）：40px 顶栏为左/右两段，`[≡:]` 与 `[│]` 留在顶栏右段；同一个 `PanelTabBar` 挂在 `workspace-side` 顶部 `y = 40..80`，下方 `ModSlot` 从 `y = 80` 开始；
     - 跨阈值缩放/全屏切换仅调整子 `ModSlot` 几何坐标，**绝不销毁或重建 QuickJS 引擎 / Web iframe**。
   - **左上角 `WindowNavCluster` 零跳动 + 折叠态圆点**：
     - `☰` · `[│]` · `<` · `>`（macOS 下按 `chrome_inset_left ≈ 78pt` 避让交通灯）在 Sidebar 展开与隐藏时保持完全相同的屏幕 X 坐标；
     - Sidebar 隐藏时 `[│]` 右上角自动呈现后台状态圆点（`[│]•`）：有任意后台 Thread 或 Subagent 处于 `waiting_permission` 亮**琥珀色**，有活跃运行亮**强调色**。
3. **多级原生 `☰` 应用菜单（以及 `标题 ···` / `+` 面板弹出菜单）**：
   - **Desktop 端**：所有从 40px 顶栏向下弹出的菜单**必须**调用 NSH 原生 `nsh_core::element::desktop::popup_menu_at(...)`（Windows 底层走自动适配亮/暗主题的 `TrackPopupMenuEx`，macOS 走 `NSMenu`），原生浮在所有 `y >= 40` 的子 `HWND` 之上，避免被 HWND Airspace 裁切。
   - **Web 端**：由 `assets/web/index.html` 顶层外壳渲染同构级联弹出菜单。
   - **`☰` 菜单分级结构**（参考 Windows 现代桌面多级菜单，全部映射到真实可用能力）：
     - **`File >`**：`New Session` (`Mod+N`)、`New Project...`、`Open Folder...` (`Mod+Shift+O`)、分隔线、`Settings` (`Mod+,`)、分隔线、`Close Session` (`Mod+W`)、`Exit`（Desktop）
     - **`Edit >`**：`Cut`、`Copy`、`Paste`、`Select All`、分隔线、`Search` (`Mod+F`)
     - **`View >`**：`Toggle Sidebar` (`Mod+B`)、`Toggle Details` (`Mod+Shift+D`)、`Toggle Side Panel` (`Mod+\`)、`Expand Side Panel` (`Mod+Shift+Enter`)、分隔线、`Command Palette` (`Mod+K`)、`Toggle Theme`、`Reload Config`、`System / DevTools`
     - **`Go >`**：`Back` (`Alt+Left`)、`Forward` (`Alt+Right`)、分隔线、`Chat`、`Studio`、`Inbox`、`Tasks`
     - **`Window >`**（Desktop 原生窗口控制）与 **`Help >`**（版本信息 / 快捷键说明）

### 6.3 双右侧抽屉分层与 `workspace-side` 纯容器机制

#### 1) 轻量 `Details` 独立 Block 抽屉 vs 重型 `workspace-side` 并行工作面
- **轻量 `Details` 抽屉（`defaults/mods/details/`，独立 `Block`，`size: { px: 260 }`，由顶栏 `[≡:]` 开关）**：
  - 因为构建沙箱禁止跨 Mod `import`，`Details` 保留为独立 Mod，在 `main.json` 中作为 `workspace-primary` 旁的独立 `Block`（位于 `y >= 40` 下方，**绝不切分顶部 40px 顶栏**，不参与铺满）；
  - 由 `ewe-shell::chrome` 直接在布局树层统一控制显隐及与 `workspace-side` 的视口断点互斥/并存，无需在 `conversation` 内重复写断点逻辑；
  - 内容极度克制：`Environment`（含 `v1.machines.list` 宿主机解析、目录、分支、可折叠 `AGENTS.md` 编辑、Memory 快捷入口、Model Provenance 与父 Thread 自身 Context 用量）、`Changes` 汇总（`+added -removed`）及 Active Subagents 摘要（点击直接展开重型 `workspace-side` 的 `Subagents`）。**不再显示实时 `tok/s`**。
- **重型 `workspace-side` 并行工作面（`PanelSlot`，`size: { px: 400 }`，由顶栏 `[│]` 开关）**：
  - 顶栏 Tab 条由顶层外壳的 `PanelTabBar` 统一承载（宽屏合并进 40px 顶栏，窄屏下沉至 `y = 40..80`），**不再需要 `defaults/frame/panel-header/`**；
  - `ewe-shell` 在编译 `effective_layout` 时将 `PanelSlot` 展开为纯内容 `Stack`（按当前 `thread_type` 配方动态挂载的 Panel Mods + 空态内置 `frame/panel-launcher`）；
  - **空态即快捷启动页**：当用户点 `[│]` 打开 `workspace-side` 但尚未选中具体 Panel（或关闭了所有 Tab）时，内容区居中展示当前 `thread_type` 配方中所有可用 Panel 的图标、名称与快捷键列表，一键启动；
  - `frame/panel-launcher` 在 `mod.json` 中声明 `"frameOverlay": false`（内嵌帧），`ShellEngine` 仅将 `frameOverlay != false` 的 Frame 纳入 `frame.open` 弹窗列表。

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
- **零新增目录，直接收口在 `main.json` 的 `panel_slot.profiles` 与 Bot frontmatter**：
  - **通用对话类型（`default` / `project` / `ewe` / `coordinator` / `artifacts` 等）**：写在 `defaults/layouts/main.json` 的 `workspace-side` 节点 `profiles` 中，复用现有布局校验、热重载、用户覆写与 `last_good` 回滚机制；
  - **Bot 驱动的对话类型（如 `.agents/bots/analyst.md`）**：`crates/ewe-core/src/bot.rs` 引入 `serde_yaml_ng` 升级 frontmatter 解析，完整支持嵌套 `workspace_side` 声明：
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
  - **三级解析优先级**：当前激活 Bot frontmatter `workspace_side` > `main.json` 中 `panel_slot.profiles[thread.thread_type]` > `panel_slot.profiles["default"]`；
  - **`ewe-shell` ↔ `ewe-core` 联动桥接（`WorkspaceContextSnapshot`）**：平台层在 `AgentManager` 状态变化或窗口尺寸变化时推入 `WorkspaceContextSnapshot { active_conversation_id, thread_type, active_bot_tag, has_subagents, capability_tags, bot_workspace_side, viewport_width }`，触发 `PanelSlot` 重算并广播 `v1.workspace.panels.changed`；
  - **实例保活铁律**：动态上下文（`payload`、`expanded`、`conversationId`）**一律通过 Host 事件推送**，绝不写入 `block.content.props`，防止 Desktop `ModInstancePool` 误判 props 变更而反复重建 QuickJS 引擎；
  - **`ewe-devtools` 自进化草稿原生对接 `PanelSlot`**：`crates/ewe-shell/src/draft.rs` 与 `crates/ewe-devtools` 升级为原生支持 `PanelSlot("workspace-side")`，移除旧 `toolbox` 字节比对硬编码；
  - **Panel 组件契约**：纯内容 NSH Mod，不画任何顶栏或 Tab 栏，通过 `useWorkspacePanel(slotId, panelId)` 订阅 `{ conversationId, payload, expanded }`；
  - **新建 Thread 时的 `thread_type` 确定链**：显式传入 `thread_type` > 所选 Bot frontmatter 声明的 `thread_type`（或 Bot `name`）> 绑定了 `project_id`/`cwd` 时默认 `"project"` > 兜底 `"chat"`；
  - **Active Surface 联动**：切至非 Chat 主视图（`pane-review` / `pane-tasks` / `pane-system`）时，`workspace-side` 与 `pane-details` 默认自动隐藏并退出 `expanded`；切回 `pane-chat` 时自动恢复原 Thread 记忆态。

#### 3) 铺满 Workspace（`expanded`）、抽屉共存断点与切换记忆规则
- **铺满（`expanded`）与安全回落**：
  - 点击 `PanelTabBar` 上的 `⤢`（或 `Mod+Shift+Enter`）开启 `expanded: true` 时，`workspace-side` 铺满 `y = 40` 以下的整个 `workspace` 区域（顶层 40px 融合顶栏与左侧 Sidebar 保持原地稳定，此时 `merge_side_tabs_in_header = true`）；点 `⤡` 或 `Esc` 立即还原；
  - 切到 `expandable: false` 的 Panel、或从 Sidebar 切去其他 Thread / `Review` / `Tasks` / `System` 时自动退出 `expanded`；
- **自适应宽度断点**：
  - **`viewport_width ≥ 1360px`（宽屏）**：允许轻量 `pane-details`（260px）与重型 `workspace-side`（400px）同时展开并存；
  - **`960px ≤ viewport_width < 1360px`（笔记本屏）**：`pane-details` 与 `workspace-side` **自动互斥**（打开其一自动收起另一者）；
  - **`viewport_width < 960px`（窄屏）**：打开 `workspace-side` 或 `pane-details` 自动以覆盖整个 `workspace` 方式呈现。
  - **Web 多标签页隔离**：Web 端各浏览器连接在本地连接上下文维护各自的 `viewport_width` 计算视图覆盖，避免多标签页不同窗口宽度互相抢夺单例 `ShellEngine` 的断点状态。
- **状态记忆**：按 `conversationId` 记忆 `activePanelId`、`open` 及 `detailsOpen`（`expanded` 保持瞬态不持久化）；未登记的新 `thread_type` 自动回落至 `profiles["default"]`。

### 6.4 单一统一默认布局定义（`defaults/layouts/main.json`，合并原 `studio.json`）

合并原 `main.json` 与 `studio.json` 为**唯一默认布局 `defaults/layouts/main.json`**。顶栏 `[Chat │ Studio]` 分段胶囊仅调用 `v1.workspace.mode.set` 切换模式与新建对话默认 `scope`，不再触发 `layout.switch` 整树重建。布局树对应 **`y >= 40` 以下的内容区**（顶层 40px 融合顶栏由宿主外壳直接包在 `root` 之上）：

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
            "type": "block",
            "id": "pane-details",
            "size": { "px": 260 },
            "hidden": true,
            "background": "background",
            "content": {
              "mod": "details",
              "props": { "sideSlotId": "workspace-side" }
            }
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

1. **Sidebar（`defaults/mods/navigator/`，位于 `y >= 40`）**：
   - **纯内容无自绘顶栏**：直接从轻量化单行入口开始——`+ New`、`Search`、`@ewe`（Studio 模式）、`Inbox`（仅显示待审权限计数）、`Tasks`（简洁单行，不展示 checkpoint 圆点）、`System`；
   - **新建 Project 入口**：在项目分组区顶部提供清晰的 **`+ New Project`** 按钮（同时 `☰` 菜单 `File > New Project...` 也可触发）；
   - **极简分组 Thread 列表**：只列一等 `Thread`；Chat 模式按 Project / 仓库折叠分组，Studio 模式按 `IN FLIGHT` / `CONCLUDED` 分组（保留 `Conclude / Resume` 操作）；默认单行标题（hover 现 `···`），仅对活跃/待审/含运行中 Subagent 的条目呈现琥珀色 `waits on you` 或 `● 2 agents` 胶囊（点击展开右侧 `subagent-pane`）；
   - **极简底脚一行**：连接态（`local/worker`）· 总活跃数 · 全局 Stop（同步在 `navigator/mod.json` 补齐 `v1.connection.get` 与 `v1.agent.cancel` 权限）· 设置入口。
2. **Chat Pane（`defaults/mods/conversation/`，位于 `y >= 40`）**：
   - **纯内容无自绘顶栏**：居中最大阅读宽度（~760px）+ 顶部非阻断式浮层告警卡（连接异常/回退提示，含可折叠 `> Details` 与操作按钮）；长执行过程支持 `Worked for ... >` 极简折叠汇总行与 `Session was interrupted / Try again` 恢复卡片；`ToolStep` 按 `step.link` 分流为 **Subagent Run Card**（含内联审批按钮与「查看过程」唤起右侧 `subagent-pane`）与 **Thread Dispatch Card**（跳转子 Thread）；
   - **Composer 下方 24px 极简内联环境条**：左端 `📁 项目目录` · `💻 Local/Worker` · `🌿 分支名`，右端 `模型名` · `Effort` · 权限开关（**彻底移除实时 `tok/s` 与 token/cache 微条**）。
3. **Details 抽屉（`defaults/mods/details/`，独立 `Block`，位于 `y >= 40`）**：
   - 展示 `Environment`（`v1.machines.list` 宿主机、目录、分支、`AGENTS.md` 可折叠编辑、Memory 快捷入口）、`Model Provenance`、父 Thread 自身 `Context` 用量进度条、`Changes` 汇总（`+add -del`）及 Active Subagents 快捷跳转（**不显示实时 `tok/s`**）。
4. **Subagents Pane（`defaults/mods/subagent-pane/`）**：
   - 纯内容 Panel 挂载在 `workspace-side` 内，支持点顶栏/面板栏 `⤢` 铺满 `y >= 40` 以下整个 `workspace` 深度排查；
   - 展示运行列表、流式过程、worktree `cwd` 标记、`usage/diff`、停止、内联审批及 Hosted 专属 **「转为独立 Thread」**（运行中/待审批/终态均可用）。
5. **Inbox / Review（`defaults/mods/review/`）**：
   - **收敛为纯权限审批中心**：只统一聚合所有 `thread.pending_permissions` + `thread.subagent_runs[].pending_permissions`（带父 Thread 标题与 Subagent 角色标签），操作分别调用 `v1.agent.approve` 或 `v1.agent.subagent.approve`；Memory 候选与 Task 检查点不再混入 Inbox。
6. **默认快捷键与浏览历史栈（`defaults/keys.json` & `assets/web/mod-frame.html`）**：
   - **`<` / `>` 浏览历史栈**：仅记录「Thread 切换」与「主 Surface（Chat / Inbox / Tasks / System）切换」，栈深度上限 `50`，删除 Thread 时自动剔除失效项；
   - **默认快捷键**（`mod-frame.html` 改为按 `v1.keys.changed` 动态转发，取消硬编码 5 键）：`Mod+N`（新建 Session）、`Mod+B`（展开/收起 Sidebar）、`Mod+Shift+D`（轻量 `Details` 抽屉）、`Mod+\`（重型 `workspace-side` 开关）、`Mod+Shift+Enter`（`workspace-side` 铺满/还原，`Esc` 退出铺满）、`Mod+Shift+L`（切换 `Chat | Studio` 模式）、`Alt+Left` / `Alt+Right`（后退/前进）。

---

## 7. `ewe-shell` 职责收口与 `desktop` / `web` 平台层收薄架构

### 7.1 现状诊断：双端平台层过厚且高度重复
当前 `crates/ewe-platform/src/desktop/`（4424 行）与 `crates/ewe-platform/src/web/`（4650 行）存在大量镜像重复：
- **Mod 发现、路径安全校验、源码指纹、诊断构造、构建调度与版本缓存**：`desktop/mod_registry.rs`（660 行）与 `web/mods.rs`（611 行）约 75–80% 重复；
- **Mod 启动参数注入、副本级方法拦截（`v1.snapshot.read`/`v1.storage.*`/`v1.command.next`）、权限门控、脱敏状态广播与 `Observations` 埋点**：`desktop/bridge.rs`（562 行）与 `web/mod.rs`（~450 行）两套独立维护。

### 7.2 收薄后的三层职责边界

```text
crates/ewe-core       纯领域内核（Thread/Subagent 状态机、Bot serde_yaml_ng、Project、Memory、HostRegistry、Orchestrator Endpoint）
       ▲
crates/ewe-shell      完整应用壳层与跨端统一网关（单一事实源，零平台依赖；tokio 移入 [dependencies]）
  ├─ engine / layout  ShellEngine、PanelSlot 编译展开与 profiles 解析、expandTarget 铺满、WorkspaceContextSnapshot
  ├─ chrome           TopChromeViewModel（40px 顶栏状态、宽窄双态 merge_side_tabs_in_header、三段视口断点、
  │                   Details 独立 Block 互斥裁决、折叠态后台圆点）
  ├─ workspace        50 步 < / > 浏览历史栈、Chat|Studio Sidebar 模式持久化、Details 开关状态
  ├─ mods::catalog    统一 ModCatalog（目录发现、路径校验、指纹/版本追踪、Bundle/NshPkg 调度、Observations 埋点；
  │                   下沉 ModBuildHook trait 避免依赖 ewe-devtools）
  ├─ gateway          统一 ModSessionGateway（launch_params 构造、副本级 RPC 权限裁决/存储/快照/转发、
  │                   同时支持按 Mod 脱敏推帧与 Web 顶层全量推帧、回调注入 v1.devtools.panel.get）
  └─ module           ShellModule（v1.layout.* / v1.workspace.* / v1.theme.* 一次注册进 HostRegistry）
       ▲
crates/ewe-platform   超薄平台适配层（只做 OS / 顶层 40px 壳栏 / 传输协议翻译，零业务状态机）
  ├─ desktop/         ① 创建 NSH 窗口（TitleBarStyle::Hidden, 40px）并上报原始 title_bar_insets + viewport_width
  │                   ② renderer.rs 直接消费 TopChromeViewModel 绘制 40px 融合顶栏、双态 PanelTabBar 与原生 popup_menu_at
  │                   ③ 将 y >= 40 的 effective_layout() 渲染为 ModSlot 树并托管 HostChannel 转发；保留 .nshpkg 落盘
  └─ web/             ① Axum HTTP/WS 服务、鉴权、CSP 与静态资源分发
                      ② assets/web/index.html 消费 TopChromeViewModel 渲染 40px 顶栏/双态 PanelTabBar/级联菜单，
                         并改用增量 DOM 调和（不破坏 iframe、支持 expanded 清除内联 width、每连接独立 viewport_width）
                      ③ assets/web/mod-frame.html 按 v1.keys.changed 动态转发全部快捷键
```

### 7.3 关键上收与避坑落点
1. **解除 Crate 循环依赖**：`ewe-devtools` 依赖 `ewe-shell`，因此将 `ModBuildHook` trait 下沉至 `ewe-shell::mods::catalog`（`ewe-devtools` 重导出），`v1.devtools.panel.get` 通过可选闭包回调注入 `ModSessionGateway`。
2. **`ModSessionGateway` 双推送模式**：`initial_events` / `dirty_events` 同时支持 Desktop 按 `approved_methods` 脱敏过滤推帧（每 Mod 一 `HostChannel`）与 Web 顶层 WS 全量推帧（含补齐原漏推的 `v1.model_families.changed`），并在 `ewe-core::host::uses_redacted_agent_projection` 中纳入 `v1.agent.subagent.*` 与 `v1.agent.subagent.changed` 脱敏保护。
3. **`PanelSlot` 与现有引擎兼容性修复**：
   - `layout.toggle` / `layout.resize` / `reconcile_with_authored` 直接支持 `LayoutNode::PanelSlot`；
   - `devtools::block_path` 校验改为查询 `effective_layout().root`（而非 `active_layout().root`），确保 `PanelSlot` 展开的动态 Panel 挂载回执正常通过；
   - `ShellEngine.frame_screens` 过滤 `frameOverlay == false` 的内嵌帧（如 `frame/panel-launcher`），不暴露为可弹窗打开的模态屏。
4. **Web 外壳增量 DOM 调和（`assets/web/index.html`）**：
   - 废除 `structureSignatureOf` 变化即 `app.innerHTML = ""` 的粗暴重建，改为按 `node.id` 复用 DOM 与 iframe（非激活 Stack 子页保活隐藏 `display: none`，切 Tab / 切 `thread_type` 不重载 `navigator` 和 `conversation`）；
   - `syncLayoutNodesInPlace` 支持在 `size: { px }` ↔ `flex: 1` 切换时显式清除内联 `width` / `height` 并同步 `flex` 属性，保证 `expanded` 铺满正常生效。

---

## 8. Host RPC、能力白名单与前端 SDK 契约

> 所有新增 RPC 均在 **`ewe-core` / `ewe-shell::module` 一次性注册进共享 `HostRegistry`**，经 `ewe-shell::gateway::ModSessionGateway` 自动贯通 Desktop 与 Web 双端，并同步更新 `crates/ewe-shell/src/draft.rs`（`classify_host_capability`）、`crates/ewe-shell/src/mods/builder.rs`（允许 import 白名单）与 `crates/ewe-core/src/host.rs`（脱敏投影）。

| 接口 / 事件 | 载荷 | 说明 |
|---|---|---|
| `v1.agent.changed`（事件） | `Conversation` 内仅携带轻量 `subagent_runs: SubagentRunSummary[]`（**不含 `transcript`**） | 侧栏、消息卡片、Inbox、折叠态圆点零开销订阅 |
| `v1.agent.subagent.get`（RPC） | `{ conversationId, runId }` → `SubagentRun`（含完整 `transcript`） | `Subagents` 面板选中某项时按需拉取 |
| `v1.agent.subagent.changed`（事件） | `{ conversationId, runId, run / delta }` | 仅由挂载的 `Subagents` 面板订阅并节流渲染（纳入脱敏门控） |
| `v1.agent.subagent.cancel`（RPC） | `{ conversationId, runId, reason? }` | 按 `carrier` 分发至 Sheepcote 或 ACP 定向取消 |
| `v1.agent.subagent.approve`（RPC） | `{ conversationId, runId, requestId, decision }` | 按 `carrier` 分发至独立 session 或父通道透传审批 |
| `v1.agent.subagent.promote`（RPC） | `{ conversationId, runId }` → `AgentState` | 仅 Hosted 可用；运行中/待审批/终态均可原子升级为左侧栏一等 Thread |
| `v1.workspace.mode.get` / `set`（RPC） | `{ mode: "chat" \| "studio" }` | 读写并持久化 `[Chat │ Studio]` 模式，取代全仓 `active_layout === "studio"` 推导 |
| `v1.workspace.mode.changed`（事件） | `{ mode: "chat" \| "studio" }` | 驱动 `navigator`、`conversation`、`activity`、`frame/search` 与顶层 40px 栏同步 |
| `v1.workspace.details.set` / `toggle`（RPC） | `{ open?: boolean }` | 控制独立 `pane-details` Block 显隐（经 `ewe-shell::chrome` 执行视口断点互斥） |
| `v1.workspace.panels.list`（RPC） | `{ slot, conversationId? }` → `{ panels, openTabs, activePanelId, open, expanded, canExpand }` | 查询当前 Surface & `thread_type` 配方解析出的可用 Panel、已打开 Tab 与容器状态 |
| `v1.workspace.panel.open`（RPC） | `{ slot, panelId?, payload?, expanded? }` | 幂等展开容器；指定 `panelId` 时切换并透传载荷，省略时展开至空态启动器或恢复上次 Tab |
| `v1.workspace.panel.expand`（RPC） | `{ slot, expanded: boolean }` | 切换当前可展开 Panel 在 `y >= 40` 下的「铺满整个 Workspace / 还原分栏」 |
| `v1.workspace.panel.close`（RPC） | `{ slot, panelId? }` | 指定 `panelId` 时关闭单个 Tab（全关后回落至空态启动器）；省略时收起整个容器并重置 `expanded = false` |
| `v1.workspace.panels.changed`（事件） | `{ slot, conversationId, panels, openTabs, activePanelId, open, expanded, canExpand, payload? }` | 切 Thread / 切 Surface / 切铺满态 / Tab 变更时刷新 |
| `v1.workspace.history.go`（RPC） | `{ delta: -1 \| 1 }` | 驱动顶栏 `<` / `>` 会话与主视图浏览历史前进/后退 |
| `v1.window.chrome.changed`（事件） | `TopChromeViewModel`（含 `sidebarWidth`, `sideWidth`, `mergeSideTabsInHeader`, `sidebarHidden`, `detailsOpen`, `sideOpen`, `navDot`, `activeTitle`, `canGoBack`, `canGoForward` 等） | 驱动 Desktop `renderer.rs` 与 Web `assets/web/index.html` 顶层 40px 融合顶栏与双态 `PanelTabBar` |

---

## 9. 分阶段实施计划与验收矩阵（M0 → M2，无返工路径）

### M0：壳层职责上收与平台层收薄（纯重构，零产品行为变更）
- **`crates/ewe-shell/src/{mods/catalog.rs, gateway.rs, lib.rs}` & `Cargo.toml`**：将 `tokio` 移入 `[dependencies]`；下沉 `ModBuildHook` trait；落地 `ModCatalog` 与 `ModSessionGateway`（双推送模式 + `v1.devtools.panel.get` 回调注入 + 补齐 `v1.model_families.changed`）。
- **`crates/ewe-platform/src/{desktop/, web/}`**：删除 `desktop/mod_registry.rs`、`desktop/bridge.rs` 与 `web/mods.rs`、`web/mod.rs` 中的镜像重复逻辑（目标净减 1000+ 行），全部切至 `ModCatalog` / `ModSessionGateway`。
- **验收**：现有全仓 `cargo test -p ewe-core -p ewe-shell -p ewe-devtools -p ewe-platform` 与 Web 集成测试 100% 绿灯，确认重构无行为回归。

### M1：领域模型重建、Sheepcote 通用原语、编排控制面与薄 MCP
- **上游 Sheepcote（通用原语）**：落地 `agent.session_open.cascade_cancel: Option<bool>` 与 `agent.session_detach_parent(session_id)` 并更新 `Cargo.lock`。
- **`crates/ewe-core/src/{agent.rs, bridge.rs, bot.rs, host.rs}` & `src/handoff.rs`**：
  - 引入 `serde_yaml_ng` 支持 Bot 嵌套 `workspace_side`；引入轻量 HTTP Server/Client 依赖、`getrandom` 与共享 Windows ACL 原语；
  - `AgentTurnState` 增补 `Interrupted`；`src/handoff.rs::DATA_SCHEMA_VERSION = 2` + `conversations.json` `schema_version = 2` 自动备份升级；
  - 落地开放 `thread_type` + `capability_tags`、`ThreadOrigin`、`SubagentCarrier`（含 `projected_seq / active_channel / history_incomplete`）、`SubagentRun`、`StepLink`、`BackendSessionRoute`、10 分钟审批超时 + 优雅挂起自动唤醒、运行中/待审批/终态一键 Promote（调 `session_detach_parent` + 原子迁移流与审批 + 保持既有 MCP 集合）、推迟至 Bridge 对账后的重启自愈、不级联删除独立子 Thread；删除 1500+ 行旧伪会话与同步文件胶水；
  - 落地常开 `Orchestrator Endpoint`（`127.0.0.1:0` HTTP/1.1 JSON-RPC + 10s 分块心跳 + 稳定 `<conversation_id>.json` 每轮原子覆写 token + 强制收紧 `@ewe` 白名单 `bot_tag` + 继承 `ewe-devtools` 会话句柄 + 兼容兄弟 git worktree `cwd`）；
  - 更新 `uses_redacted_agent_projection` 与 `v1.agent.subagent.*` RPC。
- **`src/orchestrator_mcp.rs`、`crates/ewe-bridges/src/sheepcote/daemon.rs`、`.agents/bots/{ewe,coordinator}.md`**：
  - 新增薄 `src/orchestrator_mcp.rs`（含分块心跳转译为 MCP `notifications/progress`），删除 `src/subagent_mcp.rs`；
  - 更新 `daemon.rs` 白名单与 `main.rs` 分发为 `orchestrator mcp`（`ewe-orchestrator`），对外部自管 Worker 增加白名单检测提示；更新 `@ewe` / `@coordinator` 提示词。
- **验收**：`ewe-core` / MCP / 权限边界（`@ewe` 无 `bot_tag` 拒权、兄弟 worktree 放行、Promote 迁移与 `session_detach_parent`、重启对账）全绿 + 真实 Sheepcote Bridge 端到端闭环验证。

### M2：统一布局、`PanelSlot`、方案 A 顶层 40px 融合顶栏与新 UI 一次性切换
- **`crates/ewe-shell/src/{layout.rs, engine.rs, chrome.rs, workspace.rs, module.rs, draft.rs, paths.rs}` & `crates/ewe-devtools`**：
  - 落地 `LayoutNode::PanelSlot`（内置 `profiles`、展开纯内容 `DynamicStack` + 标记内嵌的 `frame/panel-launcher`）、`expandTarget` 铺满、`WorkspaceContextSnapshot`、`TopChromeViewModel`（含 `merge_side_tabs_in_header` 双态判定与三段视口断点 `≥1360` / `<1360` 互斥 / `<960` 覆盖）、50 步 `<`/`>` 历史栈与 `Chat | Studio` 模式状态；
  - 一次注册 `v1.workspace.{mode, details, panel, history}.*` 并更新 `classify_host_capability`、`devtools::block_path`（查 `effective_layout()`）、`draft.rs` / `ewe-devtools` 原生对接 `PanelSlot("workspace-side")`（解除 `toolbox` 字节比对硬编码）、`paths.rs`（清理旧 Mod 并将旧 `default_layout = "studio"` 迁回 `"main"`）。
- **`crates/ewe-platform/src/{desktop/renderer.rs, web/}` & `assets/web/{index.html, mod-frame.html}`**：
  - Desktop 端启用 `TitleBarStyle::Hidden`（40px），在 `renderer.rs` 顶层消费 `TopChromeViewModel` 渲染 40px 融合顶栏、宽窄双态 `PanelTabBar` 与原生级联 `popup_menu_at`（`☰` / `标题 ···` / `+`），所有 `ModSlot` 布局于 `y >= 40` 下方；
  - Web 端在 `assets/web/index.html` 渲染同构 40px 顶栏、双态 `PanelTabBar` 与级联菜单，重构为按 `node.id` 增量 DOM 调和（修复切 Tab 重载与 `expanded` 清除内联 `width`，每连接独立 `viewport_width`）；`mod-frame.html` 改为按 `v1.keys.changed` 动态转发快捷键。
- **`crates/ewe-shell/sdk/` & `defaults/`**：
  - 更新 TS SDK（含 `useWorkspacePanel`、`v1.agent.subagent.*`、`v1.workspace.mode.*` 与新图标）及 `builder.rs` 允许 import 白名单；
  - 新建 `defaults/frame/panel-launcher/`、`defaults/mods/subagent-pane/`、`defaults/mods/details/`（独立 Block）；
  - 删除 `defaults/layouts/studio.json`、`defaults/mods/conversation/inspector.tsx`、`defaults/mods/context/`、`defaults/mods/studio-topbar/`、`defaults/mods/studio-statusbar/`，以及各 Mod 旧顶栏与重复 `RIGHT_STACK_TABS`；
  - 落地唯一 `defaults/layouts/main.json`、`defaults/keys.json`、`defaults/frame/palette/index.tsx`；升级 `navigator`（`+ New Project` + 分组折叠 Thread + 底脚 Stop）、`conversation`（精简底部环境条，彻底移除 `tok/s` 与 token/cache 微条）、`review`（收敛为纯权限审批中心）、`activity` / `frame/search`（改用 `v1.workspace.mode`）；升级 `--mock` 夹具、全量扫描的 `compiles_all_shipped_mods_and_frames_for_web` 与 `tests/devtools-web.cjs`。
- **验收**：
  - `cargo test -p ewe-core -p ewe-shell -p ewe-devtools -p ewe-platform` 与 `compiles_all_shipped_mods_and_frames_for_web` 全绿；
  - Desktop（Windows + macOS）与 Web 双端 `--dev-defaults` 按 `ui-inspect` 验收：亮/暗主题、全屏三段融合顶栏 ↔ 非全屏二段下沉顶栏无缝切换、Sidebar 折叠零跳动 + `[│]•` 后台圆点、Windows 11 三键 + Snap Layouts + 拖窗/顶边缩放 + 原生多级 `☰` 菜单、4 个主视图共享 40px 顶栏、`[Chat │ Studio]` 零重载切换、`Details` 独立 Block 与 `workspace-side` 三段断点联动、`⤢/⤡` 铺满还原、审批四处同步上浮、运行中/终态一键 Promote。

### M3（可选进阶）：Workspace 多 Pane 自由编排与双 Thread 分屏
- 解耦 `conversation/store.ts` 对单一全局 `activeConversationId` 的依赖；
- 支持 Alt/Option 点击侧栏双开 Thread 分屏与 Side Chat。
