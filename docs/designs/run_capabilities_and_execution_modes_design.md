# ewe 执行模式与 Run 通用工具设计：Swarm / Lonewolf

**状态：架构决议已明确，以下为实施设计，尚未接入生产。** 代码核对基线：`051add0`。面向 ewe 宿主、Agent、SDK 和默认工作台的实现与验收。

**[ADR-0001（已采纳）](../adr/0001-run-execution-modes.md)：Swarm 和 Lonewolf 是由宿主原生斜杠命令 `/swarm`、`/lonewolf` 选择的 Run 级执行策略，不是 Bot。** `@bot` 选择角色。产品中的「Orchestrator 模式」更名为 **Swarm（蜂群）**，默认协调角色是 Coordinator。

**Toolbox 是当前回合可用的工具集。** 宿主按授权装配 Toolbox，由 ToolBroker 逐次鉴权并分发调用。Goal、Enhance、Handoff 等任务能力（Capabilities）定义业务规则；执行策略提出下一步，只有宿主的 TurnScheduler 能登记和执行调度计划。

本文补充 [TurnScheduler 设计](turn_scheduler_design.md) §2、§6、§8，以其任务终态、命令顺序、唯一后继、停止、预算和资源释放约定为准。[Turn Execution v1](sheepcote_turn_execution_v1.md) 继续定义 Worker 协议。本文不要求 Sheepcote 理解 ewe 的模式、目标或交接正文。术语见 [任务执行词汇表](../../GLOSSARY.md)。

阅读导航：§1–3 说明行为与命名，§4–6 定义数据和工具契约，§7–9 说明运行流程，§10–12 列出接入位置、迁移步骤与验收条件。

## 1. 用户应当看到什么

| 入口 | 谁负责交付 | 默认行为 | 不能因为选中模式就获得的能力 |
|---|---|---|---|
| Standard · 普通 | 当前 Agent | 正常对话，按需启用目标、增强、手动交接 | 派发、自动续跑、写工作区 |
| Swarm · 蜂群 | 硬只读 Coordinator 组织多个独立执行者 | 拆分任务、等待指定结果、核验证据、有限返工 | 协调者本人写代码、突破用户授权、无限派生 |
| Lonewolf · 独狼 | 同一执行者 | 独立调研、实现、验收，接近上下文上限时交接并按条件续跑 | 派生其他执行者、自动批准工具、重置预算 |

三个可直接验收的例子：

1. **普通会话**：用户增强「检查导出失败」，修改验收条件后发送。若本轮只获准读目标、报告进度和保存检查点，Agent 的 Toolbox 就只包含 `get_goal`、`update_goal`、`handoff_commit`。用户在输入框使用过增强，不代表 Agent 可以调用 `enhance`；保存检查点也不会切换模式或自动换底。
2. **蜂群**：用户输入 `/swarm 修复导出失败，并补回归测试`。协调者把诊断与修复拆给不同子任务，读取结果后验收。开发者只更新自己的目标；协调者换底后继续等待同一批结果，不重复派发。
3. **独狼**：用户输入 `/lonewolf 独立修复导出失败，不修改公共接口`。新上下文继承原约束、未完成验收项和预算；即使交接正文建议「找 Reviewer 帮忙」，仍不能委派。

**不在本次范围**：去中心化的 Agent 互派协议、跨任务转移所有权、另建一套 MCP 或调度器、复制外部任务链文件、让所有 Bot 默认获得全部工具。本文的 Handoff 不指应用升级交接、Worker 控制权交接或工作台的 Chat → Code 跳转。

## 2. 当前实现与必须解决的问题

| 现状（基线可查） | 直接改名或开放开关的后果 | 设计处理 |
|---|---|---|
| [模式枚举](../../crates/ewe-core/src/agent/lonewolf.rs) 只有 `Standard` / `LoneWolf`，`parse("orchestrated")` 返回 `Standard`；[Bot 解析](../../crates/ewe-core/src/bot.rs) 把非独狼模式写成 `standard` | 旧普通任务可能被误升为蜂群，新增值也可能被吞掉 | 统一三值解析、序列化和迁移，区分模式名与角色名 |
| [总控提示](../../.agents/bots/ewe.md) 使用 Orchestrator 模式和 `bot_tag: coordinator`；[设置校验](../../crates/ewe-shell/src/engine.rs) 接收 `orchestration.defaultTaskBot` | 全局替换会破坏角色白名单、模型家族和历史配置 | 模式改称 Swarm，保留 Coordinator 角色；旧配置按 §11.1 解释 |
| [宿主工具入口](../../crates/ewe-core/src/orchestrator.rs) 分别用 `build_tools_list` 列举、`dispatch_rpc` 分发，`TurnTokenSpec` 按 `allow_thread_tools`、`allow_subagent_tools`、`allow_handoff_tools` 成组放行 | 清单、参数与调用检查可能不一致；不能单独授予查询而禁止派发 | ToolRegistry 统一定义，按操作签发 TurnToolGrant |
| `handle_handoff_commit` 两次调用 `ensure_lone_wolf_mode` | 该方法会改写 `execution_mode`、创建独狼状态；只放开布尔值会改变调用者模式 | 交接由通用任务能力处理，工具不创建策略状态、不写模式 |
| [MCP 转发器](../../src/orchestrator_mcp.rs)、[CLI 分派](../../src/main.rs) 和 [Worker 白名单](../../crates/ewe-bridges/src/sheepcote/daemon.rs) 使用 `ewe-orchestrator` / `ewe orchestrator mcp` | 只改一处会导致启动被拒或服务标识不一致 | 按 §11.2 一起迁移，不并行注入两个服务 |
| [直发](../../crates/ewe-core/src/agent/module.rs)、派生、追问和[自动/手动恢复](../../crates/ewe-core/src/agent/streams.rs) 各自组装提示和签发句柄 | 只改一个入口会漏掉恢复与只读叶子，或继续沿用旧权限 | 各入口重新计算本轮授权，提示与清单来自同一个 Toolbox |
| [Conversation](../../crates/ewe-core/src/agent/mod.rs) 持有独狼历史，派生首条 Brief 和用户消息都能记录为 `User`；快照落盘错误未返回提交者 | 串任务、把 Brief 当用户确认、文件存在却未持久接管 | 按 Run 持有事实，显式记录来源，事务收据判定成功 |
| [启动入口](../../src/bootstrap.rs) 仍注册 `AgentManager + AgentModule`；[新调度库](../../crates/ewe-core/src/turn_scheduler/mod.rs) 已有 `PlanNextTurn`、`PlanWait`、`PlanHandoff`，但未接管生产 | 旧链路在 Turn 结束后决策；新调度器此时可能已结算，无法再加后继 | 不并行驱动同一任务；先注册后继，再结算前轮 |
| [当前换底实现](../../crates/ewe-core/src/turn_scheduler/handoff.rs) 写入独狼提示、判定停滞并登记后继；[检查点表](../../crates/ewe-core/src/turn_scheduler/handoff.sql) 以 `(run_id, epoch)` 唯一 | 同周期存一次普通检查点可能占掉真正的换底位置 | 分开保存工作记录和唯一换底计划；移出独狼专属逻辑 |

## 3. 模式、角色与路由

### 3.1 命名契约

