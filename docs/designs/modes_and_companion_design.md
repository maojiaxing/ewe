# ewe 三层对话模式、边栏与 `pixelEwe` 桌面悬浮伴随体设计规范

**状态**：Final（已对齐产品决策、现有代码库基线与 16 项架构评审收口）  
**适用范围**：`crates/ewe-core`、`crates/ewe-shell`、`crates/ewe-platform`、`defaults/app`、`defaults/extensions`、`defaults/frame`、`defaults/layouts/main.json`、`defaults/keys.json`  
**关联文档**：
- 自进化安全红线与架构底座：[rsi_design.md](rsi_design.md)
- `Thread` / `Subagent` 语义拆分与融合顶栏骨架：[thread_subagent_workspace_design.md](thread_subagent_workspace_design.md)
- Ultimate 高密度元控制面视觉与信息架构参考：[studio_layout_design.md](studio_layout_design.md)
- 单树扩展与共享运行时契约：[single_tree_extensions_design.md](single_tree_extensions_design.md)
- DevTools 配对、草稿预览与受信任启用：[devtools_design.md](devtools_design.md)

---

## 1. 背景与总体产品架构

### 1.1 现状诊断

当前 `ewe` 顶栏虽然已提供「聊天模式（`chat`） / 代码模式（`studio`）」双态开关（`defaults/app/chrome.tsx`），但底层与交互存在三处结构性耦合：

1. **模式语义混杂**：`studio` 同时承担「用户业务代码开发」与「`@ewe` 修改 `ewe` 自身（元自进化）」两种截然不同的工作流，导致 `Chat / Code / 自进化` 三者心智打架。
2. **边栏与对话框未真正分化**：`Chat` 模式的对话框（`defaults/extensions/conversation/composer.tsx`）仍暴露 `Machine`、`Choose folder`、`Agent Profile`、`Auto / Manual` 等工程表单；而 `Code` 模式右侧 `defaults/extensions/toolbox/index.tsx` 仍是 `Terminal / Browser / Editor` 占位骨架，缺少真实的 Diff 审阅、PTY 终端与 Worktree 并发隔离。
3. **`@ewe` 入口形态过重**：`@ewe` 本质是硬只读的轻量总控与分诊者（`.agents/bots/ewe.md`），核心节奏是「随手唤出 → 一句话交代 → 非阻塞派发后台 `@coordinator` → 冒泡提醒」，不应与主工作流争抢一级主模式。

### 1.2 三层正交架构

`ewe` 采用**「双主工作模式 + 正交元伴随层」**的三层架构：

| 层级 | 定位 | 参考基准 | 入口与形态 | 核心交付物 |
| :--- | :--- | :--- | :--- | :--- |
| **一阶主模式：Chat** | 通用思考、调研、写作、知识管理与轻量协作 | Claude Desktop Chat | 顶栏主模式开关之一；极简对话流 + Project / Memory + Artifact 侧栏 | 文本结论、**Artifact**（文档/图表/隔离沙箱交互原型）、独立产出物 |
| **一阶主模式：Code** | 严肃软件工程与多仓库并行开发工作台 | Claude Desktop Code | 顶栏主模式开关之一；仓库锚定 + 并行 Thread/Worktree + Diff / Terminal / Preview + 四档权限 | **可审阅的 Git Diff**、通过测试的仓库变更、Commit / PR |
| **二阶正交元层：`@ewe`** | `ewe` 个人壳层管家与自进化总控（原 Studio 元能力） | **Ultimate**（控制面）+ 桌面悬浮伴随体 | **`pixelEwe` 桌面悬浮可自由拖动小羊**（L0 桌宠本体 → L1 随身轻气泡 → L2 独立 Ultimate 双边栏控制面） | 默认工作台热迭代、独立扩展草稿预览与激活、记忆治理与诊断 |

### 1.3 五条架构不变量

1. **用户工作与元进化正交解耦**：`Chat` 与 `Code` 专心服务用户自身工作；修改 `ewe` 自身统一经由 `pixelEwe`（`@ewe`）完成，在任意模式下随时唤起，不抢占主窗活跃会话、不污染主窗历史栈。
2. **Sidebar 仅列一等 Thread**：严格延续 `thread_subagent_workspace_design.md`，短命 Subagent 永不污染任何模式的侧栏，只通过状态胶囊投影并收口至右侧 `Subagents` 面板。
3. **小羊分层自保、权限最小化**：`pixelEwe` 属于宿主受保护框架层（`defaults/frame/ewe-companion/` + 固定壳层 `defaults/app/desktop.tsx`），禁止普通扩展或草稿覆盖，并对 `app` 与 `frame/ewe-companion` 启用宿主 Last Known Good 自动回退与壳层急救重启入口；桌面原生窗口/托盘/全局热键权限严格锁定在固定壳层，不向普通扩展泄漏。
4. **受信任审批红线不可越界**：无论在 `Chat`、`Code` 还是 `pixelEwe` L1/L2，DevTools 配对、项目信任授权、独立扩展正式启用、活跃 Agent 授权撤销与核心换版确认均严守 `rsi_design.md`，仅在受信任壳层（Desktop `ewe _trusted-ui` / Web 顶层 `#trusted-approval-bar`）完成。
5. **单树双端一致，Web / Linux 优雅降级**：Desktop 与 Web 共享同一套状态机、业务协议与 L0/L1/L2 TSX 组件；仅在窗口容器层做平台薄适配（Desktop 为 NSH 原生多窗口，Web 为应用 iframe 内 NSH 根层绝对定位悬浮，Linux 沿用 Web 视口内悬浮路径）。

---

## 2. 领域模型、多域状态机与持久化

### 2.1 `WorkspaceMode` 与 `SessionScope` 解耦（Phase 1A 一步到位）

在 Phase 1A 一次性将二值耦合的 `"chat" | "studio"` 演进为两个正交概念，不引入中间过渡态：

```rust
// crates/ewe-shell/src/workspace.rs
// 顶栏主工作台模式（二值，服务用户一阶工作）
pub enum WorkspaceMode {
    Chat, // "chat"
    Code, // "code"
}

// crates/ewe-core/src/agent/mod.rs
// 会话所属作用域（三值，严格隔离侧栏归属与活跃会话槽位）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    #[default]
    Chat, // 仅出现在 Chat 侧栏
    Code, // 仅出现在 Code 侧栏
    Ewe,  // 彻底从主工作台侧栏剥离，仅出现在 pixelEwe L1/L2 中（含 @ewe 与 @coordinator）
}
```

