# P1 实施设计：让 Agent 在运行中的 ewe 创建并验证 Mod

**状态：Unix Web 已完成 P1a–P1c（M1 只读自省、M2 草稿与检查、M3 隔离预览与固定夹具、M4 `frame_dom` UI 查询/受限交互与固定验收、M5 受信任终端确认启用/脱敏投影/发布日志与回退恢复）；P1d（M6）已接入桌面共享 `SharedDevTools` 与构建/槽位观测、`ewe dev mcp` 及只读 `frame/devtools` 面板。后续统一走「Web 预览 + Rust 直连 CDP 无头验证 + 桌面原生签包复核」路线（Release 不开启 `nsh-platform-*/dev`，宿主不引入 Playwright/Node），剩余项见 [DevTools 当前任务清单](devtools_design.md#114-当前任务清单)。** 对应[自进化计划 P1](self_evolution_design.md#p1优先改进默认工作台按需再开发独立扩展)。已支持的 `ewe dev` 命令见 [README](../../README.md#web-devtools本机只读检查unix)；命令契约、模块分工、实现顺序和测试矩阵见 [ewe DevTools 实现方案](devtools_design.md)。

> 当前优先在受信任的 Git 工作区[改进已有默认界面](../../README.md#开发默认界面当前优先unix-web)。本文只描述独立扩展路径，不要求默认功能通过新建 Mod、草稿或安装来交付。

### Sheepcote 进程模式边界

本工作树已升级至 Sheepcote `e8af789`，支持 `ConnectionMode::Auto`（`--connection-mode auto|managed|embedded` / `EWE_CONNECTION_MODE`）：

- 检测到外部 Mode A Supervisor/Worker 时解析为 `managed_external`，复用外部受管 Worker；
- 未检测到外部实例时解析为 `embedded_local`，由 `EmbeddedSupervisor` 在 `$XDG_RUNTIME_DIR/ewe`（回退 `<state_dir>/run`）按需拉起 detached `ewe _run-worker`（状态目录复用 `<state_dir>/sheepcote`）及按需 detached `ewe _run-holder`；`ewe` 退出不停止这两个进程，重开后 `adopt` 原进程；版本不一致时只上报 `worker_update_available` 由用户确认，不自动强杀；
- P1 的 `draft/check/preview/verify` 只操作 ewe 里的 Mod 资源，不暴露 `service.start/stop/restart` 等生命周期控制；`--dev-defaults` 不启动本地 Worker；
- `ConnectionSnapshot` 通过 `connection_mode` 区分 `managed_external` / `embedded_local`，P1/P2 验收按实际模式分别标注。

## 1. 独立扩展的首个可交付场景

用户说：“在右侧显示当前会话总数，新建会话后自动更新。”Agent 在不重启 ewe、不改 Rust、不触碰当前聊天内容的条件下交付一个新 Mod。用户看到预览和变更摘要后选择保留或丢弃。

验收条件在写代码前确定，由宿主保存，不能由候选 Mod 改写：

1. 当前布局有可用的 `right-sidebar` 槽位；若已被用户定制，先询问放置位置，不覆盖。
2. 预览中显示“会话 2”，宿主发送包含 3 个会话的新快照后，不刷新页面即显示“会话 3”。空列表显示“会话 0”。数字口径为 `agent.sessions().length`。
3. 右栏实际可见，主聊天区保持原会话。切换亮暗主题后内容仍可读。
4. 编译、挂载、验证任一环节失败，原布局和旧 Mod 仍可使用。用户丢弃后重开 ewe，不能看到未批准的候选；保留后重开可重新选用新布局。

首版只做**本机、单宿主、单个新增 Mod、派生布局**。先通过 Web 预览跑通，再补桌面原生验收。更新已有 Mod、项目级 `.ewe/`、远程 Worker 和 Rust 自更新不阻塞首版。

## 2. 现有代码能提供什么

| 入口 | 复用 | 还需补齐 |
|---|---|---|
| [ShellEngine](../../crates/ewe-shell/src/engine.rs)、[ShellModule](../../crates/ewe-shell/src/module.rs) | 当前布局、主题、设置和命令；布局解析失败保留旧值 | 区分布局文件、交互状态和最终可见槽位。验证阶段不要调用会写盘的 `apply_layout_json` |
| [Mod builder](../../crates/ewe-shell/src/mods/builder.rs)、[SDK](../../crates/ewe-shell/sdk/agent.ts) | `bundle_mod_dir`、能力声明、桌面签包、`agent.sessions()` | 将错误连同阶段和候选版本返回；打包成功不等于 TS 类型检查或运行成功 |
| [桌面注册表](../../crates/ewe-platform/src/desktop/mod_registry.rs)、[原生槽位](../../crates/ewe-platform/src/desktop/) | 指纹、`build_number`、重建事件、实例池 | 记录原生视图何时真正挂载、卸载或失败；`Rebuilt` 不能当作已显示 |
| [Web Mod 服务](../../crates/ewe-platform/src/web/mods.rs)、[外壳](../../assets/web/index.html)、[子帧](../../assets/web/mod-frame.html) | bundle 缓存、`v1.mod.reloaded`、`nsh:mod:mounted/error` | 将挂载结果和 `player.onError` 回传给宿主，关联具体页面与本次加载。当前 `settled` 同时包括成功和失败 |
| [Agent 会话打开](../../crates/ewe-core/src/agent.rs)、[扩展指南](../../defaults/AGENTS.md) | Agent 已有工作目录与项目指令，能使用其后端提供的编辑工具 | 仅在授权的开发会话提供草稿目录、操作说明和目标实例。不要假定普通 Mod 的 `host.call` 已经是 ACP 工具 |

注意：[主布局](../../defaults/layouts/main.json) 的 `right-sidebar` 默认隐藏，运行时还可能有用户点击状态。仅替换 `content.mod` 不一定可见。[配置监听](../../crates/ewe-shell/src/engine.rs)只解析指定 JSON，TSX 由各端 Mod 管线处理；不能用一次文件保存通知代表双端均已加载。

## 3. Agent 如何接入

```text
用户在 ewe 开启一次开发会话，选择目标窗口和允许修改的范围
    ↓
本机 Coding Agent ── 现有文件工具 ──→ 仅含候选 Mod 的草稿工作区
    │
    └── ewe dev … --json ── 本机受限 IPC ──→ 运行中的 ewe
                                           ├── 读取 ShellEngine / 平台实例状态
                                           ├── 校验并构建不可变候选
                                           └── 预览、验证、展示差异，等待用户决定
```

建议先做薄 CLI，方便具备 Shell 工具的本机 Agent 和开发者共用，不另起常驻服务。CLI 只连接指定的已运行实例，不启动第二套 ewe；后续有不支持 Shell 的 Agent 时再考虑 MCP 适配同一组操作。调用现有宿主能力时复用 `HostRegistry`，**不暴露任意方法转发**，不把开发接口注册给普通 Mod 或公网 Web 客户端。

- 默认关闭。开发授权绑定目标实例、会话、允许的槽位及有效期，可随时撤销。本地端点使用受限权限的 Unix socket / Windows Named Pipe。实例 ID 只做路由，不能当成授权。凭据不写入项目、提示词、日志或命令行。
- 开发会话应限制实际文件写入范围。`cwd` 和提示词不是隔离手段；后端不能限制写入时，只提供人工审查的补丁导出，不宣称 Agent 已被沙箱隔离。
- 首版仅允许读取必要的结构化信息、修改草稿、请求预览与验证。正式安装和新增权限由宿主 UI 确认，候选本身没有确认接口。远程 Agent 不自动获得运行 ewe 的本机访问权。

### 拟议命令

| 操作 | 输入 | 返回或效果 |
|---|---|---|
| `ewe dev inspect` | 可选目标槽位 | 宿主版本、目标平台、布局、有效可见性、Mod 来源、SDK 位置、当前版本、支持的验证方式 |
| `ewe dev draft create` | 新 Mod 名、目标槽位 | `draft_id`、草稿根目录、基线版本、只读 SDK 和指南位置；记录本次验收条件 |
| `ewe dev check` | `draft_id` | 对草稿快照做布局、权限、编译检查；通过后返回不可变 `revision` 和变更摘要 |
| `ewe dev preview open` | `draft_id`、`revision` | 在隔离预览区挂载此版本，返回 `preview_id`，不改当前布局 |
| `ewe dev verify` | `preview_id` | 等待本次挂载结果，运行宿主定义的场景，返回逐项证据与诊断；可重复查询 |
| `ewe dev draft discard` | `draft_id` | 关闭本次预览并清理其临时文件，不触碰其他草稿或用户文件 |

首版无需独立 `publish` 命令。通过验证后，用户在受信任的 ewe 界面点击“保留并切换”或“丢弃”。Agent 通过 `inspect` 复核正式实例，不把“等待确认”报告为“已上线”。

## 4. 自省：读取正在执行的版本

由宿主汇总配置、构建结果、实例状态，不让模型从 `defaults/` 猜测。下面是用户已经展开右栏、磁盘版本与实际运行版本不同的示例：

```json
{
  "target": {"platform": "web", "view": "window-1"},
  "layout": {"name": "main", "revision": "layout-8"},
  "block": {"id": "right-sidebar", "authoredHidden": true, "visible": true},
  "mod": {
    "key": "right-sidebar", "source": "user",
    "sourceRevision": "r13", "builtRevision": "r12",
    "mountedRevision": "r12", "instanceId": "slot-4"
  },
  "diagnostic": {"phase": "bundle", "revision": "r13", "file": "index.tsx", "message": "…"},
  "verification": ["mount", "visible", "fixture", "panel_capture"]
}
```

上例的正确结论是“旧版仍在运行，新版编译失败”。没有端侧回执时使用 `unknown`，不能用最新构建号填充 `mountedRevision`。

- `ewe-shell` 保存当前版本与最近一次失败；平台层负责报告具体实例。首版只需内存中的最近结果，不需要事件数据库。
- 每次加载由宿主分配新的 `load_id`，绑定目标窗口、槽位、候选版本和实例。Web 端同时核对消息来源与本次加载；桌面端核对实例池中的实际构建。忽略旧 iframe、旧构建或其他窗口的迟到结果。
- 默认不返回聊天正文、环境变量、令牌或全屏截图。诊断仅保留相关文件、行列、阶段、简短原因；缺少行列时保留原始编译摘要，不编造位置。

## 5. 自修改：先构建候选，再由用户决定生效

### 5.1 草稿与校验

1. 在活动 Mod 监听目录之外创建草稿。只复制新 Mod 所需的 `mod.json`、`index.tsx` 和支持文件；不编辑出厂 `defaults/`、启动时重建的 `frame/`、SDK 生成文件或当前 `main.json`。
2. Agent 使用现有读写工具实现 TSX。槽位替换由宿主从当前布局派生：保留节点 ID、宽度和其他区块，指定新 Mod，在预览中显式展开右栏。若实际布局不存在该槽位或已有自定义内容，停下让用户选择。
3. `check` 将受允许文件复制为宿主持有的只读快照，拒绝路径越界、符号链接、原生代码和不在授权范围内的能力。比较权限声明和用户授权，校验入口、Mod 名称冲突、布局结构与引用。布局使用 `LayoutDocument::validate()`，额外检查引用能否解析。
4. 基于同一快照调用 `bundle_mod_dir`，桌面走对应签包路径。相同 Mod 的构建串行化，避免预览和正式构建共用暂存目录。`revision` 绑定这份快照、派生布局和 SDK 版本，不以可编辑的 `mod.json.version` 作为身份。
5. 首个场景只读会话统计，不开放发消息、删除、审批、终端或文件写入。除检查 `capabilities.host`，还要限制给预览的状态推送和启动参数；禁止把生产会话快照广播给候选 iframe。

### 5.2 预览与保留

```text
草稿 → 校验 → 候选快照 → 隔离挂载 → 验证 → 用户确认 → 正式实例复核
         └────────── 失败：返回对应版本的诊断，修改草稿后重新校验 ─────┘
```

- **预览**：当前 Web 复用 Mod 播放器，使用独立 `sandbox="allow-scripts"` iframe、独立实例 ID、测试快照和受限宿主调用，不加入正式实例池的全量广播。下一步升级为独立无头预览路由（`/__dev/preview.html` + 一次性 Ticket）并由 Rust 直连 CDP 无头浏览器驱动（`Fetch.enable` 断网封锁 + 进程级隔离），跨桌面与 Web 统一承担预览、自动化断言与裁剪截图；桌面不再复制双端原生 UI 自动化，仅保留按需内嵌 WebView 人工审阅选项（见 [DevTools §7.4](devtools_design.md#74-架构决议统一-web-预览--rust-直连-cdp-无头验证)）。
- **保留**：展示源码差异、派生布局、权限变化和未验证项。确认绑定已检查的候选。若草稿、SDK、原布局或目标槽位已变化，返回 `base_changed` 并重新预览，不能把用户刚改的文件覆盖掉。
- **落盘**：首版只新增独立命名的 Mod 和派生布局，不原地替换。先在目标文件系统的非监听区准备完整文件，发布新 Mod 并确认可解析，再发布引用它的新布局，最后切换。目标已存在则停止。两个路径的写入不是一次原子事务；失败时原布局始终可选，只清理能确认由本次创建且未被改动的文件。
- **复核**：切换后等待正式窗口报告正确版本和可见状态，确认活动会话未变。失败则切回原布局，保留诊断；不把恢复旧界面算作新版通过。若用户已自行切换，不抢回控制权。

## 6. 自验证：用宿主观察到的结果，而不是 Mod 自报成功

| 层级 | 要回答的问题 | 证据 |
|---|---|---|
| 构建 | 新代码能否加载？ | manifest、权限、布局校验与实际 bundle 结果 |
| 挂载 | 目标窗口用的是不是刚才的版本？ | 对应 `load_id` 的成功回执、匹配的 `revision`、无关联运行时错误 |
| 可见 | 面板是否真的出现在右栏？ | 槽位未隐藏、实际绘制区域非零、不是停放或被替换的实例 |
| 行为 | 数据变化后内容是否正确？ | 宿主发送固定数据，读取实际渲染文本或由用户核对裁剪图，不以源数据本身作输出 |
| 正式生效 | 用户保留后能否继续使用？ | 当前窗口与布局、运行版本、会话 ID、重开后的可用性 |

**首个行为测试**：宿主依次提供 `2 → 3 → 0` 个虚构会话，复用 SDK 订阅的 `v1.agent.changed` 路径；每次等待对应渲染结果，不重新挂载。再切换主题检查内容可读性。真实用户数据不作为测试夹具，不创建或删除真实会话。

最先做的技术验证是确认 NSH 渲染后能否由宿主读取可访问性树或渲染树文本。不能假设 iframe 中存在可直接查询的 DOM 文本。若没有可靠读数，先提供单面板裁剪图并要求人工确认，行为项标记 `needs_review`；连截图都不可用时标记 `unsupported`。`mounted`、无异常和 Agent 自己输出的截图描述都不能单独替代行为断言。

示例：挂载通过，但数据变化后仍显示旧值。

```json
{
  "previewId": "p7", "revision": "r14", "platform": "web",
  "status": "failed",
  "checks": [
    {"name": "mount", "status": "passed"},
    {"name": "visible", "status": "passed"},
    {"name": "session_count_after_update", "status": "failed",
     "expected": "会话 3", "observed": "会话 2", "source": "render_tree"}
  ]
}
```

Agent 据此检查是否仅在初始化时读取 `agent.sessions()`，修复后重新 `check → preview → verify`。每次重试有独立版本；默认最多自动修复两轮，重复相同错误、权限不足或缺少验证能力时提前停止。超时不能算通过。Web、macOS 和 Windows 分别报告，Web 通过不能代替桌面验收。

## 7. 分批实施与当前进度

| 批次 | 最小改动 | 当前状态与剩余项 |
|---|---|---|
| P1a 运行状态 | `ewe-shell` 实例状态归并、Web/桌面构建与挂载回执、只读 `inspect` 与操作指南 | **已完成（Unix Web + 桌面只读观测）**；待补 Windows Named Pipe 与实机验证 |
| P1b 隔离预览 | 草稿、只读快照、`check`、独立预览与固定测试快照 | **已完成（Unix Web 受控 iframe）**；下一步升级为 `/__dev/preview.html` + Rust CDP 无头隔离与断网封锁（Phase A） |
| P1c 行为与交付 | 渲染证据、`verify`、差异确认、派生布局切换和失败回退 | **已完成 Web `frame_dom` 闭环**；待补 Rust CDP `browser` 证据、`dev.ui.capture` 裁剪截图及桌面 `DesktopModRegistry` 正式启用复核（Phase A–B） |
| P1d 跨端、MCP 与项目化 | 桌面原生槽位、MCP、只读面板、独立授权句柄与 `.ewe/` 项目来源信任 | **已接入原生槽位观测、`ewe dev mcp` 与 `frame/devtools`**；待补 Windows IPC、Agent 独立授权句柄、实机验证与 `.ewe/` 来源信任（Phase B–D） |

具体可执行任务与优先级清单统一维护在 [devtools_design.md §11.4](devtools_design.md#114-当前任务清单)。