| 名称 | 定义与落点 |
|---|---|
| `ExecutionMode::{Standard, Swarm, LoneWolf}` | Rust 内部三值；持久化和 SDK 取 `standard`、`swarm`、`lonewolf`，展示为普通、蜂群、独狼 |
| `@ewe` | 常驻、硬只读总控；咨询可以直接回答，具体任务路由到独立 Thread，绝不原地覆盖总控身份 |
| `/swarm <任务>` | 选择 `executionMode=swarm`，默认由只读 Coordinator 负责协调；不注册 Swarm Bot |
| `/lonewolf <任务>` | 选择 `executionMode=lonewolf`，由选定的执行者独立完成；不加载专属 Lonewolf Bot |
| `@bot` | 选择角色，不表示模式。`@coordinator` 仍表示协调角色，保留硬只读限制，不作为 `/swarm` 的别名 |
| `ewe-tools` / `ewe tools mcp` | 目标 MCP 服务名与启动命令。ToolServer 适配协议，宿主的 `tools` 模块处理工具访问 |
| Toolbox | 一个主体在一个 Turn 内获准使用的 ewe 工具集，不是服务名、角色预设或执行策略 |

`thread_type` 决定工作台展示，`bot_tag` 标识角色，`model_family` 决定模型路由，`executionMode` 决定任务策略。四者分别保存，不根据标题、标签字符串、模型家族或面板类型猜权限。不要把工作台产品模式 Chat / Code / `@ewe` 与任务执行模式合并。

### 3.2 原生命令与任务提交

1. **解析用户意图**。在新任务的行首识别 `[可选 @bot] /swarm <任务>` 或 `[可选 @bot] /lonewolf <任务>`。手输、斜杠菜单和模式标签生成同一份结构化选择。只识别用户直接输入的命令位置，不扫描正文、引用、代码块、模型输出、父级 Brief、增强结果或交接单。重复或互斥的模式前缀、标签与命令冲突时保留草稿并提示纠正。
2. **区分草稿与提交**。单独输入命令只为当前草稿设置可移除的模式标签，不创建空 Run，不改变会话默认值。提交成功消费标签，发送失败保留选择、正文和附件。提交时分开保存原始输入、解析出的 `executionMode`、角色和任务正文；模型收到任务正文与有效策略，不收到待解释的模式命令。
3. **选择策略与角色**。显式模式优先于允许的默认值。普通入口无指定时使用已配置的角色默认策略，否则 `standard`。`@ewe` 路由具体任务时读取 `orchestration.defaultTaskMode`（仅 `swarm` 或 `lonewolf`，缺省 `swarm`），不改变普通会话。用户禁止委派时不能选择蜂群；角色不具备所需资格时拒绝并解释，不能静默改选其他角色或提升权限。
4. **总控只路由一次**。在 `@ewe` 中，命令作用于独立任务，不能把常驻总控转换成执行者。宿主为每个派发意图绑定稳定 ID、模式和获准角色：蜂群默认选择 Coordinator，独狼选择获准的单一任务执行者，缺少可用角色时要求选择。`thread_spawn` 验证该意图和角色白名单，不再以 `bot_tag: lonewolf` 表达模式。前端与模型不能各创建一次，模型也不能自行改写已绑定策略。
5. **以 Run 为作用域**。模式在新任务提交时冻结，排队、补充、调整、答复、重启及换底不重新解析。活动任务期间输入另一模式命令，只能明确排入新任务或确认停止并替换，不通过 Steer 原地切换。下一任务重新选择，不继承上次临时标签。撤权立即生效，新增权限需重新授权与绑定。

例如 `@reviewer /lonewolf 检查导出逻辑` 解析成 `botTag=reviewer`、`executionMode=lonewolf`、`prompt=检查导出逻辑`，仍受 Reviewer 只读限制。`/mode` 继续控制现有权限等级；`/swarm` 与 `/lonewolf` 不属于 Skill、Prompt 模板、后端原生命令或模型工具。

设置示例（目标结构，不是当前可直接写入的配置）。沿用 `orchestration` 分组以兼容已有设置；该键不代表执行模式或工具模块名。

```json
{
  "orchestration": {
    "defaultTaskMode": "swarm",
    "loneWolf": {
      "maxContextTokens": 200000,
      "maxTurnsPerEpoch": 50,
      "minContextTokensForTurnHandoff": 100000,
      "hardMaxTurnsPerEpoch": 150,
      "maxAutoHandoffsPerRun": 5
    }
  }
}
```

## 4. 模块职责和调用方向

```text
模型 → ewe-tools（ToolServer）→ ToolBroker
  tools/list → 按 TurnToolGrant 从 ToolRegistry 装配 Toolbox，返回清单
  tools/call → 按同一份定义校验，复核本轮授权，分发给对应的宿主操作

用户 / 工作台 → 独立鉴权的宿主命令 ─┐
模型工具调用 → 已鉴权的宿主操作 ─────┴→ Capabilities：校验并读写任务事实

任务事实 → Standard / Swarm / Lonewolf 策略 → 下一步建议
宿主事务与 TurnScheduler → 复核、登记、唯一领取 → Worker / Session
```

| 职责 | 负责什么 | 不负责什么 |
|---|---|---|
| ToolRegistry（工具注册表） | 统一登记工具名、说明、参数结构、所需操作和处理入口 | 不给任何主体授权 |
| TurnToolGrant（本轮工具授权） | 限定主体、Run、Turn、可执行操作和可访问的资源范围 | 不是传输令牌，不能沿用到下一轮 |
| Toolbox（本轮工具集） | 按有效授权从注册表选出工具，供清单和模型提示使用 | 不持有任务状态，清单不能充当授权凭据 |
| ToolBroker（工具代理） | 验证调用者和绑定，复核阶段、目标及撤权，分发获准的请求 | 不拆解任务、不决定后继、不启动 Session |
| ToolServer（工具服务端） | 适配 MCP stdio 协议、转发请求、转换进度和错误 | 不维护另一份工具表，不做业务裁决，不直连 Worker |
| Capabilities（任务能力） | 定义目标、进度、增强、检查点与交接的业务语义，校验 Run 归属、来源、版本、幂等和脱敏 | 不依赖具体 Bot、模式或 MCP，不决定是否续跑 |

用户命令与模型工具共用业务校验，但身份和允许的操作不同。例如，`handoff_commit` 提交检查点，是否换底由策略建议、宿主裁决。`thread_*` 和 `subagent_*` 也只提交获准的查询或操作请求；派生、等待、停止仍按宿主的所有权与调度规则执行。策略不直接写库或批准权限。模型回报 `completed`、工具调用成功、Turn 自然结束都不等于 Run 成功。

**目标目录**（不是当前文件树）：在 `crates/ewe-core/src/tools/` 集中工具访问逻辑，`src/tools_mcp.rs` 只做协议适配。不新增 crate 或第二套 MCP 进程。

```text
crates/ewe-core/src/
  tools/
    mod.rs          工具模块入口
    registry.rs     ToolRegistry
    grant.rs        TurnToolGrant
    toolbox.rs      Toolbox
    broker.rs       ToolBroker
    goal.rs         get_goal、update_goal 的参数和结果适配
    enhance.rs      enhance 适配
    handoff.rs      handoff_commit 适配
    thread.rs       thread_* 适配
    subagent.rs     subagent_* 适配
  run/              Capabilities：目标、增强、检查点、交接与恢复事实
  execution/        模式、策略与触发条件
  turn_scheduler/   事务、唯一后继、预算、绑定、释放与收据
  agent/            迁移期旧入口适配、事件投影，不另建目标真源
src/tools_mcp.rs    ToolServer（ewe tools mcp）
```

复用 [task.rs](../../crates/ewe-core/src/task.rs) 已有 `TaskCheckpoint`、`RecoveryAudit` 中的已验证步骤、未决副作用、剩余验收和现场复核语义。旧 `task_id` 不自动等于 `runId`；有显式关联才导入，不能由两个存储各自决定恢复。将通用校验、脱敏和交接渲染从 `agent/lonewolf.rs` 移出。**删除独狼策略后，其他模式仍应通过同一套能力测试。**