* **Thread 归属（基线实现：`orchestrator.rs`）**：`@ewe` 主会话及 `@ewe` 通过 `thread_spawn(bot_tag: "coordinator")` 派发的子 Thread，默认写入 `SessionScope::Ewe`；用户在 `Code` 模式下触发的普通编排会话仍归属 `SessionScope::Code`。
* **干净升级策略（不背历史会话兼容包袱）**：
  * 不保留旧 `"studio"` 历史会话迁移分支，直接将 `CONVERSATIONS_SCHEMA_VERSION` 与 `src/handoff.rs::DATA_SCHEMA_VERSION` 同步递增为 `3`；
  * 启动时沿用 `AgentManager::load_or_new` 现有行为：检测到旧版 v2 `conversations.json` 自动备份（如 `conversations.v2.bak.json`）并干净初始化；
  * `workspace.json` 若读取到非 `"chat" | "code"` 的旧模式值，直接回退为默认 `"chat"`；
  * 同步更新 `crates/ewe-shell/sdk/`（`WorkspaceMode`、`SessionScope`）与自动生成的 `defaults/ewe.d.ts`。

### 2.2 多域活跃会话状态机与受信任审批全量扫描

现有 `AgentManager` 仅维护单个全局 `active_conversation_id`，会与「主工作台 + 正交 `pixelEwe` 窗口并行交互」及「Chat / Code 独立现场记忆」产生直接冲突。本设计将其演进为**按域分槽模型**：

```rust
// crates/ewe-core/src/agent/mod.rs
pub struct ActiveConversationsByScope {
    pub chat: String,
    pub code: String,
    pub ewe: String,
}
```

* **读写隔离**：
  * `v1.agent.active.get` 返回 `activeByScope: { chat, code, ewe }`，同时保留 `activeConversationId` 作为当前主工作台 `workspace.mode` 对应域的兼容投影；
  * `v1.agent.active.set` 携带 `scope` 时仅更新该域槽位；`pixelEwe` L1/L2 仅读写 `scope = "ewe"`，**绝不修改 `chat / code` 槽位，也不触发主窗 `WorkspaceState.history` 入栈**；
  * `defaults/extensions/conversation/store.ts` 新增 `boundScope?: SessionScope`（或 `boundConversationId`）：主工作台绑定当前 `workspace.mode()`，`pixelEwe` L1/L2 绑定 `"ewe"`，支持 Desktop 双窗口并排同时交互而不互抢状态。
* **受信任审批快照全量扫描（安全必改）**：
  * `crates/ewe-platform/src/desktop/trusted_ui.rs::capture_trusted_approvals` 与 `crates/ewe-platform/src/web/mod.rs` 不再只检查单一 `active_conversation_id` 的 `dev_session_context`，改为扫描 `AgentManager` 中**所有**存在活跃 DevTools 授权的会话，向受信任审批壳层输出 `active_agent_grants: Vec<TrustedActiveAgentGrant>`；
  * 确保即使用户主窗停留在普通 `Code` / `Chat` 会话，后台 `@ewe` 或 `@coordinator` 持有的 DevTools 授权也始终清晰可见并可一键撤销。

### 2.3 `Project` 统一实体与双面呈现

`Project`（`crates/ewe-core/src/project.rs`）作为跨 `Chat` 与 `Code` 共享的一等实体，不拆成两张表，而是按当前 `WorkspaceMode` 突出不同属性：
* **在 Chat 模式中**：突出 `name`、`description`、`instructions`（系统指令）、关联参考资料与专属 `Memory`。
* **在 Code 模式中**：突出 `workspace_path`（关联仓库目录）、默认远程主机（`machine_id`）、默认分支/Worktree 策略与工作区信任状态（`trust.rs`）。

### 2.4 公共导航与 Surface 归属

| 入口 / Surface | 归属位置 | 说明 |
| :--- | :--- | :--- |
| **`Search`** | Chat 左栏 + Code 左栏 + 全局 `Mod+K` | 默认优先当前模式会话，支持一键切为跨模式检索 |
| **`Inbox`（权限审批中心）** | Code 左栏（带未读徽标）+ `pixelEwe` 气泡提醒 + 命令面板 | 底层聚合全三域（`Chat / Code / Ewe`）的 `PendingPermission`，确保任意后台 `@coordinator` 或 Subagent 的 `waiting_permission` 永不遗漏 |
| **`Tasks`（长任务检查点）** | Code 左栏 + 命令面板 | 聚焦中断恢复、未证实副作用核对与定时任务 |
| **`Library / Artifacts`** | Chat 左栏 | 聚合 Chat 模式产出的独立文档、图表与交互原型 |
| **`System / DevTools`** | **`pixelEwe` L2 控制面内置全宽视图**（及命令面板） | 移出日常 Chat / Code 左栏；从 L2 内点击 `System ↗` 直接在 L2 窗内铺满展示，不切换主工作台栈 |

---

## 3. `pixelEwe` 桌面悬浮伴随体规范（高优先级）

### 3.1 窗口形态与自由拖动契约

1. **完全自由停放（已锁定）**：
   * 用户可按住小羊本体拖动到任意显示器的任意位置，**松手即停（不做边缘磁吸或自动贴边）**。
   * **防丢失边界钳制**：松手时基于 NSH `displays()` 的 `visible_bounds` 校验可见屏幕区域，确保小羊完整停留在某块有效屏幕内，不会被拖到屏幕外抓不回来。
   * **多屏坐标持久化**：将 `{ display_id, x, y, screen_w, screen_h }` 持久化到 `$XDG_STATE_HOME/ewe/companion.json`；重启时结合 `WindowPlacement` / `displays()` 复原；若原外接屏已断开，安全回落至主屏右下角默认锚点。