## 5. 任务数据模型

### 5.1 权威数据与版本

一个 Thread 可以先后有多个 Run，同时至多一个前景 Run。每个 Run 同时至多一个未收尾的 Turn。Hosted 子任务各有自己的 Run，不占用父 Thread 的前景位。Session 不是任务身份；同一 Run 换底保留身份、预算、输入和等待关系。终态不可逆，后续 `Continue` 创建带 `continuesFrom` 的新 Run，不继承旧授权。

| 记录 | 必需信息 | 约束 |
|---|---|---|
| `RunContext` | `domainId / threadId / runId`、模式、角色、策略版本、来源、生命周期所有者、预算归属 | 创建时确定；来源、所有权、等待关系相互独立 |
| `RunInput` | 输入 ID、作者类型、原始内容或受控引用、附件引用、用途、目标 Run、接管及送达状态 | 原文不可被增强结果替换。区分 `user`、`parent_brief`、`model_proposal`、`host_recovery` |
| `RunGoal` | `goalRevision`、目标、约束、稳定验收项 ID、来源引用、确认记录 | 正式语义仅由受权的提交或目标修订命令改变；保留旧版本 |
| `Progress` | `progressRevision`、所属目标版本、验收项状态、证据引用、阻塞、下一步、报告者 | 追加变更并产生快照，区分「报告完成」与「核验通过」 |
| `EnhancementDraft` | `draftId`、输入版本、当前目标版本、候选目标、假设、待澄清问题、状态 | 发送前绑定到主体和草稿输入；发送后才关联 Run，不因切换 Thread 自动转移 |
| `Checkpoint` | `checkpointId / runId / epoch / turnId`、目标和进度版本、内容、证据、工作区版本、未决效果、可信度 | 不可变，可同周期多次保存；无执行权 |
| `Rotation` | `runId / epoch`、选定检查点、旧/新 Session 绑定、后继计划、恢复 Start、阶段 | 一个来源周期最多一次有效切换。手动与自动请求竞争同一份计划 |
| `Receipt` | 操作身份、主体、请求摘要、裁决、目标、版本、结果引用 | 事务内与事实一起提交；重试不能再次执行 |

`controlRevision` 裁决控制变化，`goalRevision` 裁决目标修订，`progressRevision` 裁决进度更新，`epoch` 标识上下文周期。普通进度更新不让用户的 Stop 失效；目标被替换时使依赖旧目标的草案、验收结论和未领取计划失效。旧证据可供复核，但不得自动使新验收项通过。

### 5.2 存储与派生物

新路径以调度库同域事务为权威。逻辑上增加目标版本、进度事件、增强草案、通用检查点和操作收据；原 `checkpoints` 的唯一关系保留为换底绑定，并引用选定的 `checkpointId`。迁移时将历史换底内容一次性导入，保留原 `open_id`、`resume_start`、Session 绑定和输入确认事实，据此重建 `stage`。`pending_rotations` 必须依赖显式有效的换底计划，不能因出现检查点或普通后继而启动 Close。

Markdown 是可再生的脱敏视图，不是命令、授权或提交证明。使用宿主管理的私有状态目录，按域、Run、Epoch 和检查点 ID 区分；不在工作树写 `.ewe/handoffs`、不改 Git 忽略规则。数据库事务失败不返回成功、不关旧 Session；事务成功但导出失败返回 `export_pending`，允许按检查点 ID 重建文件，不能重做交接。旧文件只能作为待核对材料。

不保存令牌、配对凭据、MCP 环境或完整敏感日志。原始输入按现有历史数据访问规则处理；工具结果、导出和审计各自最小化。清理只能移除无引用的历史产物；活跃目标、待审批、未决效果、恢复绑定及仍需去重的收据不得按文件数量删除。删除任务先撤销执行权并核对在途操作，再清理数据，保留防迟到事件复活的记录。

## 6. 通用工具与授权契约

### 6.1 四个通用任务工具，不开放调度控制台

以下是 `ewe-tools` 的**目标契约**。四个通用工具和既有 `thread_*`、`subagent_*` 使用同一个 ToolRegistry，是否出现在本轮 Toolbox 取决于授权。没有 `lonewolf_*`、`swarm_*` 等重复工具，也不向模型开放 `rotate_session`、`approve_goal` 或权限审批。MCP 参数用 `snake_case`，宿主命令与 SDK 新增字段用 `camelCase`，工具适配代码负责转换。

| 工具 | 所需操作 | 参数 | 返回与副作用 |
|---|---|---|---|
| `get_goal` | `GoalRead` | `{}` | 当前 Run 的目标、约束、验收项、进度、阻塞、版本和可见证据引用；无目标返回 `goal: null`，不隐式创建 |
| `update_goal` | `GoalUpdate` | `expected_goal_revision`、`expected_progress_revision`、非空 `changes[]` | 只更新进度，返回新版本、未完成项与待核验项；不改变目标原文、权限或 Run 状态 |
| `enhance` | `Enhance` | 当前可见的 `source_input_id`、`expected_input_revision`、可选 `focus` 与 `proposal` | 返回 `draft_id`、候选目标、差异、假设与问题，或明确的不可用原因；不执行任务、不隐式采用 |
| `handoff_commit` | `HandoffCommit` | `status`、`summary`、`done_criteria`、`completed_items[]`、`failed_or_ruled_out[]`、`next_steps[]`；可选字段见 §8 | 返回 `checkpoint_id`、`epoch`、`action`、`end_turn` 以及导出状态。宿主决定后续，不接受模型指定 Session、路径或接手人 |

宿主在本轮输入中提供可引用的 `source_input_id` 和输入版本，只包含本轮有权访问的材料。写操作另带可信调用上下文与稳定操作 ID，由宿主适配层绑定，不要求模型填写。模型不能传任意 `run_id`、伪造输入来源、填写 `verified_by_host` 或覆盖真实工作区版本。`thread_*`、`subagent_*` 本身需要的目标 ID 例外，但仍必须检查显式关系和授权。

`update_goal` 的 `changes` 为有类型的操作：`report_item`（验收项 ID、`pending | working | reported_done | blocked`、说明与证据引用）、`add_blocker`、`resolve_blocker`、`set_next_steps`、`request_review`。`reported_done` 必须提供证据或明确的待人工核验说明。整批比较版本、校验后一次提交，不支持任意 JSON Patch。无目标时拒绝写入，先由用户提交目标。`GoalUpdate` 默认要求同时有 `GoalRead`。

示例：模型报告测试证据，不自行签署验收。

```json
{
  "expected_goal_revision": 2,
  "expected_progress_revision": 4,
  "changes": [
    {"op":"report_item","item_id":"C2","state":"reported_done","evidence_refs":["result:test-17"]},
    {"op":"set_next_steps","items":["核对旧格式导入结果"]}
  ]
}
```

工具定义拒绝未声明字段、越界引用、空操作和超限输入，不静默截断用户约束。V1 交接摘要不超过 500 字符、渲染正文不超过 64 KiB；其他写入需设定单项和总量限制，组装后的 Prompt 仍遵守调度器总容量。动态证据和模型文本只能进入数据段，不能变成系统指令。

### 6.2 从本轮授权到 Toolbox

宿主为当前主体和回合签发 TurnToolGrant，按**操作**而非工具组授权。除上表四项外，分别定义 `ThreadSpawn / ThreadMessage / ThreadStatus / ThreadCancel`、`SubagentRun / SubagentWait / SubagentMessage / SubagentCancel`。例如可以查询已授权子任务的状态而不能派发新任务。`RequestRotation` 是受控用户操作或策略请求资格，不是模型直接切换 Session 的权力。工作区、委派上限、模型、设备、审批和预算仍分别受限。