2. **手势拖动与点击消歧实现机制**：
   * 首选采用 **JS 指针跟踪 + 4px 位移阈值消歧 + 节流 `WindowRef.setBounds`**：按下记录初始屏幕坐标与窗口原点，位移 `<= 4px` 松手判定为单击（切 L1 气泡）；位移 `> 4px` 进入窗口拖动，按屏幕增量更新 `setBounds`，松手钳制并持久化；
   * Phase 1A 须在 macOS / Windows 真机核验跨出 `64×64` 窗口边界时的指针捕获与混合 DPI（`scale_factor`）精度；若某平台存在原生指针捕获限制，则该平台降级为原生 `desktop={{ windowDrag: true }}` 拖动 + Hover 极简微动作环触发气泡/控制面。
   * 双击 → 打开/聚焦 **L2 `@ewe` 控制面**；
   * 右键菜单（极简）：`展开 @ewe 控制面`、`聚焦主工作台（Chat / Code）`、`静音状态提醒`、`重置小羊位置`、`隐藏小羊`、`退出 ewe`。
3. **非侵入焦点策略**：
   * L0 窗口配置 `focusable: false`、`activate: false`，拖动与悬停不抢夺用户当前正在使用的外部 IDE/浏览器键盘焦点；仅在展开 L1 输入框或 L2 控制面时获取输入焦点。

### 3.2 三级渐进形态（L0 → L1 → L2）

#### L0：桌宠本体（常驻态）
* **尺寸与外观**：约 `48×48` ~ `64×64` 逻辑像素无边框透明置顶窗（`frame: "none"`、`transparent: true`、`shadow: false`、`level: "floating"`、`taskbar: false`、`workspaces: "all"`），绘制 `pixelEwe` 像素小羊与极简状态微徽标。
* **四态视觉反馈**：
  * `idle`：静息态，低存在感；
  * `working`：存在运行中的 `@coordinator` 任务时显示温和呼吸/工作态指示；
  * `waiting`：存在待审批权限、待确认 `DecisionCard` 或就绪的 `Memory Candidate Diff` 时，亮 `colors.working` / `colors.blocked` 角标并可冒短提醒；
  * `notice`：热更新生效、编译失败回退或后台 Worker 有新版本时短时提示。

#### L1：随身轻气泡（单击小羊）
* **窗口形态**：Desktop 为 `WindowKind::Popup`（`closeOnEscape: true`、`closeOnBlur: true`、`taskbar: false`）；Web 为视口内绝对定位浮层。
* **智能象限定位**：基于小羊当前屏幕坐标与所属显示器的 `visible_bounds` 自动决定气泡弹出方向（靠右向左弹、靠下向上弹），确保完整落在工作区内不裁切。
* **承载内容**（控制体积，不做重表单）：
  * `@ewe` 极简输入框（绑定 `scope = "ewe"`）+ 最近少量主对话消息；
  * 进行中的 `@coordinator` 胶囊条（点击可直达 L2 对应任务）；
  * 存在待审批/待确认项时的快捷跳转条（指向受信任审批栏或对应决策卡）；
  * 右上角「展开控制面（L2）」按钮；点击外部区域或按 `Esc` 收起。
* **“所见即所问”现场上下文注入协议（全模式可用）**：
  * 气泡输入框默认勾选只读脱敏的「当前 UI 现场快照」胶囊（用户可单击取消）；
  * **非 DevTools 采集链路**：常驻 `ShellEngine` 直接提供 `workspace_mode`、`active_surface`、当前布局槽位与活跃面板元数据，前端 `defaults/app/index.tsx` 内存维护最近 5 条 `errorSignal` 摘要；开启 DevTools 时额外补充扩展 `revision`；
  * **结构化注入**：勾选时由 `v1.agent.send` 携带独立可选字段 `uiContext?: UiContextSnapshot`（取消勾选则不传），后端在 `build_turn_prompt_blocks` 中拼接为只读 `<ui_context>` 系统块供当轮参考，**不污染用户可见消息气泡原文**；字段严格白名单脱敏，**严禁附带用户聊天正文、本地密钥、环境变量或 DevTools 配对凭据**。

#### L2：`@ewe` 完整控制面（Desktop 锁定独立窗口）
* **窗口形态锁定**：
  * **Desktop 端锁定为独立 `WindowKind::Normal` 窗口**（记忆尺寸与屏幕位置，可与主工作台并排或放副屏，天然兼容 M2 关主窗后常驻；内部自持全宽 `System / DevTools` 视图，点 `System ↗` 不切主工作台栈）；
  * **Web 端**为视口内全屏/大模态覆盖层，关闭后无损回到原 `Chat / Code` 滚动位置与草稿。
* 完整承载第 4.4 节定义的 Ultimate 风格左右边栏与主对话区（绑定 `active_by_scope.ewe`）。

### 3.3 生命周期与退出策略（已锁定）

由于 NSH 0.11.0 现有配置为 `{"quitMode":"lastWindowClosed"}`，当 L0 小羊作为独立 `<Window>` 运行时，仅关闭主工作台窗口并不会自动退出应用。因此由 `defaults/app/desktop.tsx` 统一接管主窗关闭事件（主窗设 `closeOnPress: false`，监听 `onClosePress`），由显式策略 `CompanionLifecyclePolicy` 控制：

* **当前阶段（M1：`FollowMainWindow`）**：
  * 主窗收到关闭请求时，同步关闭 L0/L1/L2 所有伴随窗口并调用 `Application.quit()`，保证关闭主工作台即干净退出应用。
* **后续预留（M2：`ResidentInTray`）**：
  * 切换 NSH `Application.setQuitMode("explicit")` 并启用 NSH 原生 `Tray` 托盘图标；
  * 主窗收到关闭请求时仅隐藏主窗口，保留 L0 小羊与 L1/L2 独立可用；点击托盘图标或小羊右键「聚焦主工作台」可重新唤起主窗，点「退出 ewe」才真正退出。

### 3.4 双端实现边界、NSH 权限收敛与分层自保规则

* **Desktop（macOS / Windows）——直接复用 NSH 0.11.0 原生能力**：
  * 经核验 `nsh-core 0.11.0` 原生已具备所需全部窗口与桌面能力（`Window`、`WindowKind::Panel|Popup|Overlay`、`frame: "none"`、`transparent`、`shadow: false`、`level: "floating"`、`taskbar: false`、`focusable/activate: false`、`workspaces: "all"`、`displays()`、`WindowRef.setBounds()`、`WindowPlacement`、`Tray`、`GlobalShortcut`、`QuitMode::Explicit`）。
  * 在 `crates/ewe-platform/src/desktop/host.rs` 中将主 Bundle 能力由 `{"host":true,"picker":true}` 扩展为受控白名单：开启 `application: true` 与 `windows: { kinds: ["normal","panel","popup"], levels: ["normal","floating"], max: 4 }`（暂不开放全局 click-through `overlay` 与 `screenSaver` 层级）。
  * **编译期安全收敛（防止普通扩展提权）**：在 `crates/ewe-shell/src/mods/builder/extension.rs::check_module` 中**禁止普通扩展（`Builtin / Project / User`）导入 `nsh/desktop`**；原生窗口、托盘、全局热键与 `Application.quit` 权限严格收口在受宿主控制的固定壳层 `defaults/app/desktop.tsx`，仅通过受控回调/窄接口承载 `defaults/frame/ewe-companion/` 的内容渲染。
* **Web 端与 Linux 降级方案**：
  * **Web 端**：业务应用运行在 `assets/web/index.html` 的 `<iframe sandbox="allow-scripts">` 内；L0/L1/L2 全部渲染在 iframe 内 `defaults/app/index.tsx` 根层（`position: absolute`，天然位于顶层外壳 `#trusted-approval-bar` 之下），100% 复用 TSX，支持视口内任意自由拖动、防越界钳制、`localStorage` 位置记忆，并在外层 `#preview-dock` 打开时自动避让右下角区域。
  * **Linux 端**：当前桌面宿主尚未接入原生窗口事件循环，沿用 Web 模式与视口内悬浮路径（未来接入原生窗时在 Wayland 下同样降级为视口内悬浮）。
* **分层自保与安全边界**：
  * 明确同 VM 边界：将小羊归属 `defaults/frame/ewe-companion/`（套独立 `ErrorBoundary`、禁止独立扩展/草稿覆盖或卸载），可完全隔离普通面板扩展的渲染崩溃；
  * 针对主应用编译失败或 `--dev-defaults` 热更改坏 `defaults/app` / `defaults/frame/ewe-companion` 的极端场景，由宿主 Rust 层缓存上一份成功构建产物（**Last Known Good 自动回退**），并在原生应用菜单与 Web 顶层 `index.html` `#status` 提供独立于 VM 的「安全回退 / 重载」兜底按钮；
  * 任何人工审批（配对、启用、项目信任、活跃 Agent 撤销、核心换版）继续独占运行于 `ewe _trusted-ui`（Desktop）与 `#trusted-approval-bar`（Web），小羊仅作提醒与唤起。

---

## 4. 三模式左右边栏规范

### 4.1 总览对比

| 维度 | Chat 模式（参考 Claude Chat） | Code 模式（参考 Claude Code） | `@ewe` L2 控制面（参考 Ultimate） |
| :--- | :--- | :--- | :--- |
| **左栏核心对象** | 话题、Projects、内容资产 | 并行编码会话、仓库/分支、审批与任务 | `@ewe` 总控、`LANDED`、`Memory` 摘要、`@coordinator` |
| **左栏组织方式** | `Pinned` / `Projects` / `Recents`（时间序） | 按 **仓库/目录** 或 **状态** 筛选分组 + `Archived` | `EWE @ewe` → `LANDED` → `Memory 卡` → `IN FLIGHT` → `CONCLUDED` |
| **左栏条目密度** | 低密度（仅标题 + 轻状态点） | 中高密度（标题 + 分支/Worktree + 环境 + `+add -del` + Subagent 胶囊 + PR/CI） | 高密度（标题 + 彩色模块 Tag + `+add -del` + Subagent 胶囊 + 相对时间） |
| **右栏默认行为** | **默认收起**，产出 Artifact 时按需滑出 | **按需多 Tab 常驻**，服务改码→验证→审 Diff 闭环 | **默认展开 `Activity`**，服务自进化可观测性与记忆治理 |
| **右栏面板组** | `Artifact` / `Memory` / `Project 资料` / 轻量 `Details` | `Changes (Diff)` / `Terminal` / `Preview` / `Subagents` / `Context` | `Activity` / `Memory (含 Dreaming Diff)` / `Subagents` / `System & Preview` |

### 4.2 Chat 模式边栏与 Artifact 契约（参考 Claude Desktop Chat）

* **左栏（`defaults/extensions/navigator/chat-sidebar.tsx`，宽 `240–264px`）**：
  1. 顶部极简动作区：`New chat`、`Search`、`Projects`、`Library / Artifacts`（历史内容产物聚合页）。**不展示 `System / DevTools` 与 `@ewe`**。
  2. 分组列表：
     * `PINNED`：置顶的高频对话；
     * `PROJECTS`：项目列表（每项带计数与快捷 `+` 新建会话）；
     * `RECENTS`：按 `Today / Yesterday / Last 7 days` 展示近期对话，顶部配轻筛选器；
     * 单行 Hover 菜单：`Pin / Unpin`、`Rename`、`在 Code 中落地（Hand off）`、`Delete`。
* **右栏（`workspace-side` Chat / `chat:project` profile，默认 `hidden: true`）**：
  1. **`Artifact` 面板**：当对话带有 `capability_tags: ["has:artifacts"]` 时自动滑出，支持版本切换、全屏铺满、复制与导出。
  2. **`Memory` / `Project 资料`**：查看与编辑当前 Project 的 `instructions` 与关联记忆。
  3. **轻量 `Details` 抽屉**：仅呈现所属 Project、已启用 Skills / MCP Connectors 与引用记忆（隐藏 Host、Branch、Worktree 等工程字段）。
* **Artifact 产出、存储与隔离渲染沙箱契约**：
  * **产出与存储**：支持专用 Artifact 工具输出与受控结构化代码块提取双通道，生成带 `artifact_id / version / title / kind (markdown | html | svg | mermaid | table | code)` 的独立实体，持久化在 `<data_dir>/artifacts/<conv_id>/`；**绝不塞入 `conversations.json` 与 `v1.agent.changed` 全量广播**，前端通过 `v1.artifacts.list / get` 按需拉取。
  * **安全渲染沙箱**：Markdown、代码块、表格由原生 NSH 组件直接渲染；**可执行 HTML / SVG / 交互原型绝不进入主 QuickJS VM 或同源上下文**，强制在无宿主桥接、无网络访问的隔离沙箱中渲染（Web 端为 `<iframe sandbox="allow-scripts">` 且禁 `allow-same-origin`；Desktop 端为无主机注入且封锁外网的独立沙箱 WebView）。