```text
当前允许操作 = 用户有效授权 ∩ 角色上限 ∩ Run 授权范围 ∩ 模式约束
             ∩ 阶段允许集 ∩ 后端可强制执行的能力
本轮有效操作 = TurnToolGrant 已授予的操作 ∩ 当前允许操作
Toolbox = { 工具 ∈ ToolRegistry | 工具所需操作 ⊆ 本轮有效操作 }
```

下表描述角色与策略组合的**申请上限与默认行为**，不是按角色硬编码的工具表。「可选」须显式配置并通过上述校验；自定义 Bot 未声明的新增能力默认关闭。

| 角色与执行策略 | 读目标 | 报进度 | 增强草案 | 提交交接 | 自动换底 | 委派 |
|---|---|---|---|---|---|---|
| Standard 普通 Agent | 有目标时 | 可选 | 可选 | 可选 | 关闭，可选 | 另行授权 |
| `@ewe` 总控 | 本 Run | 可选 | 可选 | 可选 | 关闭 | 白名单独立 Thread，不直接派发叶子 |
| Swarm 的 Coordinator | 本 Run | 是 | 是 | 是 | 关闭，可选 | 有界 Hosted 子任务；本人硬只读 |
| Hosted Developer / Explorer / Reviewer | 自己的 Run | 按职责 | 可选 | 可选 | 关闭，可选 | 禁止再次派生 |
| 选定执行者 + `/lonewolf` | 本 Run | 按授权 | 按需 | 自动换底必需 | 默认开启 | 所有阶段均禁止 |

父授权分为「本人可做」和「可委派给受控子任务的上限」。只读协调者可以在用户已授予委派写入范围时派发 Developer，不能仅凭 `canSpawnSubagents` 获得该范围。用户明确要求只读时，子任务也不得写。提交宿主管理的进度记录不是授予 Agent 工作树写权限。

建议扩展 Bot frontmatter 声明**所需能力**，例如一个只记录结论的普通研究 Bot（示意）：

```yaml
execution_mode: standard
run_capabilities: [goal_read, goal_update, handoff_commit]
canSpawnSubagents: false
disallowedTools: [write, edit, subagent]
```

此 Bot 不能调用 `enhance`、派发或自动换底。自定义 Bot 选择独狼模式即受全程禁派生约束，但不自动得到工具；若策略要求自动换底，启动前必须核实已获 `HandoffCommit` 等必要能力，否则告知缺项并拒绝自动模式。`/lonewolf` 必须收紧角色原有的派发能力；若角色职责要求必须委派、或配置同时要求独狼与强制派发，则拒绝组合，不能依赖提示词劝阻。旧 `canSpawnSubagents` 仅参与委派判断，不再决定能否连接通用工具。后端原生 Agent / Task 工具、MCP 和其他派发入口均须受同等限制；无法强制禁派生时不启动要求该保证的模式。

### 6.3 绑定、列举与调用

1. **绑定**。宿主按 `domain + subject + thread + run + start + turn + epoch + bindingGeneration + policyRevision` 绑定一次执行，核实 Run 所有权、可见范围、实际访问上限与阶段。句柄只用于证明调用身份和关联授权，不携带可由模型修改的权限。未取得真实 Turn 绑定前最多提供受限预览，不接受占位 ID 的状态写入。
2. **阶段**。工作阶段按 §6.2 签发；交接写入阶段只保留已获准且必要的 `get_goal` 和 `handoff_commit`，要求收尾后拒绝进一步写入。等待、暂停、停止、结算或绑定失效时撤销模型写权限。恢复先核验再重签，不复制上轮令牌或过期策略。
3. **列举**。ToolBroker 校验绑定和当前授权，从 ToolRegistry 装配 Toolbox。`tools/list` 返回其中的名称、说明和参数结构；提示也从这些定义生成。角色名、客户端缓存和上次列举结果都不能扩大授权。
4. **调用**。`tools/call` 不要求先列举。ToolBroker 用同一份定义和授权规则检查操作、参数、具体目标与关系；写入按第 6 项核对收据和版本。分发前、跨 I/O 返回后和提交变更前复核停止意图、绑定和撤权。即使刚列出 `update_goal`，撤销 `GoalUpdate` 后也必须拒绝新写入；已在途的效果按原操作核对。用户命令独立鉴权，不依赖模型句柄。
5. **隔离**。[现转发器](../../src/orchestrator_mcp.rs)按路径重读句柄。目标是为每次执行隔离句柄与绑定代次，确保旧进程读不到新凭据，能核验进程退出和句柄撤销。仅覆写同一文件不算隔离。工具或权限指纹变化时按 §11.2 处理。远端未提供等价可信通道时不注入本机 MCP。
6. **重试**。写操作由可信宿主把稳定工具调用标识映射为持久命令 ID。先验身份和目标，再查同主体、同请求摘要的收据，再比较版本；同 ID 异参冲突。MCP 传输请求号与模型自报的 `tool_call_id` 都不是跨重连的唯一凭据。无法建立稳定关联时不自动重试变更，先从宿主核对原收据。

错误至少区分 `access_denied`、`stale_binding`、`turn_changed`、`revision_conflict`、`invalid_params`、`unsupported_capability`、`budget_exhausted`、`persistence_failed` 和 `outcome_unknown`。版本冲突返回授权范围内的新版本提示，结果未知只查原操作。MCP `isError` 和结构化错误码均要保留；不向无权调用者泄露目标存在性或敏感内容。

## 7. Goal 与 Enhance 的完整流程

### 7.1 目标从哪里来

- **原文直接发送**：创建 Run 时保存输入与来源。任务模式从原始请求建立最小目标，不强制做一次模型增强；未给定的验收条件保持待澄清。简单普通对话可以没有结构化目标。
- **增强后发送**：先生成与输入版本绑定的草案；用户选择「采用并发送」时，校验原文、附件、草案版本和目标入口，将采纳记录、输入、正式目标和新 Run 一起提交。关闭、编辑原文或换目标后旧草案失效。不得先写到某个「当前会话目标」再猜下一条发送属于谁。
- **运行中修订**：`enhance` 可生成建议；仅受权用户对具体版本确认后可修订正式目标。若改变当前执行方向，按 `Steer` 的安全边界使旧计划失效并处理在途副作用；普通补充只追加输入。回答某项方案不代表批准工作区操作。
- **蜂群派生**：父级下发的是标明来源、受限的 `parent_brief`，作为子 Run 的任务范围，不是用户的新授权。只传必要的目标切片、引用和上限。子任务不能写父目标；父级仅通过授权的结果、产物和证据做验收。

`draft → accepted | rejected | stale` 表示草案裁决；`accepted` 不代表模型收到输入。提交事务失败原草案仍可核对，重试按同一收据找回 Run。对已提交但 Worker 未接管、已接管未确认输入、已确认输入分别展示真实状态。Busy、首个文本事件和 `turn_id` 都不是输入送达证明。

### 7.2 增强只处理输入，不启动隐藏任务

三种入口共用草案校验：输入框主动增强、Agent 调用 `enhance`、策略在用户启用后建议增强。结果应包含原始需求引用、候选目标、不可变约束、验收条件、建议步骤、验证方式、假设和待确认问题，按增删差异展示。推断不得冒充用户原话。

- **回合内**：模型可在 `proposal` 中提交当前回合已整理出的候选内容，宿主只校验、对比、保存。未提供候选内容时可使用确定性结构化整理；需要额外生成则返回待处理建议，不占用当前槽位同步等待第二个 Agent。
- **输入阶段或安全边界**：需要生成式增强时，仅用能够强制关闭内生工具、MCP、派生及工作区访问的受控推理路径，只传已选择材料，限制时长、用量和调用次数，支持取消。运行中计入对应预算，不允许递归增强。Lonewolf 不启动另一个执行者；不能保证时只提供当前回合提案或手动编辑，明确说明原因。
- **没有授权或后端不支持**：不偷偷改用普通可执行 Session；仍允许用户按原文发送。只读模式不等于无工具模式。自动生成不自动提交、不要每次换底重新增强。

### 7.3 进度和完成判定

目标视图用 `active / blocked / ready_for_review / verified` 区分推进、阻塞、待验收和已核验。`request_review` 只提交待验收请求；仅宿主在核对证据后标记 `verified`。它不替代 Run 的 `Succeeded / Failed / Stopped` 终态。

`get_goal` 返回当前目标及其真实进度，`update_goal` 只报告变化。宿主把验收项与命令结果、测试记录、产物路径或人工判断关联。模型自述只算报告；未运行、失败、证据过期和无法验证分别标记。验收时检查必需子任务、目标版本、约束、未决副作用和剩余标准。未完成则明确指出下一步或等待条件，不得简单用「全部打勾」触发无限续跑。

非终态的后继必须在本 Turn 尚可登记计划时决定。对需要最终复核的模式，在收尾前登记唯一验收步骤或等待；若错过时机且已终结，只能展示未验证结论并由用户创建关联新 Run，不补发隐藏 Turn。

## 8. Handoff、Checkpoint 与 Rotation

### 8.1 一次提交如何决定后续动作

**Checkpoint 保存事实；Handoff 组织这些事实供下一段工作使用；Rotation 才更换 Session。** 委派另建子 Run，既不是交接的隐式效果，也不能用交接解决所有权迁移。

`handoff_commit` 沿用当前结构化字段。补充允许 `objective_and_constraints`、`suggested_skills`、`reference_paths`、`risks_and_notes`、`markdown` 和证据引用。正式目标以宿主版本为准，正文有冲突时标注并拒绝冲突的自动恢复。校验空条目、长度和敏感信息；`in_progress` 要求至少一条具体可验证的下一步。宿主附加时间、来源、目标及进度版本、实际工作区标识、Git HEAD/差异摘要或非 Git 现场、已知未决效果和最近失败尝试。模型不能伪造这些字段。

| 条件 | 宿主行为 | 工具返回 `action` / `end_turn` |
|---|---|---|
| `in_progress`，普通工作中只保存进度，无暂停或换底请求 | 仅保存，不登记新步骤，不改变模式、预算或 Session | `saved / false` |
| 手动请求「保存后暂停」或安全条件不足 | 保存可核对事实，安全收尾并暂停，保留明确的继续位置 | `pause / true` |
| `waiting_user` | 绑定具体问题和等待版本；无有效问题则暂停待核对，不自动继续 | `wait_user / true` 或 `pause / true` |
| `completed` | 进入验收判断，不为已完成任务浪费新 Session；证据不足时不宣称成功 | `review / true` |
| `in_progress` 且手动或策略已请求换底、检查合格 | 同一提交登记检查点和唯一换底后继，前轮结束前不执行 | `rotation_planned / true` |

`status` 是模型对工作状态的报告，不是调用者选择调度动作的开关。发生冲突时，先处理停止、撤权和无法提交等硬阻断，再处理暂停、待决问题与验收，仅剩余可继续的任务才评估换底。宿主的 `SaveCheckpoint` 可直接根据已提交事实保存，不必调用模型完成一次交接。`saved` 不保证未来自动接续；手动继续仅针对明确暂停且已记录继续位置的非终态 Run。交接专用阶段不能以 `saved / false` 无限停留。用户 Stop 始终阻断未发动作，已在途的结果保留核对。

### 8.2 从请求到接续

```text
Working ──手动 / 策略阈值──► 收尾请求
    ├─ 当前 Turn 可安全提交 ─────────────────────────┐
    └─ 需要专用写入 Turn → 登记唯一写入后继 → 提交 ─┤
                                                   ▼
                           持久化检查点 + 宿主裁决
                      ┌────────────┼──────────────┐
                   暂停 / 等待     验收         换底计划
                                                 │ 前轮结算、释放、效果已知
                                                 ▼
                              核对旧绑定 → 更换 Session → Epoch + 1
                                                 │ 重新鉴权，领取唯一恢复步骤
                                                 ▼
                                    恢复事实核对 → Working
```

1. 现有 `PlanNextTurn / PlanWait / PlanHandoff` 共享本轮唯一后继位置。[命令条件](../../crates/ewe-core/src/turn_scheduler/commands.rs) 要求真实 Turn 已接受、未结算、未释放、未取消。若需要专用写入轮，先为工作轮登记 `PlanNextTurn`，由写入轮登记下一步；不能为同一 Turn 同时登记写入和换底。工具与手动请求竞争时按事务顺序处理。
2. 只保存检查点不写 `next_prompt`。换底分支扩展 `PlanHandoff` 事务使用已校验的结构化检查点、策略生成的恢复内容和预期版本。等待使用 `PlanWait`；保存后暂停需原子登记**受暂停门控的继续步骤**与暂停意图，不靠清空计划让 Run 意外终结。上述组合若现有命令无法原子表达，先扩展宿主内部事务，不能串行发送两个可能只成功一半的命令。
3. 前轮结束、实际释放、外部效果明确后再执行 Close/Open。第一阶段复用已有**先关后开**路径：回读检查点、核对原绑定、关闭旧 Session，按原操作 ID 打开新 Session。支持双 Session 时可按调度设计先准备、再切换、最后回收；任何路径都不能同时运行两轮。Open 明确失败才允许受控重试；结果未知先查原收据。
4. 绑定时一次性比较 Run、控制版本、来源周期、旧 Session 和后继，更新新绑定、周期及恢复关联。手动恢复、重启重查和自动续跑都消费同一位置。Stop 在 Open 期间到达，已创建的孤儿 Session 仅清理，不发送恢复 Prompt。
5. 恢复输入按优先级组装：当前权限与模式限制 → 最新已确认目标和用户调整 → 检查点及真实性提示 → 未决影响、剩余验收与失败路径 → 新补充与附件引用。来源清晰、按容量裁剪历史，不裁掉硬约束；核对工作区漂移、待审批和任务归属后才继续写。重用同一 Run 的预算、等待批次和子结果，重置的只有本周期上下文计量。
6. `Prepared` 表示检查点和换底计划已提交，`Bound` 表示新 Session 已绑定，`Accepted` 表示恢复 Start 已获接管，只有 `input_ack=true` 才记 `Applied`。缺少该能力时保留 `Accepted` 和交接记录，按真实结果验收，不能因为缺 ACK 自动重发。`Applied` 也不证明模型理解或任务完成。

### 8.3 异常裁决

| 情况 | 处理 |
|---|---|
| 写入轮缺失、正文无效、窗口不足或无可用 MCP | 从可核实记录生成标明降级的应急摘要并暂停；不能伪造下一步、相信工作区同名文件或无条件换底 |
| 磁盘故障、收据未知、事务中断 | 存储异常冻结自动派发，保留紧急停止路径；恢复后先查原事务和 Worker，不按文件推断成功 |
| 等待审批、写入效果未知、工作区漂移 | 不自动批准、不重播写入；显示差异和需要核对的操作。只读事实不足时转人工 |
| 换底中补充、Steer、另发任务 | 补充跟随当前 Run；Steer 作废旧计划并核对旧效果；新任务留在 Thread 队列，不注入旧上下文 |
| 用户停止、撤权、预算耗尽 | 停止使旧计划失效；撤权阻止不再允许的动作；预算耗尽暂停或结算。不得靠手动重试、换底或重启绕过限制 |
| 断流或进程重启 | 区分执行结果、资源释放和输出是否完整。按原操作 ID 核对在途动作，禁止凭最新消息猜测任务已退出 |