### 4.3 Code 模式边栏与工程后端契约（参考 Claude Desktop Code）

* **左栏（`defaults/extensions/navigator/code-sidebar.tsx`，宽 `264–280px`）**：
  1. 顶部工程导航：`New session`（带快速选择仓库/Worktree 下拉）、`Search`、`Inbox`（全局待审批徽标）、`Tasks`（Checkpoints）。**不展示 `System / DevTools` 与 `@ewe`**。
  2. 筛选与分组条：支持按 **状态（All / Running / Waiting）** 与 **维度（按仓库 / 按活跃时间）** 切换。
  3. 并行会话卡片：
     * 状态点 + 单行标题；
     * 次行元数据：分支/Worktree 标签（如 `⎇ wt/sidebar`）+ 环境标记（`Local / SSH / Cloud`）+ `+add -del` 实时变更计数（点击直开右栏 Diff）；
     * 状态胶囊：待审批最高优显示 `waits on you`；有活跃子代理显示 `● N agents`（点击直开右栏 `Subagents`）；关联 PR 时显示 PR/CI 状态。
  4. 贴底区：`▸ ARCHIVED · N` 归档折叠组（PR 合并或手动 `concluded` 后收纳入此）+ 极简连接态与全局 `⏹ Stop`（仅存在活跃任务时显示）。
* **右栏（`workspace-side` Code profile，替代当前占位版 `toolbox`）及对应后端契约**：
  1. **`Changes / Diff`（核心）**：相对基准（`HEAD` 或本回合增量）的变更文件树、`+add -del`、行级 Diff 审阅、单文件撤回、**选中代码行留评一键回灌当前 Thread**。
     * **后端与远程边界**：在 `ewe-core` 新增 `v1.git.status`、`v1.git.diff`、`v1.git.revert_file`；本地 `cwd` 直接由宿主执行受控 `git` 只读/单文件操作；远程 `machine_id` 优先探测并调用 Bridge RPC，若目标远程节点未开放 Git Diff RPC，面板清晰提示并降级展示 Agent 上报的 `+add -del` 统计。
  2. **`Terminal`**：绑定当前会话 `cwd` / Worktree 的真实交互式 PTY。
     * **后端桥接**：扩展 `crates/ewe-core/src/terminal.rs`，补齐 `v1.terminal.attach`、`v1.terminal.input`、`v1.terminal.resize`、`v1.terminal.detach`，复用 `Bridge::open_stream("terminal.attach")` 将双向字节流与尺寸事件经 `HostChannel` / Web WS 桥接至 `nsh-base` 的 `<Terminal>` 组件（同时在平台层接入 `TerminalEmulatorFactory`）。
  3. **`Preview / Browser`**：本地 Web 应用实时预览窗格。
     * **安全与降级边界**：Desktop 主应用在 `desktop/host.rs` 声明受限 `capabilities.webview`（默认放行 `localhost` / `127.0.0.1` 预览目标）；Web 端若目标本地服务设置了 `X-Frame-Options` / CSP 禁止嵌入，提供一键新标签页打开降级。
  4. **`Subagents`**：当前 Thread 下挂 Hosted / Embedded 子代理的实时观测、审批、停止与一键 Promote 为独立 Thread。
  5. **`Details / Context` 抽屉**：Host、Directory、Branch/Worktree、可展开编辑的 `AGENTS.md`、Model & 权限挡位、Context 占用条与一键 `/compact`；当绑定 `Project` 时附带 Project 摘要与 `Memory` 快捷入口。

### 4.4 `@ewe` L2 控制面边栏（参考 Ultimate）

承接 `studio_layout_design.md` 的高密度设计，同时遵循「Sidebar 不塞伪子会话」不变量：

* **左栏（`280px`）**：
  1. `EWE @ewe` 常驻总控行（`[E]` 徽章 + 状态词 + 相对时间，点击直达主协调会话）；
  2. `▾ LANDED <N>` 折叠组：已验证生效的自进化记录（彩色模块 Tag + `+add -del` + 相对时间，无数据时自动隐藏）；
  3. `Memory` 摘要卡片：直连 `ewe` 作用域记忆统计（`N/150`、`decisions · facts · lessons`，存在 Dreaming 候选 Diff 时亮 `colors.working` 圆点，点击直开右栏 `Memory`）；
  4. `▾ IN FLIGHT <N>` 活跃 `@coordinator` 任务列表：仅列一等 `@coordinator` Thread（状态点 + 标题 + 彩色 Tag + `+add -del` + `● N agents` / `waits on you` 胶囊）；
  5. 贴底固定区：当前选中任务最新回复 3 行速览 + `▸ CONCLUDED · <N>` 归档折叠栏 + 运行遥测微条（`● live gen N`、Worker 版本状态、全局 `⏹ Stop`）。
* **右栏（`360px`，4 Tab 自适应头：激活显示图标+标题，非激活缩为纯图标）**：
  1. **`Activity`（默认）**：`all | landed | branches | problems` × `24h | 7d | all` 高密度事件流，右上角 `System ↗` 直接在 **L2 窗口内** 切换为全宽 `frame/devtools` 控制台（不打断主工作台）；
  2. **`Memory`**：`ewe` / `global` 记忆条目管理 + Dreaming `Candidate Diff` 对比与 `Apply / Discard`；
  3. **`Subagents`**：当前 `@coordinator` 派发的 `Explorer / Designer / Developer / Reviewer` 执行观测与审批；
  4. **`System & Preview`**：隔离草稿预览（Preview Harness）、五层宿主证据（构建 / 挂载 / 可见 / 行为 / 正式生效）、Telemetry 自省与一键回滚。

### 4.5 `defaults/layouts/main.json` 与 `workspace-side` 配方解析升级

保持单一主布局树，不恢复割裂的 `studio.json`：
* `navigator` 根据 `workspace.mode()` 渲染 `chat-sidebar.tsx` 或 `code-sidebar.tsx`；
* **`workspace-side` 配方组合键解析**：将 `crates/ewe-shell/src/workspace.rs` 的解析优先级升级为：
  `Bot frontmatter workspace_side` > `profiles["{scope}:{thread_type}"]` > `profiles["{scope}"]` > `profiles["{thread_type}"]` > `profiles["default"]`
  （`WorkspaceContextSnapshot` 补充 `session_scope` 与 `has_project`）；
  * `main.json` 定义 `chat`、`chat:project`、`code` 三套配方；绑定了 `Project` 的 `Code` 会话命中 `code` 配方（保留 `Changes / Terminal / Preview / Subagents`），同时按 `when: "hasProject"` 挂载 `Memory` 面板，彻底避免与 Chat Project 配方冲突；
* `@ewe` 的 L0/L1/L2 独立归属 `defaults/frame/ewe-companion/`，不与主工作台布局树耦合。

---

## 5. 对话框（Composer）、权限阶梯与 Worktree 规范

### 5.1 三模式 Composer 选项矩阵与 Skills / 命令作用域策略

重构 `defaults/extensions/conversation/composer.tsx` 中的 `studio?: boolean`，升级为显式的 **`variant: "chat" | "code" | "ewe-bubble" | "ewe-console"`** 与声明式能力表 `ComposerCapabilities`；同时**移除空态输入框右上角原本的静态 `pixelEwe` 图标**（统一由桌面活体小羊承载，避免双小羊）。

| 控件 / 能力 | Chat 模式（`chat`） | Code 模式（`code`） | `@ewe` 模式（`ewe-bubble` / `ewe-console`） |
| :--- | :--- | :--- | :--- |
| **输入占位语** | `有什么想法、文档或任务？` | `描述代码改动…（@ 引用文件 · / 命令）` | L1：`让 ewe 帮你改点什么？`<br>L2：`向 @ewe 提需求、查状态或整理记忆…` |
| **附件与上下文入口** | 文档 / PDF / 图片上传、粘贴截图、选择 **Project**、切换 **Connectors (MCP)** | 粘贴截图 / 日志 + **`@` 引用仓库文件/目录/Diff** | 粘贴界面截图 + **「当前 UI 现场快照」可开关胶囊**（默认开，只读脱敏） |
| **位置 / 环境控件** | **隐藏** `Machine`、`Local Folder`、`Branch`（仅保留 Project 选择） | **显性常驻**：`Machine` + `Repo / Folder` + `Current / Worktree` 开关 | **锁定隐藏**（固定指向当前 ewe 宿主；L2 只读展示如 `--dev-defaults`） |
| **模型与深度思考** | `Model` + `Thinking / Effort` 轻开关 | `Model` + `Effort` + `Agent Profile`（可选编码后端） | L1 隐藏（沿用 `@ewe` 默认 `model_family`）；L2 折叠可选覆盖 |
| **权限控件** | **隐藏**（底层默认等价 `Ask`，见 §5.2） | **四档阶梯**（`Shift+Tab` 循环）：`Plan / Ask / Accept Edits / Auto` | **固定只读徽标 `read-only`**（不可误切为自动写文件） |
| **`@` 提及补全** | 仅通用/知识类 `@bot`（过滤 `@ewe` / `@coordinator`） | 优先 **`@file` / `@folder` / `@diff`**，次级工程类 `@bot` | 锁定 `@ewe` |
| **`/` 斜杠菜单** | 归属 `chat` 的 Skills、MCP Prompts、`/model`、`/effort`、`/clear` | 归属 `code` 的 Skills、Agent 命令、`/plan`、`/compact`、`/context`、`/diff` | 归属 `ewe` 的自进化 Skills 与 `/inspect`、`/memory`、`/telemetry`、`/rollback` |
| **底部微状态行** | **无**（保持对话区简洁） | **常驻紧凑微条**：`#id`、`+add -del`、Context 占比条（`>80%` 提醒 `/compact`） | L1 极简发送/停止；L2 附关联 `@coordinator` 状态摘要 |

> **按 `scope` 过滤 Skills 与斜杠命令契约（不改动 `SKILL.md` 定义）**：
> * **严守外部 Skill 规范零入侵**：不向 `SKILL.md` frontmatter 增加非标准字段，保持与 Claude Desktop / Claude Code `~/.claude/skills` 生态 100% 兼容；
> * **策略文件托管作用域**：复用 `<config_dir>/skills-policy.json`（`crates/ewe-core/src/skills.rs::SkillPolicy`），新增 `scope_overrides: BTreeMap<String, BTreeSet<SessionScope>>`（可随 `policy.json` 一并同步到 Sheepcote Hub）；
> * **默认归属规则**：未设置覆盖时由后端按来源与内置名称计算默认作用域——仓库自进化技能（`mod-authoring`、`ui-spec`、`ui-inspect`、`mod-evolution`）默认 `["ewe"]`；用户/Hub/`~/.claude/skills` 外部技能默认 `["chat", "code"]`；工作区 `.agents/skills` / `.claude/skills` 默认 `["code"]`；内置斜杠命令在 `builtin_slash_commands()` 静态标注 `scopes`；
> * **设置页可自由调整**：在 `defaults/frame/settings/skills-panel.tsx` 中为每条 Skill 展示并可切换适用范围（`Chat` / `Code` / `@ewe` 多选芯片），经 `v1.skills.set_scopes` 落盘 `skills-policy.json`；`v1.skills.list` 与 `v1.commands.list` 接收 `scope` 参数过滤返回。

### 5.2 四档权限阶梯执行架构与 Chat 模式默认权限

将当前二值 `auto / manual` 升级为四档工程权限，近期统一在 **`ewe-core` 宿主策略引擎** 中按 fail-closed 原则执行（与 `crates/ewe-core/src/trust.rs` 协同；后续可按需平滑下沉至 Sheepcote 协议层）：

| 挡位 | 底层映射与宿主策略 | 读文件 / 搜索 | 编辑仓库文件 | 普通 Shell（测试/构建） | 破坏性 Shell / 外部网络 / MCP 写操作 | 适用场景 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`Plan`** | `access: "read_only"` + [本轮工具授权](run_capabilities_and_execution_modes_design.md)的委派上限也须只读（旧 `OrchestratorEndpoint` 的 `child_max_access = "read_only"`），防止借子任务绕过 | 自动放行 | **禁止** | 仅只读命令或拦截 | **禁止** | 先调研代码、输出实施方案与决策卡 |
| **`Ask`** | `access: "workspace"` + `approval_mode: "hybrid"` | 自动放行 | 每次询问 | 每次询问 | 每次询问 | 陌生仓库、敏感修改；**也是 Chat 模式隐藏权限时的安全默认值**（无 `cwd` 时不挂载本地写工具，MCP 写工具每次弹窗确认） |
| **`Accept Edits`** | `access: "workspace"` + `approval_mode: "hybrid"`；宿主收到 `PendingPermission` 时仅对**校验通过的工作区/worktree 内文件编辑与白名单只读/测试 Shell** 自动回复 `allow: true`；参数不可解析或进程离线时 fail-closed 保留待审批 | 自动放行 | **自动放行**（限工作区内） | 询问（白名单可放行） | 每次询问 | 日常高频迭代的默认推荐挡位 |
| **`Auto`** | `access: "workspace"` + `approval_mode: "policy"`（或宿主规则表自动放行 + 不可绕过的硬 `deny` 黑名单拦截高危命令） | 自动放行 | 自动放行 | 按规则表放行 | 命中 `deny` 拦截，高危项仍确认 | 受信任工作区 / 隔离 Worktree 长任务 |