## 9. 执行策略

### 9.1 Lonewolf：只保留独立执行所需的策略

独狼负责「何时收尾、能否续跑、何时停止」，不持有独立 Goal、增强器、检查点写入器、MCP 工具表或第二套调度循环。

| 参数 | 首版默认 | 解释 |
|---|---:|---|
| `maxContextTokens` | 200,000 | 配置上限，不得覆盖模型真实可用窗口 |
| `maxTurnsPerEpoch` | 50 | 历史字段名，实际为推理步骤软阈值，非调度器 Turn 数 |
| `minContextTokensForTurnHandoff` | 100,000 | 软阈值还需达到此上下文量 |
| `hardMaxTurnsPerEpoch` | 150 | 低 token 空转的绝对步骤上限 |
| `steerGraceSteps` | 6 | 仅用于安全收尾，不把内部提醒当作用户 Steer |
| `maxAutoHandoffsPerRun` | 5 | 同 Run 最多自动换底五次，第六次之前暂停，不重置总预算 |
| `maxRetainedEpochs` | 10 | 历史导出保留目标，不删除未消费检查点与审计所需事实 |

在可观测的模型调用前、工具返回后及回合收尾前检查。按现有口径将同一段文本与并行工具批次合为一次推理步骤，重连按事件与调用 ID 去重。**实际窗口预留优先于固定阈值**：

```text
可用余量 = min(配置上限, 真实窗口) − 已占上下文 − 预计工具回包 − 交接预留 − 安全余量
请求收尾 = 手动请求 || 余量不足下一步 || 步骤 >= hardMaxTurnsPerEpoch
        || (步骤 >= maxTurnsPerEpoch && 上下文 >= minContextTokensForTurnHandoff)
```

计量缺失时使用有来源标记的保守估算，不把未知当零，不重复扣除系统提示。无法预留写入窗口时应急暂停。收尾请求后禁止开启新探索，当前原子操作安全完成后优先交接；已完成则验收，不强制换底。

沿用连续无进展、`A → B → A` 震荡和重复待办检测，但结合目标验收项、真实结果和未决效果。连续两个周期没有可核实的新进展，或同一未决问题反复震荡时暂停，说明比较依据。只读研究产生新证据属于进展；仅 Git HEAD 不变、换句话描述下一步、增加无关文件都不能单独决定成败。自动额度只在成功绑定自动换底时计一次，申请与重试共用同一预留；重启、手动继续不能重置。

### 9.2 Swarm：协调者和子任务复用同一套能力

- 总控派发独立蜂群任务，协调者以硬只读身份评估、决定、拆分、验收。直接选用蜂群时由同一入口启动协调者，不再包一层同名 Agent。没有复杂任务时允许只派一个 Developer，不为展示并行而增加任务数。
- 先持久登记等待批次、成员、结果版本、完成条件和启动意图，再让子 Run 可执行。默认 `AllSettled`，强依赖才使用 `AllSucceeded` 或 `FailFast`。父轮等待不占最后一个模型槽；子任务先完成、重连或通知重复时只触发一次验收。
- 子任务各有目标、预算归属、工具和工作区范围。父级只收到可见结果，不能直接代子任务写进度或批准操作。写入按实际工作区互斥；不能把并行委派等同于允许并发写同一工作树。
- 父级交接保留等待批次，不克隆子 Run、不重复派发；子级交接不重置父级等待。等待批次是持久条件，不是第二个后继。如果本轮已有 `PlanWait`，只允许保存进度，换底推迟到下一可计划的回合；换底计划已登记时只记子结果，恢复后按原批次重算是否可以验收。
- 验收检查真实差异、测试和产物。失败、取消、转独立不是成功；返工建关联新 Run，沿用调度设计的有界返工与根预算。
- 受管前景、独立后台、等待依赖分开。停止只沿所有权关系传播；Promote 走独立的控制权变更流程，不从 Handoff 推导。后端内生任务若无独立受控执行身份，只能按后端能力观测，不能冒充拥有本轮工具的 Hosted Run。

### 9.3 Standard：不引入隐式长任务

没有策略计划时沿用单轮结算。允许单独启用目标、增强或保存检查点，不要求启用委派；明确启用手动或自动换底后复用 §8，仍不切成独狼。工具不可用时普通文本对话仍可继续，不能谎报已保存或已恢复。

## 10. 宿主、SDK 和默认工作台

| 入口 | 改动与可观察结果 |
|---|---|
| [命令目录](../../crates/ewe-core/src/commands.rs)、[命令菜单](../../defaults/extensions/conversation/slash-menu.tsx) | 将 `/swarm`、`/lonewolf` 注册为接受任务参数的 `builtin`，由 `v1.commands.list` 提供。内置命令优先，不转发同名工作区命令、Skill 或后端；宿主复核结构化模式，不能只靠前端解析 |
| [BotStore](../../crates/ewe-core/src/bot.rs)、[启动入口](../../src/bootstrap.rs)、[总控](../../.agents/bots/ewe.md)、[协调者](../../.agents/bots/coordinator.md) | 保留真实角色，停止加载旧内置独狼 Bot，不增加蜂群 Bot。将旧独狼提示中的通用约束移入宿主规则，特有的收尾、禁派生与恢复规则移入执行策略。MCP 工具列表不出现模式切换命令 |
| [现有工具入口](../../crates/ewe-core/src/orchestrator.rs)、[发送](../../crates/ewe-core/src/agent/module.rs)、[流处理](../../crates/ewe-core/src/agent/streams.rs) | 直发、`thread_spawn`、`thread_message`、Hosted 启动/追问、父级唤醒、交接写入、自动恢复和手动恢复统一签发 TurnToolGrant、装配 Toolbox 与提示；不靠 `caller_read_only` 或 `is_lonewolf` 单独放权 |
| [宿主装配](../../src/bootstrap.rs)、[CLI](../../src/main.rs)、[Worker](../../crates/ewe-bridges/src/sheepcote/daemon.rs) | 宿主提供共享的 ToolRegistry 与 ToolBroker，`ewe tools mcp` 启动薄适配器 ToolServer。新服务标识、启动参数及放行规则按 §11.2 一起核对 |
| [Shell 设置](../../crates/ewe-shell/src/engine.rs)、[设置界面](../../defaults/extensions/settings/index.tsx) | 「默认任务模式」显示蜂群 / 独狼及一句行为说明；只影响新路由。阈值显示实际生效值和作用范围；保存后重新读取并验证路由结果，不只验证设置文件 |
| [SDK](../../crates/ewe-shell/sdk/agent.ts)、[Conversation store](../../defaults/extensions/conversation/store.ts) | `AgentExecutionMode` 支持三值；保留 `execution_mode` 兼容投影，不再将所有非独狼值折叠为 `standard`。按 Run ID、控制版本和目标版本订阅，拒绝旧快照覆盖新任务 |
| [会话](../../defaults/extensions/conversation/index.tsx)、[输入框](../../defaults/extensions/conversation/composer.tsx) | 新任务显示模式、增强预览和「采用并发送 / 编辑 / 放弃」。运行中显示目标、证据、阻塞和交接状态。分开「保存进度」「换底继续」「停止」，用宿主返回的可用操作和原因控制可见性 |
| [侧栏](../../defaults/extensions/navigator/ewe-sidebar.tsx)、[伴侣](../../defaults/extensions/ewe-companion/console.tsx)、[气泡](../../defaults/extensions/ewe-companion/bubble.tsx) | 展示真实模式与阶段。蜂群显示已结算数/总数和待审；独狼显示 Epoch、续跑额度与暂停原因。恢复中的「已接管」不显示为「已送达」。同一 Run 多端一致 |