### 5.3 Code 模式 Git Worktree 生命周期（外置路径 + 信任继承）

* **外部目录存储（零污染主仓库）**：绑定 Git 仓库新建 Code Thread 时，可选 `Current Checkout`（直接操作当前目录）或 `Isolated Worktree`。隔离 Worktree 统一建在仓库外部目录 **`$XDG_DATA_HOME/ewe/worktrees/<repo-blake3-8>/<slug>`**，既不污染主仓库 `git status`、IDE 索引与 `.ewe/` 扫描，又天然兼容 `crates/ewe-core/src/orchestrator.rs` 现有基于 `.git` `gitdir` 的兄弟 Worktree 校验。
* **`ProjectTrustStore` 信任继承**：`crates/ewe-core/src/trust.rs` 解析 Git `common-dir` 关联主仓库——若主仓库已获信任且 Worktree 内 `.agents/` 与 `.ewe/` 的 BLAKE3 摘要与主仓库一致，自动继承信任免重复弹窗；若 Worktree 内修改了敏感配置导致摘要漂移，立即重新触发受信任审批。
* **未追踪文件安全同步**：支持读取仓库根目录 `.worktreeinclude` 拷贝 `.env` 等必要本地配置，**严格校验仅允许相对路径普通文件，拒绝 `..`、绝对路径与符号链接**。
* **降级与清理**：选择非 Git 普通文件夹或暂未支持 Worktree RPC 的远程主机时，`Isolated Worktree` 选项灰显禁用并提示原因。支持在右侧 Diff 面板一键将 Worktree 成果合入目标分支或发起 PR；将 Thread 标记为 `concluded` / 归档时，提示用户确认是否清理对应 Worktree（存在未提交变更时拒绝静默删除）。

---

## 6. 跨模式流转与快捷键规范

### 6.1 状态记忆、历史栈与独立 `HandedOff` 血缘

* **双模式独立记忆**：依托 §2.2 的 `active_by_scope`，`Chat` 与 `Code` 各自持久化最后活跃的 `conversationId`、右侧打开的面板与未发送草稿；顶栏切换模式时无缝恢复各自现场。
* **前进 / 后退历史栈**：`chrome.tsx` 的 `goHistory(-1/+1)` 支持跨 Thread 与跨模式导航；打开/关闭 `pixelEwe` L1 气泡及操作 L2 窗口不污染主窗口历史栈。
* **`Chat → Code` 一键转入（Handoff）**：
  * 入口：Chat 消息操作栏与对话顶栏「在 Code 中落地」；
  * 行为：选择目标仓库/Project → 提炼选中消息与上下文摘要生成新 `SessionScope::Code` Thread，避免整段聊天记录硬拷贝稀释代码上下文；
  * **独立血缘类型**：在 `crates/ewe-core/src/agent/mod.rs::ThreadOrigin` 中新增独立变体（不与 Subagent 专用的 `ThreadOrigin::Promoted { parent_thread_id, subagent_run_id }` 混用）：
    ```rust
    HandedOff {
        source_thread_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        source_message_ids: Vec<String>,
    }
    ```

### 6.2 快捷键与菜单栏收口（`defaults/keys.json` & `defaults/app/desktop.tsx`）

| 快捷键 | 作用域 | 行为 |
| :--- | :--- | :--- |
| **`Alt+Shift+E`**（可于设置页自定义） | Desktop **系统级全局热键**（`GlobalShortcut.register`） | 跨任意外部应用呼出 / 隐藏 `pixelEwe`（避开 VS Code 的 `Mod+Shift+E` 冲突） |
| **`Mod+Shift+E`** | 应用内 / Web 视口内（`defaults/keys.json`） | 在 `ewe` 窗口内快速切换 `pixelEwe` L1 气泡显隐 |
| `Mod+1` / `Mod+2` | 应用内 | 在主工作台切换 `Chat` / `Code` 模式 |
| `Mod+Shift+L` | 应用内（向后兼容保留） | 在 `Chat ↔ Code` 之间快速循环切换 |
| `Shift+Tab` | Code 模式聚焦输入框时 | 循环切换四档权限 `Plan → Ask → Accept Edits → Auto` |
| `Mod+K` | 应用内 | 命令面板 / 快捷搜索 |
| `Mod+B` / `Mod+\` | 应用内 | 折叠/展开左栏 / 右侧工作面 |
| `Esc` 逐层关闭优先级 | 按当前焦点窗口 | 斜杠补全菜单 → L1 小羊气泡 → 浮层/搜索 → Web 端 L2 控制面 |

* **原生菜单栏同步**：更新 `defaults/app/desktop.tsx` 中的 `Go -> Studio` 为 `Go -> Code`，并在 `Window / View` 菜单增加「显示 / 重置 pixelEwe」与「安全重载界面」项。

---

## 7. 分阶段实施路线与验收标准（`pixelEwe` 优先）

采用**高风险前置 + 一步到位域演进 + 先抽离元层再净化主工作台**的实施顺序：

### Phase 1（优先）：域模型一步演进 + `pixelEwe` 桌面悬浮伴随体 + L2 独立控制面
* **1A · 域模型干净演进、多域状态机与 NSH 权限边界**：
  * 一次性落地 `WorkspaceMode (chat | code)`、`SessionScope (chat | code | ewe)`、`CONVERSATIONS_SCHEMA_VERSION = 3` 与 `DATA_SCHEMA_VERSION = 3`（旧 v2 自动备份干净初始化，不写 `"studio"` 兼容分支）；
  * 落地 `active_by_scope: { chat, code, ewe }` 与 `capture_trusted_approvals` 全量 `active_agent_grants` 扫描；
  * 在 `desktop/host.rs` 开启受控 `capabilities.windows` 与 `capabilities.application: true`，并在 `builder/extension.rs::check_module` 禁止普通扩展导入 `nsh/desktop`；
  * 落地 `CompanionLifecyclePolicy::FollowMainWindow` 主窗关闭联动 `Application.quit()`，并完成 macOS / Windows 真机无边框窗口拖动与多屏坐标精度核验。
* **1B · L0 小羊本体 + L1 随身气泡**：
  * Desktop 独立透明无边框悬浮小羊（完全自由停放、防丢钳制、多屏坐标记忆、4px 拖动/单击消歧、双击开 L2、4 态反馈、右键菜单、全局热键 `Alt+Shift+E`）+ Web 应用 iframe 根层等价悬浮（避让 `#preview-dock`）；
  * L1 象限自适应轻气泡（绑定 `scope = "ewe"` 的 `@ewe` 极简 Composer、活跃 `@coordinator` 胶囊、待审批提醒跳转、非 DevTools 亦可用的结构化 `uiContext` 注入）；
  * 移除原空态输入框右上角静态 `pixelEwe`。