**同名区分**：默认工作台的 [Toolbox 面板](../../defaults/extensions/toolbox/extension.json)（`mod.local.toolbox`）是界面扩展。打开或隐藏面板不会改变本轮 Toolbox，也不会授予模型任何操作。

建议新增宿主读模型 `RunView { runId, executionMode, controlRevision, goal, progress, waitingFor, checkpointSummary, rotation, budget, allowedActions }`。按需读取交接详情，不把每轮正文复制到所有侧栏。命令区分 `PrepareEnhancement`、`AdoptDraftAndSubmit`、`ConfirmGoalRevision`、`SaveCheckpoint`、`RequestRotation` 和现有 `Resume / Stop`。未绑定 Run 的草案只能由原主体、原输入版本操作；工作台不能伪造模型工具收据。

保留现有 `v1.agent.handoff.read / rotate / resume` 作为迁移适配入口。修改已有任务时明确目标 Run，按命令比较相应版本。`Stop` 只要求域、Thread、Run 和停止权限匹配，不因 Turn、Epoch 或控制版本变化而失效。仅有 `conversationId` 的旧变更请求若不能证明原目标，返回需刷新，不猜当前前景任务。历史详情只读。审批与业务决策独立展示，继续沿用可信审批通道；不直接修改自动生成的 `defaults/ewe.d.ts`。

## 11. 兼容、实施顺序与回退

### 11.1 旧值如何解释

| 输入或存量 | 读取规则 | 新写入 |
|---|---|---|
| 普通记录缺省、`standard`、旧解析别名 `orchestrated` | 保持普通语义；不能因为英文相似升级为蜂群 | `standard` |
| `lonewolf`、`lone_wolf`、`lone-wolf` | 保留独狼与禁派生限制 | `lonewolf` |
| `/swarm` 或 `/lonewolf` | 新建任务选择策略，不覆盖 Bot 身份 | 独立的 `executionMode` 与角色字段 |
| 旧内置 `@lonewolf` | 迁移期只在明确的新任务命令位置转换为 `/lonewolf`，提示新语法；同名自定义 Bot 有歧义时要求选择。历史消息不重解析 | 不再写入特殊 Bot 标签 |
| `@swarm`、`@coordinator` | 不引入内置 `@swarm` 别名；用户同名 Bot 及协调者都按角色解析，标签本身不授予模式或权限 | 角色与模式分开 |
| 历史 `@coordinator` 会话，缺少独立 Run 事实 | 可按有证据的角色展示旧记录，不追造活动子任务、授权或恢复计划 | 下一次新任务重新解析 |
| 旧 `orchestration.defaultTaskBot: coordinator / lonewolf` | 新键缺省时映射为 `swarm / lonewolf`；新旧键同时存在时使用合法新键并提示冲突 | 用户下一次保存时规范化为 `defaultTaskMode`，保留无关设置 |
| 文案「Orchestrator 模式」 | 仅是旧产品称呼，不创造原本不存在的存储别名 | 展示「Swarm · 蜂群」，模式值写 `swarm` |
| 未知模式、未知角色或无法证明归属的旧状态 | 历史可只读展示，执行明确报错；不回退到宽权限模式 | 用户纠正后再创建 |

保留 `orchestration.loneWolf` 和既有 `handoff_policy` 字段的兼容读取。有效策略按内置默认、全局配置、受信 Bot 声明、显式且获准的任务覆盖合成；上级硬上限不可放宽。旧 `lone_wolf_state` 只作历史投影。若能证明原 Run 和绑定，可迁移为带来源的历史检查点；否则保留只读资料，人工确认后创建关联新任务。不得将一个 Conversation 的全部历史压成一个正在运行的 Run。

### 11.2 工具命名与接入迁移

下表是从 `051add0` 到目标架构的迁移设计，**不是已可用的别名或命令**。旧 Orchestrator 的职责要拆开，不能把它整体改名为 Toolbox。

| 基线名称或实现 | 目标 | 迁移约束 |
|---|---|---|
| `ewe-orchestrator` | `ewe-tools` | 会话 MCP 注册名与 `initialize` 响应中的 `serverInfo.name` 一致；保留 `thread_*`、`subagent_*`、`handoff_commit` 工具名 |
| `ewe orchestrator mcp`、`src/orchestrator_mcp.rs` | `ewe tools mcp`、`src/tools_mcp.rs`（ToolServer） | 同步 CLI 分派、启动参数、句柄传递和 Worker 放行规则，保留进度及错误转译 |
| `OrchestratorEndpoint` | ToolBroker | 只迁移工具鉴权与分发；任务事实归 Capabilities，策略归 `execution/`，执行权归 TurnScheduler |
| `TurnTokenSpec` | TurnToolGrant | 用单轮主体、操作和目标范围取代成组开关；重新核验，不能照搬旧令牌 |
| `build_tools_list`、`dispatch_rpc` 中的工具定义与映射 | ToolRegistry 与 Toolbox | 定义只注册一次，按有效授权装配，清单与调用不再各维护一份映射 |

- **只选一个入口**。是否兼容旧 MCP 名或 CLI、兼容多久均待定。若需兼容，只在入口将旧名解析到同一路径；同一绑定不双注册、不双派发，失败不换名字重试。旧句柄和旧授权不因改名自动生效。
- **同步核对 Worker**。检查内嵌 Worker 与外部自管 Worker 的 `allowed_session_mcp_names` 和 `allowed_exec_prefixes`，精确匹配服务名、受信可执行文件及子命令。配置不匹配时明确提示，不扩大白名单、不静默回退。缺少必需工具时拒绝启动任务。
- **重验绑定**。Open、新 Start 和恢复前重新核对 MCP 名称及顺序、有效工具与权限指纹。发生变化时阻止复用旧绑定，撤权立即生效，不等待客户端更新。各后端能否安全刷新清单仍待实测；不能证明时在安全边界重建绑定，无法隔离则停用该路径。保留对原操作的核对和停止能力。

### 11.3 分阶段交付

| 阶段 | 交付 | 退出条件 |
|---|---|---|
| P0 基线 | 固化现有别名、总控保护、路由、交接、防循环、预算、停止与历史数据夹具 | 可重放典型旧数据，明确当前生产入口与调度库各自覆盖面 |
| P1 命名与路由 | 三值枚举、原生命令、角色与模式分离、旧入口兼容、配置及 SDK | 手输和菜单一致；不依赖模式 Bot；旧普通会话不升级；配置确实改变新派发结果 |
| P2 能力与存储 | 抽出 Capabilities 的通用校验、目标、草案、检查点，补齐事务、收据与 TurnToolGrant 的授权计算 | 普通角色保存不改模式；落盘失败不报成功；无独狼依赖也能测试 |
| P3 工具及普通任务 | 按 §11.2 接入 `ewe-tools`、四个通用工具、受控宿主命令与只读投影，先在有稳定 Run 身份的路径验证 | 清单与调用共用定义，各入口重签和拒绝用例通过；未支持后端明确禁用对应能力 |
| P4 独狼策略切换 | 窗口预留、收尾、唯一后继、停滞、接续与异常恢复；去除策略私有数据真源 | 交接全程禁派生，停止与重启不重发；新路径不再走旧 `plan_lonewolf_post_turn` |
| P5 蜂群接入 | 受控子 Run、等待批次、结果验收、父子交接、独立任务与审批归属 | 单槽无死锁、并发无双验收、父子目标隔离；不具备能力时不宣布已接管 |
| P6 上线与收敛 | 实机验证、历史只读迁移、分批启用、清理旧开关和独狼专用工具实现 | 测试矩阵通过；旧路径无在途任务、导出可重建、回退演练完成 |

**生产切换规则**：当前 AgentManager 仍负责旧任务。新能力不得仅以 `conversation_id` 模拟 Run；新调度路径需先具备真实 Run 身份、单一写入权、授权查询、收据和执行核对。按数据域及受管任务树选择唯一运行时，在切换前停止新接管并排空或隔离旧执行。仅可旁路比较纯策略输出，不能双写、双发 Prompt 或用旧链路补发新计划。若底层不能隔离同域资源，则整域排空后一次切换。

**回退**：先关闭新任务准入，保留 Stop、核对和清理；已接管任务由原运行时安全结束或暂停，不能将未决 Run 转给旧调度器。升级前做版本检查与备份，迁移在事务中验证引用和唯一性；不兼容旧版本拒绝打开新库。备份恢复只读核对，不恢复旧执行权、不从旧快照重播操作。配置迁移不主动改写用户 XDG 副本。

## 12. 验收矩阵与发布门槛

下面是计划用例，并非本次文档工作已运行的测试。执行记录须包含提交、后端和平台、有效能力、稳定操作关联、实际 Prompt / 写入次数、终态及释放证据。事件只记不敏感的身份引用、版本、阶段、裁决、拒绝原因和耗时，不记录原始令牌或完整正文。

| 编号 | 场景 | 必须观察到的事实 |
|---|---|---|
| M01 | 手输和菜单选择 `/swarm`、`/lonewolf`，经普通入口和 `@ewe` 派发 | 每次提交只创建一个对应任务；总控和所选角色未被覆盖，Bot 列表不含内置模式 Bot |
| M02 | 旧内置 `@lonewolf`、同名自定义 Bot、旧默认配置、未知模式 | 旧语法只走一次规范解析；不劫持用户标签；`orchestrated` 仍是普通模式，未知值不自动执行 |
| M03 | 单独选命令、发送失败、任务换底、任务结束后再发送 | 空草稿不启动；失败保留选择；换底沿用原模式；下个 Run 不继承临时选择 |
| M04 | `@reviewer /lonewolf`、无委派权的角色请求 `/swarm`、活动任务中改模式 | 保留只读限制，拒绝越权派发，不热切换或改变 `/mode` 权限等级 |
| M05 | 引用、增强草案、交接正文含命令，或同名 Skill、模型工具尝试切换 | 只有用户的新任务命令生效；不发生二次解析、隐藏派发或同名后端调用 |
| A01 | 普通只读 Bot 仅获 `GoalRead + HandoffCommit` | Toolbox、提示与 `tools/list` 只含 `get_goal`、`handoff_commit`；可读本任务并保存，不能增强、派发、写工作树或进入独狼模式 |
| A02 | 直接调用隐藏工具、列举后撤权、旧 Turn/旧 Epoch 迟到、跨主体或跨 Run 请求 | ToolBroker 拒绝越权调用，状态不变；旧进程无法获取新句柄；敏感数据未返回 |
| A03 | 直发、派生、追问、唤醒、手动和自动恢复，含工具或权限指纹变化 | 同一条件下 Toolbox 一致；变更时不复用旧绑定，重签后旧访问失效；独狼无法经任何通道委派 |
| G01 | 两次并发更新同一进度版本、相同调用重试、同 ID 异参 | 只有一次变更；原请求可查回；过期或异参明确冲突 |
| G02 | 模型删除验收项、父 Brief 假冒用户确认、子任务修改父目标 | 全部拒绝；子级报告完成不等于父级验收通过 |
| E01 | 增强后编辑原文、放弃、双击发送、提交失败或 Busy | 过期草案不生效；采用只创建一次 Run；输入送达状态不虚报 |
| E02 | 后端只能只读不能禁用工具、增强被取消或超时 | 不启动有工具的隐藏推理，不改工作区，用户仍可按原文发送 |
| H01 | 同 Epoch 多次保存后再请求一次换底 | 记录互不覆盖，前几次不关闭 Session，只有一个切换和恢复 Start |
| H02 | Markdown 已生成但事务失败；事务成功但导出失败 | 前者无有效提交及换底；后者仅重建导出，不能重复提交 |
| H03 | `PlanWait`、普通下一轮、自动换底和手动换底竞争 | 同一 Turn 只登记一个后继，终态后无法补计划 |
| H04 | 在写交接、Close、Open、绑定、恢复 Start 各阶段 Stop、重启或丢响应 | 不误停下一任务，不重发，孤儿可回收；无 `input_ack` 不记 `Applied` |
| H05 | 换底中补充、用户调整方向、队列新任务、权限变化 | 旧计划失效或按目标接续，附件和约束保留；新任务不串入，撤权即时生效 |
| L01 | 49/50 步、低于/达到 100k、150 步、200k、更小模型窗口 | 按触发组合和可用余量正确收尾，重连与并行工具不重复计步 |
| L02 | 无 Git 的只读进展、重复待办、状态震荡、第五次与第六次交接 | 真实进展不误判；无进展或达到上限暂停，预算不重置 |
| S01 | 单槽、子任务早到、父级交接、多个子结果同时到达 | 不占槽等待、不重复派发、只有一次验收，失败和转独立可见 |
| S02 | 用户只读、协调者有受限委派写权限、Promote 与 Stop 竞争 | 本人不写；子任务不越权；只沿有效所有权取消，不代答审批 |
| U01 | 桌面、Web、伴侣切换任务和重开窗口 | 模式、目标版本、真实等待原因一致；旧事件不覆盖新 Run，危险操作目标明确 |

**工具迁移验收**：核对 `ewe-tools` 的注册名、初始化响应、CLI 和 Worker 白名单。覆盖仅有旧配置、新旧名称并存、Worker 拒绝新前缀与后端无法刷新四种情况。同一绑定下新旧入口合计最多注册一次，同一写操作最多生效一次；不能安全迁移时明确拒绝，不借兼容路径绕过撤权。

**建议验证顺序**：先做模式、权限、草案和持久化的 Rust 单元/事务测试，再扩展 [独狼历史回归](../../crates/ewe-core/src/agent/tests.rs)、[换底回归](../../crates/ewe-core/src/turn_scheduler/tests/handoff.rs)、[真实 Worker 夹具](../../tests/turn_execution.rs) 与 MCP 转发测试。旧「独狼仅列出 `handoff_commit`」的断言改为「精确匹配本轮 Toolbox，同时无任何派发能力」，不能删除负向断言。

```bash
cargo test -p ewe-core -p ewe-shell -p ewe-bridges
cargo test -p ewe-platform --features web compiles_all_shipped_mods_and_frames_for_web
cargo test --no-default-features --features web --test turn_execution -- --test-threads=1
```

**发布前仍须实测**：真实后端能否禁止内生派生、能否在增强推理时禁用所有工具、MCP 清单刷新及旧句柄隔离、输入确认与真实用量、断线重启、存储写满、工作区互斥、实际 UI 渲染和多端交互。Mock、编译成功、旧版本测试或文件存在均不算以上证据。不能证明的路径保持关闭并给出原因。发现越权执行、停止后意外续跑、重复 Prompt、重复写入、检查点误报成功中的任何一项，阻止上线。