* **1C · L2 独立 Ultimate 风格 `@ewe` 控制面与分层自保**：
  * 落地 `defaults/frame/ewe-companion/` 受保护框架与 **Desktop 独立 L2 窗口**（Web 为视口内覆盖层），实现 Ultimate 左右双边栏及 L2 内置全宽 `System / DevTools` 视图；
  * 落地宿主侧 `app` 与 `frame/ewe-companion` 的 Last Known Good 热更回退及菜单/Web `#status` 急救重载入口。
* **Phase 1 验收门槛**：
  * `cargo test -p ewe-core -p ewe-shell` 与 `cargo test -p ewe-platform --features web` 全绿（含普通扩展导入 `nsh/desktop` 被拒单测、多域 `active_by_scope` 与全量 `active_agent_grants` 单测）；
  * Desktop 实机验证小羊跨屏自由拖动、重启位置记忆、拖动不误触气泡、关主窗同步退出、L2 独立窗与主窗并行不互相覆盖会话；
  * Web 端（`tests/workbench-web.cjs`）验证悬浮拖动、L1 象限防裁切、L2 展开关闭无损回原现场，以及受信任审批仍仅走 `#trusted-approval-bar`。

### Phase 2：主工作台边栏、对话框与 Skills 作用域分化（`Chat` ↔ `Code`）
* `navigator` 拆分为 `chat-sidebar.tsx`（Claude Chat 风格）与 `code-sidebar.tsx`（Claude Code 风格），主工作台左栏移除 `@ewe` 与 `System`；
* `workspace-side` 升级为 `(scope, thread_type)` 组合键解析，修复绑定 Project 的 Code 会话配方冲突；
* `composer.tsx` 升级为 `variant` + `ComposerCapabilities` 驱动，补齐按 `scope` 过滤的 `/` 斜杠菜单与 `@` 补全；
* 在 `skills-policy.json` 落地 `scope_overrides` 与 `v1.skills.set_scopes`，并在 `defaults/frame/settings/skills-panel.tsx` 提供每条 Skill 的 `Chat / Code / @ewe` 适用范围多选配置（不修改 `SKILL.md` 定义）；
* 同步更新 `defaults/keys.json` 与 `defaults/app/desktop.tsx` 原生菜单。
* **Phase 2 验收门槛**：
  * Chat 模式无机器/目录/权限工程表单噪音，Code 模式按仓库与状态分组筛选正常，双模式切换独立保持活跃会话与草稿；设置页调整某条 Skill 适用范围后，对应模式 `/` 菜单即时生效。

### Phase 3：`Code` 模式工程闭环做实
* 右侧 `workspace-side` 替换占位版 `toolbox`，落地：
  * **`Changes / Diff`**：`v1.git.status / diff / revert_file`（含行级留评回灌当前 Thread、远程主机优雅降级）；
  * **`Terminal`**：`v1.terminal.attach / input / resize / detach` 桥接真实交互式 PTY 与 `nsh-base` `<Terminal>`；
  * **`Preview / Browser`**：Desktop 受限 `capabilities.webview` + Web 降级；
  * **`Details / Context`**：可编辑 `AGENTS.md` + `/compact`；
* 落地 `ewe-core` 宿主四档权限引擎（`Plan` 含子代理只读压制 / `Ask` / `Accept Edits` / `Auto` + `Shift+Tab`，明确 Chat 默认 `Ask`）；
* 落地外置目录 Git Worktree（`$XDG_DATA_HOME/ewe/worktrees/<repo-hash>/<slug>`、`ProjectTrustStore` common-dir 信任继承、`.worktreeinclude` 安全拷贝、合回与归档清理）。
* **Phase 3 验收门槛**：
  * 同一仓库并行开启 2 个外部 Worktree Code Thread 不互踩文件、不污染主仓库 `git status` 且正确继承/重验信任；Diff 留评可回灌触发修复；`Plan` 模式下主会话与子代理写工具严格被拒。

### Phase 4：`Chat` 模式 Artifact 沙箱、跨模流转与小羊后台常驻
* 落地独立存储的 Artifact 领域模块（`<data_dir>/artifacts/<conv_id>/` + `v1.artifacts.*`）、Chat 右侧 **Artifact 预览面板**（`has:artifacts` 自动滑出，HTML/SVG/交互原型走无桥接断网隔离沙箱）与左栏 **Library** 聚合视图；
* 打通 `Chat → Code` 一键 Handoff（带摘要与独立 `ThreadOrigin::HandedOff` 溯源）；
* 接入 NSH 原生 `Tray` 并开启 `CompanionLifecyclePolicy::ResidentInTray` 选项（允许关闭主窗后小羊与 L1/L2 独立驻留桌面并可重新唤起主窗）。
* **Phase 4 验收门槛**：
  * Chat 产出文档/HTML/SVG 自动滑出右侧 Artifact 面板，沙箱内脚本无法访问宿主 RPC 或外网；一键转入 Code 保留 `HandedOff` 溯源且不污染上下文；常驻模式下关主窗小羊与 L2 保持响应并可重新唤起主窗。
