# ewe TurnScheduler：任务执行、回合调度与恢复设计

**状态：v1 行为契约定稿，尚未切换生产入口。** 当前调度库为 v14，已支持本机前景调度和部分 LoneWolf 换底。前景提交点恢复、本机 Embedded Worker + Python ACP 和定向 ENOSPC 写错误注入回归已通过；真实 Pi ACP/MCP 和文件系统实际写满仍待验收。见 [本轮证据](#81-版本配对与本轮证据) 和 [未完成任务](#82-未完成任务)。

不要求兼容旧 API、存储格式或 Worker。本文裁定产品语义与 ewe 运行时行为；[Sheepcote 并行改造规格](sheepcote_turn_execution_v1.md) 裁定线协议、执行保证及两仓分工。两者优先于 [旧集成](sheepcote_integration_design.md) 与 [Thread / Subagent](thread_subagent_workspace_design.md) 中的调度约定。附录 A 仅为故障证据。

### 决策记录（已采纳）

| 决策 | 定稿结论 | 验收依据 |
|---|---|---|
| D01 | Run 终态不可逆；终态后的追问、返工和续作均创建关联新 Run | §2.1、D01 |
| D02 | Session 按实际上下文和权限复用，不按 Thread ID 直接复用 | §2.3、D02 |
| D03 | Stop 定向 Run，不因同一 Run 的 Turn / Epoch 切换失效 | §1.1、D03 |
| D04 | 命令按事务提交顺序裁决；停止阻断旧计划，不能追溯撤销已发生的效果 | §1.1、D04 |
| D05 | Worker 签发控制租约与代次，拒绝旧控制者；交权不等于释放执行 | §4、协议 SC1 |
| D06 | 有效投递窗口与持久收据共同去重，禁止历史操作重新包装 | §3.1、协议 SC2 |
| D07 | 克隆与备份恢复默认只读，导入新域不继承执行权 | §7.1、ID05–ID06 |
| D08 | Coordinator 默认等待全部指定结果，强依赖显式配置，返工有界 | §6.1、D08 |
| D09 | 以写入执行阶段为单位互斥，不持锁等待下一轮；共享卷限定唯一执行端 | §5、R07–R08 |
| D10 | 存储异常冻结自动化；紧急停止结果与未决意图先对账再恢复 | §7.2、D10 |

表中 D 编号也对应 §9 的专项验收。协议变更须同时更新两仓映射、向量与验收，不以兼容回退改变上述语义。

**核心决定：用户管理的是任务（Run），调度器派发的是回合（Turn），Worker 占用的是执行资源（Session、进程和工作区）。** 三者的结束条件不同。一次 Turn 结束，可能要回答用户、等待决策、汇合子任务、写交接单或切换上下文，不能直接弹出下一条消息。

首要验收：A 正在执行，用户停止 A 后立刻提交 B。B 立即可见，持久接管后无需重发。只要 A 受控退出、执行目标仍匹配且资源可用，就在原 Session 启动 B 一次。无法证明安全时，明确显示阻塞原因和可执行操作，不靠猜测超时、另开 Session 或重放 Prompt 解决。

## 1. 先定用户操作的含义

| 操作 | 确切语义 |
|---|---|
| 发送 / 排队 | 默认追加一个新的 Run，按宿主接受顺序 FIFO。输入框始终可用；普通 Enter 不再随延迟到达的 Running 快照变成中断。显示队列顺序，可撤回尚未领取的项 |
| 补充当前任务 | 指定 Run，在下一个安全边界加入上下文，不中断工具，不偷偷新建任务。目标已结束则提示改为新任务 |
| 立即调整方向（Steer） | 显式指定 Run 和当前版本，保留任务身份和新指令，停止已被替代的执行及其相关前景工作；核对结果后再计划下一步。目标变化则拒绝，不自动改投新 Run |
| 停止当前任务 | 终止指定 Run 的后续自动化，取消其受管前景工作。不是暂停、删除、回滚或停止整个工作台。已独立的后台任务继续，列出仍在运行的任务 |
| 停止并替换 | 一条命令原子登记 Stop(A) 和下一任务 B，避免其他提交插队。重复提交返回原结果 |
| 暂停 / 继续 | 暂停禁止派发下一步，当前操作在安全边界收尾；继续须指向同一暂停版本。已停止的任务不能被迟到的继续命令复活 |
| 回答决策 / 批准工具 | 必须关联具体待决项。回答方案不授予工具权限，批准工具不代表接受整个方案。旧排队项、子任务结果和重连均不是确认 |

**当前任务等待用户时**，输入区明确显示“答复当前任务”或“排入下一任务”，不靠猜测文本含义选择。停止期间提交默认进入下一任务。

**停止时已有队列怎么办？** 新默认：停止前积累的普通待发项保留并暂停，展示“继续队列 / 移除”，避免停止后另一条旧指令立即开始写文件。停止后明确提交的 B 不受这批暂停项阻塞。正常完成按 FIFO 推进；失败、中断或副作用未知时，依赖前序结果的操作不能自动继续。删除是单独操作，先撤销未发工作、核对在途执行，再清理历史；删除标记阻止迟到事件重建任务。

**关闭窗口不停止任务。** 关闭所有 UI 后，已授权任务、交接和等待仍由运行时管理；需人工确认时停在待办。停止后台服务、撤销设备授权、删除工作区作为显式运维操作，先禁止新派发，再收尾或记录待核对项。

### 1.1 并发命令与队列裁决

同一数据域由唯一运行时按事务提交顺序裁决。先验身份与授权，再查相同命令收据，最后检查目标和版本。命令返回 `commandId / disposition / targetId / revision`；`accepted` 只表示已持久接管，`already_done` 无新副作用，`conflict` 附当前版本供用户刷新，`rejected` 附明确原因。传输超时只查原命令。宿主内部使用不可变 Run ID；未确认创建时用原创建命令关联目标，不按活动窗口猜测。

| 竞争或状态 | 唯一裁决 |
|---|---|
| Stop / Stop；Stop 与换底、Steer、Resume | Stop 只要求目标域、Thread 与 Run 匹配并有权停止，不要求 Turn、计划版本或 Epoch 未变化。首次提交锁定停止意图，后续返回同一进度。先提交的旧计划若可能在途，逐项定向取消；后到的非清理动作拒绝 |
| Stop / 完成；Stop / 下一 Run | 终态先提交则返回 `already_done`，不停止下一 Run、也不暂停它的队列。原子“停止并替换”若目标已终结则整体冲突，不能悄悄追加 B |
| Steer / Steer；Pause / Resume；Resume / Resume | 比较 Run 控制版本，最多一个对同一版本生效。Steer 只用于活动计划；暂停后必须显式继续。不支持抢占时只登记意图并等待安全边界 |
| Pause / 执行中、等待中 | 立即禁止新步骤并通知受管子任务暂停；无可靠暂停能力则等本轮收尾。保存原等待条件，所有受管活动到达可恢复边界后才显示“已暂停”。暂停期间可拒绝待审操作，不允许批准后继续执行；继续时重验待办、预算与权限 |
| Approve / Stop | 运行时先停止则不再发批准；已发出的批准与定向取消由 Worker 按同一执行串行裁决，已进入工具调用窗口的效果转核对，不能显示“未执行” |
| 删除 / 新提交；撤回 / 领取 | 已进入删除的 Thread 拒绝新提交，保留删除标记至在途操作结算。撤回只对未领取项成功；已领取时返回实际目标，另行停止 |
| 自动验收 / 用户接管 | 接管事务使旧等待版本失效；已发出的验收先收尾或定向取消，不启动第二个验收 |

停止以提交序号划分旧队列与新输入。旧项变为 Held；恢复时按原相对顺序追加到当前可运行队列尾部，不抢占现有 B。同一批次内普通排队默认依赖前一项成功；Stop 后新批次首项 B 只等 A 安全结算，不要求 A 成功，也不继承 Held 项的依赖。显式恢复旧队列时重新确认首项的前置条件，批次内依赖不变。明确独立的项可在无资源冲突且前序已结算后推进。明确拒绝、失效附件等阻塞项可修改后作为新命令提交或移除；不静默跳过依赖。补充输入按命令 ID 记录消费步骤，若到终态仍未消费则原样退回用户，不自动另起任务。

## 2. 对象与不变量

| 对象 | 身份与职责 | 不应承担的职责 |
|---|---|---|
| Thread（Conversation） | 对话时间线、输入队列、当前前景 Run | 后端会话锁、整个子树的串行队列 |
| Run | 一个用户目标或一个子任务。持有策略、输入、预算、等待条件、检查点和结果；可跨多个 Turn 和 Session | 不能以一条流关闭判定完成 |
| Turn | 一次不可拆分派发的模型交互，有明确用途，如工作、验收、交接写入、恢复 | 不决定是否继续任务 |
| Session | 某台设备上可复用的执行上下文；有绑定代次和独占占用者 | 不是消息或任务的所有者 |
| Operation | 一次需要跟踪结果的外部动作，如启动、取消、打开 Session、提交工具副作用 | 传输重试不是新的业务动作 |

一个 Thread 最多一个前景 Run；Hosted 子任务是独立 Run，可并行，不另占父 Thread 的前景位置。每个 Run 同时至多一个未收尾的模型 Turn；并行工作必须有独立 Run。不同 Run 仍须满足 Session 互斥和工作区写入规则。

**分开记录三种关系**：来源（谁创建，供追踪）、生命周期所有权（谁能级联停止）、等待关系（谁需要这个结果）。例如 Coordinator 可以等待一个后台任务，但停止 Coordinator 不取消它。Promote 改变所有权和展示位置，不改历史来源，不重新启动。只有所有权边参与级联；禁止形成所有权或等待环。

### 2.1 不把所有现象压成一个状态枚举

**Run 合法转换**（未列出的转换拒绝；停止、删除和恢复都走同一套转换）：

| 当前状态 | 可进入 | 必要条件 |
|---|---|---|
| Queued | Running / Held / Settling | 首次取得前景位置或独立执行资格；暂存旧队列；或撤回、停止 |
| Held | Queued / Settling | 显式恢复队列，或移除 |
| Running | Waiting / Pausing / Settling | 持久记录等待原因、对象、解除条件和超时动作；请求暂停；或登记结论/停止 |
| Waiting | Running / Pausing / Settling | 对应版本的等待已满足、暂停或结算。子 Run 和审批状态单独保存 |
| Pausing | Paused / Settling | 已达到安全边界，或停止/自然完成先结算 |
| Paused | Running / Waiting / Settling | 恢复原计划并重新计算等待，或停止 |
| Settling | Succeeded / Failed / Stopped | 结论与资源已核实；撤回尚未执行的请求记 Stopped 并注明未执行 |
| Succeeded / Failed / Stopped | 无 | 不可逆；后续追问、重新执行、返工或明确续作创建新 Run，以 `continuesFrom` 引用原结果，不修改旧账 |

补充、Steer、答复、验收、暂停恢复和 LoneWolf 换底均保留非终态 Run；策略仍有后续步骤时只收尾本次 Turn，不把整个 Run 置为 Settling。停止意图在任何非终态优先阻断旧计划；若已在 Settling，只更新停止意图，不回到 Running。终态提交前 Stop 已接管则 Run 结算为 Stopped，保留各 Turn 的真实结果。

- Turn：准备 → 已派发 → 已接受 → 执行 → 结果已知 → 资源已释放。允许跳过中间观测；未派发撤回、明确拒绝无需虚构 Turn。执行结果与资源释放是两个事实，可乱序到达。
- 观测可信度：已核实 / 核对中 / 需人工处理。断流只改变观测，不等于执行失败。外部效果另记未发生、已确认或未知，不能从进程退出推导写文件已回滚。
- UI 根据上述事实投影，而非反向驱动执行。例如“正在停止任务，等待写入进程退出”“等待 2 个子任务，其中 1 个待审批”“交接完成，等待继续”。

**派发准入**：请求仍属当前计划、前置结果齐备、没有待决阻塞、目标与权限未变化、预算有余额，且 Worker 能独占所需资源，缺一不可。停止、查询、答复待办和资源清理不排在普通任务 FIFO 后面。等待必须向用户说明缺少哪一项。

**完成条件**：策略明确给出结论、必需子任务已结算、没有未处理的受管执行或阻塞性未知副作用。自然完成和 Stop 同时到达时保留真实 Turn 结果；若 Run 已先完成则 Stop 返回已结束，否则停止意图阻断自动链。独立后台任务不阻塞父任务完成，但必须保持可见。

### 2.2 身份、顺序与数据域

**身份不依赖本地历史。** 新建 Thread（ewe 会话）、Session（Worker 上下文）、Run、Turn、命令、操作、等待批次和审批使用各自签发方生成的随机 UUID v4，可带固定类型前缀。使用系统安全随机源；随机源不可用则拒绝创建，不回退到计数器、时间戳或目录名。创建时做唯一性检查，冲突不得覆盖。重试复用原 ID，不为同一对象重新抽号。第三方原生 Session ID 原样作为后端私有引用，不能作为 ewe 身份。

- **顺序不是身份**：FIFO 用事务接管顺序，展示用更新时间，流回放用流内序号。版本号、绑定代次和 Epoch 可递增，但仅在同一数据域、同一对象内比较；不得解析 ID 排序、推测最新会话或通过扫描最大编号恢复分配器。
- **数据域不是目录**：首次初始化权威数据库时事务生成随机 `domainId`，正常重启沿用，清空重建时必须更换。Chat、Code、常驻 `@ewe` 是域内入口，映射到实际 Thread ID；未创建时为空，不用 `session-1` 等固定 ID。只有显式创建命令能创建对象；未知 ID 的发送、审批或取消不能隐式创建或回退到当前会话。
- **身份不是授权**：所有命令、事件、去重收据、草稿、附件、编排句柄与交接记录按域隔离，控制请求另验主体、权限和当前控制代次。旧客户端重连须先比较 `domainId`；不匹配时丢弃旧投影、隔离未确认命令，不把旧请求换上新域重发。工作区内的交接文件也须匹配域、Run、Epoch 和已提交的检查点，不能按路径或文件名认领。

### 2.3 Session 复用与上下文重建

Thread 历史用于展示，Run 上下文用于决策，原生 Session 保存后端实际上下文。复用只允许同一授权范围内有连续关系的任务，不能把其他 Thread 的空闲 Session 当普通连接池借用。由运行时保存绑定描述与版本，Worker 返回实际生效配置与健康状态；派发前双方均校验。

| 变化 | 决策 |
|---|---|
| 普通追问、停止后续发；前一轮已释放且上下文健康 | 同一 Thread 复用，保留可用原生历史，不重发旧 Prompt |
| 模型或 Effort 改变 | 仅当后端声明可原位切换并确认实际生效时复用，否则重建 |
| 设备、Profile、工作树、角色、系统指令版本、工具集合、权限边界改变，或 LoneWolf 换底 | 不沿用旧上下文。重新授权后新建；不得借由原生 resume 恢复旧权限。临时凭据轮换不改变工具集合，但须确认旧授权失效 |
| 有未确认执行、旧写入或上下文损坏 | 先核对执行与资源；损坏的上下文隔离后才可重建。不能以更换 Session 绕过冲突 |

重建只注入当前授权的目标、约束、已核实摘要、附件和检查点，明确标识来源及可能缺失部分。不重播历史工具指令、审批或旧系统授权；无法恢复关键内容则待用户决定。上下文连续不意味着沿用旧执行权。

## 3. 一个决策者，一个执行权威

```text
Desktop / Web / Companion / MCP
             │ 带身份、目标和版本的命令 ↑ 快照与增量
             ▼
ewe Agent Runtime（每个数据域一个常驻写入者，可无 UI）
  任务策略：普通对话 / Coordinator / LoneWolf
  TurnScheduler：唯一领取、按条件派发、公平排队、预算和取消
  事务存储：任务、命令去重、等待、执行绑定、待发操作、事件游标
             │ 幂等命令 ↓                ↑ 可重放事实
             ▼
Sheepcote Worker（每个执行目标的权威）
  Session 独占、工作区写入许可、执行记录、审批、ACP / 工具进程
```

**选择本地优先、单写入者，不做多主。** 每个数据域有固定归属运行时，默认在用户主机运行；本地可与 Worker 同机部署。桌面、Web、伴侣和远端设备都是客户端，Cloud 只路由，不另建队列。归属运行时离线时可保存本地草稿，不宣称已接管，也不让另一客户端自行派发。首版不做自动跨机主从切换。

运行时决定“要不要执行”，Worker 决定“是否实际接受、是否已停止、能否再次占用”。Worker 不藏第二份 Prompt FIFO；受管 Session 的 Start、Cancel、审批和工具调用都校验当前所有者与代次。可多端只读订阅，订阅不夺取控制权。重启后先与 Worker 确认新的控制代次，拒绝旧连接迟到的变更命令；在途执行先对账，不因换代默认失效或重启。

### 3.1 持久化与推进

单机使用 SQLite 事务存储（WAL，关键提交使用可靠同步），保存当前状态和必要的操作记录，不以聊天 JSON 全量重写、日志回放或内存定时器作为调度依据。大附件先安全落盘，再事务引用；无引用临时文件定期回收。凭据和临时 Token 不进任务记录。

1. 客户端首次提交前生成稳定的 `commandId`，重试沿用。同一主体、数据域和 ID 只接受相同内容；不同内容报冲突。改变既有目标的命令须携带目标 ID 和预期控制版本（定向 Stop 例外，见 §1.1），流式文本不改变控制版本。先验证调用者权限，再返回去重结果。
2. 一个短事务完成：去重、检查版本、更新任务与队列、保存等待条件或待发操作、增加展示版本。提交成功才回复“已接管”。落盘失败保留草稿、不发 RPC。消息按 ID 原位更新，确认丢失可查询；同文不同 ID 不是重复。
3. 收到 Worker 事实、用户命令或到期计时器时，按稳定事件 ID 去重，在事务中重新判断条件。策略每次只产生一个下一步决定：执行 Turn、派生一批子任务、等待、切换上下文或结束。状态与该决定的待发记录同事务提交。终态、Promote、审批和重连都走这里，不分别回调启动。
4. 调度器领取已满足条件的操作，发出前复查 Run 代次、审批、预算和执行目标。网络、模型、进程、文件和 Git 操作不在事务内等待。外部结果按操作 ID 回填；迟到结果仍要结算已发生的副作用和释放资源，不能推进新计划。

同一命令可能产生多个操作；自动步骤用稳定的计划步骤 ID 去重。未确认前不得删除域内命令收据；删除正文后保留命令 ID、内容摘要与结算状态至该域退役。外部操作与授权窗口按 [Sheepcote 规格](sheepcote_turn_execution_v1.md) 回收，旧投递窗口关闭后只可查询，不可换窗口重投。Worker 持久保存操作 ID、参数摘要和结果，直至双方确认完成且旧代次不可再投递。收据被清理后拒绝过期请求，不把它当新操作。只要求决策提交一次、同一操作不重复启动，**不承诺任意外部工具恰好执行一次**。

### 3.2 最小持久约束

- 每个 Thread 的前景位置、每个 Run 的活动 Turn 位置只能各占一次；用事务条件更新或唯一约束保护，不依赖进程内“先读再写”。
- 用户命令按主体与命令 ID 唯一；自动步骤按 Run、计划代次与步骤 ID 唯一。每个等待批次至多一个后续决定；步骤的不同启动尝试分别留收据。
- 每个事件与其消费游标同事务提交。输出序号只在所属流内比较，控制版本只在所属对象内比较。重连从“快照版本 + 后续增量”恢复，缺口重新取快照。
- 调度代次使过期计划失效；Session 绑定代次防止旧执行影响新绑定；LoneWolf Epoch 描述上下文周期。三者不能混用，也不能用本机时间戳代替。

## 4. Worker 合约：从协议上消除停止后的竞争

下表为逻辑动作，非旧 RPC 名称；实际方法、字段、错误和线协议向量以 [Execution v1](sheepcote_turn_execution_v1.md) 为准。Worker 独占签发、续期和撤销控制权，运行时不能自增版本取得控制。以下操作共享经认证的 `domainId`、目标设备、Worker 存储实例 ID 和当前控制代次。Worker 首次初始化收据库时生成随机存储实例 ID，正常重启保持不变；收据库重建必须换 ID。执行绑定按完整范围及 Session ID 核对。先验证范围再去重或执行，拒绝旧实例的命令；运行时不能把历史请求自动改投新实例。

| 命令 / 事实 | 必须提供的保证 |
|---|---|
| `Start(operationId, sessionBinding, spec)` | 校验控制权、调用授权、Session 绑定和所需资源。去重、占用登记、分配真实 Turn ID 在启动 ACP 前持久确认。同一操作返回同一收据，不再发 Prompt |
| `Cancel(operationId, targetStartId)` | 即使还没有 Turn ID 也能定向取消。与 Start 在 Worker 串行裁决；Cancel 先到则写入禁止迟到启动的记录，Start 先到则只取消对应执行。禁止按“会话里现在活跃的那个”猜目标 |
| `GetOperation / InspectSession` | 返回操作收据、当前占用者、结果及原因、资源释放状态、待审批和事件范围。空闲快照不是锁；下一次 Start 仍须原子检查 |
| `TurnFinished` / `ExecutionReleased` | 前者报告完成、取消、替换、错误或中断及最后输出序号；后者确认该执行已退出、受管写入已停止、对应占用已解除。释放按执行 ID 比对，不能清掉新占用。同批传输也须保留两个可核实的事实 |
| `Watch(afterCursor)` | 支持重放、去重和缺口检测。控制事实与可截断的增量文本分开保存；缓冲被淘汰时读权威快照并标注历史缺失，不能重跑任务补历史 |

对于受管工具，在执行前记录具体调用 ID 和授权指纹，支持幂等键的外部服务传递同一键。对只能观测、不能拦截的后端工具，必须公开能力限制；要求硬只读、可靠停止或受控写入的任务不能靠 Prompt 自律，不能满足时拒绝启动。

不提供“取消当前 Session 并顺便启动下一条”的模糊 Steer RPC。立即调整由运行时持久登记替换意图，定向停止旧执行，再根据实际结果派发新 Turn。v1 不提供原生中途注入；补充输入在下一安全边界组装。Worker 不根据父 Session 遍历后代，运行时按生命周期所有权给出确切的取消目标。

### 4.1 A 停止、B 立即提交

1. UI 点击停止即恢复输入。运行时提交 Stop(A)：关闭 A 的派生入口、冻结待审批、使旧计划失效、记录需终止的执行及前景子任务。无需等 Worker 响应才接受 B。
2. B 携带所依赖的 Stop 命令 ID。即使跨连接乱序，也要先确认 Stop 已接管；依赖缺失时持久暂存并提示补交。若 Stop 返回已结束、冲突或拒绝，则 B 保留待用户确认，不自动改投，不能把 B 当作针对 A 的 Steer。可直接使用“停止并替换”。
3. 未领取的 A 直接撤回；准备中的 Session 若已发出打开请求则按操作 ID 核对并回收，不派发 Prompt。已可能发出的 Start 用操作 ID 取消。保留输出订阅与游标。取消受理并不证明释放；若 Stop 和自然完成竞争，不篡改已发生的结果。
4. 等到 A 的相关执行已结算、冲突资源已释放、没有阻塞性未知效果，且 B 仍获授权，才领取 B。沿用健康且上下文、权限边界、设备、Profile、工作目录和 MCP 绑定均匹配的 Session；若必须重建，明确提示上下文可恢复程度，不能偷偷改用其他机器或目录。
5. B 挂流失败只重挂。迟到的 A 的结束、通道关闭或审批结果只能补 A 的历史。用实际 Prompt 次数、Session ID 和写入进程退出时间验收，不以 RPC 成功作为证据。

### 4.2 失败边界

| 情况 | 处理 |
|---|---|
| 拒绝或限流，确认没有启动 | 区分资源不足、绑定冲突、权限和参数错误。资源不足待通知或按 `retryAfter` 有限退避；原操作已被最终拒绝时，才可为同一步骤生成新尝试 ID。目标冲突不抢占 |
| 已发出但响应丢失，或回执落盘失败 | 保持原操作 ID，查收据；结果未知时不重投 Prompt。新 Worker 没有旧记录不等于未启动，不得改 ID 重试 |
| Worker 在调用 ACP 或工具后、记录结果前崩溃 | 不重新驱动已进入调用窗口的操作。核对进程、文件、外部回执和检查点；无法判定则冻结冲突资源并列出待核对事实。用户可查看证据、确认已完成或明确授权新尝试，不能靠点击继续绕过仍存活的写入者 |
| 未知进程、目标离线、取消超期 | 进入有原因的等待，提供重新核对、撤回 B、查看影响范围。超时只触发核对或升级，不自动判定资源已释放。其他不冲突任务继续 |
| 持久化不可用 | 拒绝新工作，优先允许定向紧急停止并如实返回已确认范围。不得谎称意图已持久化；恢复后先对账，未核实前不自动续跑 |

取消必须覆盖进程启动、初始化、Session 新建/恢复、MCP、审批、Prompt、工具和清理。每阶段有截止时间，发 Prompt 前再次检查取消。先协作停止，宽限期后仅回收归属明确的执行进程树，隔离污染的池连接。取消等待中的 Future 不代表外部进程退出。对远程服务已接受的操作，不宣称可以撤销。

## 5. 资源与权限：Session 串行还不够

- **受管写入范围**：两个不同 Session 或两个不同 Thread 可能写同一目录。由目标机器的 Worker 按规范化工作树身份（非 Git 目录按实际写入根及重叠范围）实行单写入者。独立 worktree 可并行；影响共享 Git 元数据的操作按仓库另行互斥。能强制只读的受管侦察可并行；验收引用基线和结果版本，版本变化则重新核验。此规则只覆盖受管写入，外部编辑须检测冲突。
- **普通 ACP（legacy）**：`read_only` 不证明启动器有硬只读隔离。锁定的 Worker 将重叠目录及共享 Git 元数据的 worktree 视为冲突，父子 Session 也不例外。Turn 结束后，空闲热连接仍可持有工作区；仅同一 Session、相同范围和启动参数可直接复用。其他会话须等原占用确已释放，不为腾位强停后台任务。并行应使用已授权且写入范围和 Git 元数据均独立的目录。
- **持有边界**：默认整个写入 Turn 取得许可，覆盖其工具、测试、构建和受管后代进程，直到已证明退出或完成隔离。不能在工具调用之间释放。跨 Turn 先重新核对工作区版本；等待人或子任务前结束写入阶段。共享目录跨 Worker 不提供分布式锁；强互斥任务必须固定唯一执行端或使用独立副本，无法确保则拒绝写入。
- **避免死锁**：一次性尝试取得本次执行所需资源，失败不持有部分许可排队。父任务等待子任务时释放模型并发额度，不持有子任务所需的工作区写权。待审批的执行若仍持有外部进程，不虚报释放；审批和取消控制通道不争用模型额度。
- **公平与预算**：按根任务公平轮转，同一任务内再选就绪子任务，等待时间长的请求提升顺序。限制每用户、设备和任务的运行数、队列字节、附件、子任务深度与总数、模型费用、自动续跑及总时长。子任务和换底共享根预算，启动中的预留也计入。超限明确拒绝或暂停，不静默丢队首。
- **授权不是上下文**：提交时固定原文、附件内容引用和明确的目标约束；派发时重新核对实际设备、目录、信任、角色、模型与权限，并构造上下文。授权只可收紧，扩大范围须重新确认。工具审批绑定主体、Run、执行代次、调用 ID、具体参数和有效期；重复回答只结算一次。撤销或停止后，尚未获执行许可的旧调用不得开始，已在途的须追踪结果。
- **断网边界**：网络分区期间无法保证远端立即停止。Worker 对受控能力使用有截止时间的授权，过期不启动新副作用；恢复由当前所有者核对。不能仅凭授权超时就把同一写入资源转交新进程。

## 6. 三种业务策略，共用一个调度器

策略读取已提交的事实并提出下一步；只有调度器能提交和领取。普通对话可以一轮结束，也可等待工具或用户。按 [ADR-0001](../adr/0001-run-execution-modes.md)，`/swarm` 与 `/lonewolf` 为新 Run 选择执行策略，不切换 Bot。常驻 `@ewe` 路由到独立任务：缺省使用 Swarm，由 Coordinator 组织协作；Lonewolf 由单一执行者独立推进。派生按稳定调用 ID 只创建一次；独立任务在创建事务提交时获得自己的生命周期，启动失败须可见。路由者停止不会杀掉已经独立的任务。

### 6.1 Coordinator：父子并行与验收

```text
评估 → [等待用户决策] → 派发一批子任务 → 等待指定结果 → 验收 → 完成 / 明确返工
                                  ├─ Explorer A（只读）
                                  ├─ Explorer B（只读）
                                  └─ Developer（授权范围内写入）
```

1. **只读协调者与委派权限分开**。按 [角色策略](../../.agents/bots/coordinator.md)，协调者首次启动、追问、调整、验收、恢复都只能只读执行。能委派不等于本人能写。开发子任务只获得授权的目录、工具和预算，不能越过用户只读限制；叶子不能再派生。每次恢复重新签发本轮能力，禁用旧凭据。
2. **先注册等待，再让子任务可运行**。创建子 Run、明确前景或独立归属、保存等待集合和待发操作在同一事务完成。等待集合记录具体 Run、所需结果版本及成功条件，不扫描“全线程还有没有活跃子任务”。独立后台任务只有显式加入才阻塞验收。创建响应丢失按调用 ID 找回原有子任务，不再创建一个 Developer。
3. **等待不占执行槽**。默认让父 Turn 以结构化等待结果结束；父 Run 仍存活。子任务先完成也不会丢通知。即使只有一个模型槽也能推进。若提供同步等待接口，只等待同一份持久结果，不能在占着最后一个模型槽时阻塞；必要时返回等待句柄并让父 Turn 让出执行权。等待超时不取消子任务，也不代答其审批。
4. **只有一个验收入口**。每个等待批次使用唯一标识，子任务成功、失败、取消、Promote 和重连均在同一事务中更新条件。满足时最多创建一个验收步骤。失败不视为成功，父任务可要求返工、明确接受部分结果或等待用户；验收读取产物、差异和测试证据，不直接相信摘要。用户接管或停止使旧批次失效。
5. **决策和审批分开**。待决方案由业务策略登记结构化决策及版本，卡片只是展示。用户可通过卡片或明确关联的新答复确认。审批中心向多个窗口投影同一项；不能通过匹配聊天 Markdown、旧队列或子任务完成来获得写权限。

**等待批次的失败策略**：创建时冻结模式、必需成员、结果版本、截止时间与剩余返工额度。空集合直接进入下一步；重复 Run 和依赖环拒绝注册。

| 模式 | 解除条件与下一步 |
|---|---|
| AllSettled（默认） | 所有指定成员已结算或明确转独立，提交一次验收，逐项展示失败、取消和缺失，不自动判成功 |
| AllSucceeded | 所有必需结果成功才进入依赖步骤；任一必需项失败、取消或转独立则禁止该步骤，收齐其余结果后进入失败决策 |
| FailFast | 首个必需失败立刻关闭该批次后续派发；只取消该批次独占且受管的剩余前景执行，结算后进入失败决策，不取消共享或独立任务 |

到期只触发等待处置，不把运行中成员标为失败。父策略可继续等、申请用户决定或显式缩减依赖；未知写入仍阻塞冲突步骤。返工创建关联原结果的新子 Run 和新批次，继承根预算，默认每个交付项最多自动返工两次，耗尽后待人处理。Promote 保留原预算归属、已耗额度、工具上限和叶子限制，不自动授予新预算。迁移未答审批时作废旧展示版本，按原工具调用向新控制者重新展示，不能重复消费。

| 并发操作 | 裁决 |
|---|---|
| 停止 Coordinator 与派生竞争 | 同一归属事务排序。停止先提交则拒绝派生；前景子任务先创建则纳入取消集合，已独立后台只保留可见性 |
| 单独取消子任务 | 只取消指定 Run 及其受管后代，通知等待者一次；不停止兄弟或父任务。后端内生子任务不支持定向控制时明确提示，不能扩大取消范围 |
| Promote 与停止竞争 | 仅对有独立执行边界的任务开放。事务比较所有权版本，原子迁移控制、审批与展示，旧等待收到“已转独立”而非成功。停止先取得所有权则拒绝 Promote；已独立则不得再被旧父取消。Worker 不另存一棵会自动级联的父子树 |

### 6.2 LoneWolf：跨回合交接与换底

```text
Working → 达到阈值 → 收尾并写检查点 → 校验并提交 → 切换 Session → 恢复工作
                          └─ 缺失 / 停滞 / 待决策 / 达预算 → 暂停
```

- **换底只是同一 Run 的上下文更新**。按上下文、步数、手动请求或模型限制提前预留交接空间。优先在安全边界写交接，不伪装成用户 Steer。若必须中断，内部取消只终止当前执行，不终止任务；用户 Stop 始终覆盖未发出的交接与续跑。工作、写交接、恢复均禁止派生子任务。
- **检查点先于切换**。按 Run 和 Epoch 唯一提交目标、约束、事实依据、已完成事项、未决副作用、下一步、工作区版本与交接正文。交接文件是可读产物，存在文件不等于提交成功。生成失败时保留可核实的应急摘要并暂停，不编造进度。已完成则归档，不浪费一次新 Session。
- **先准备，再切换，最后回收**。旧执行退出后，在不发 Prompt 的前提下准备新 Session；核验设备、工作区、MCP 和授权。比较 Run 代次、旧绑定及 Epoch，在一个本地事务中切换绑定、增加 Epoch、登记唯一恢复步骤，再回收旧 Session。新建失败不丢旧检查点；切换前崩溃核对暂存 Session，切换后崩溃只核对已登记的恢复步骤。停止时清理多余资源，不自动启动新轮。
- **新输入不得落入旧上下文**。换底期间新任务留在 Thread 队列，补充指令留在当前 Run，恢复时带入。调整方向先使旧计划失效，再基于最后可信检查点重新决策。检查点消费绑定恢复步骤，不能在入队、Busy 或响应未知时提前清除。手动继续和自动恢复竞争同一版本；等待用户、停滞、应急降级或达到上限后，旧 Pending 不能解除暂停。自动恢复不重置累计预算。

**交接触发与异常路径**：

1. 每次模型调用前及工具结果返回后，用实际模型可用窗口减去已占上下文（含系统提示，避免重复扣除）、预计工具回包、交接输出预留和安全余量。剩余不足下一步，或达到步数/手动触发点即开始收尾。未知窗口或用量不可靠时采用保守配置，无法保证写入空间则生成应急摘要并暂停。达到根预算、连续交接上限或连续两个周期无可核实进展时暂停，不因换底清零。
2. 后端不允许两个 Session 并存时，必须先提交并回读检查点，确认旧执行已释放，登记“需先关闭”路径后关闭旧 Session，再按唯一操作 ID 开新 Session。失败保留检查点，未知结果先查收据，不循环重建。
3. 恢复消费证据按 `Prepared → Bound → Accepted → Applied` 记录：已准备正文、绑定唯一步骤、Worker 已接管、后端已确认接收对应输入。只有最后一项是输入送达证据，并不证明模型理解内容。无确认能力时保留 Accepted 和交接单，按实际执行结果验收，不补发、不以缺少 Applied 阻塞已核实完成的任务。

## 7. 恢复、运维与用户处置

**重启恢复顺序**：取得写入权 → 加载未结算命令、等待和资源占用 → 逐设备核对控制代次、执行收据、Session 与审批 → 补齐控制事件 → 重新计算允许派发的步骤。核对范围仅限受影响的任务和资源，不因一台机器离线阻塞全局。完整分页、身份和查询范围都成立才可使用“未找到”作为证据；不能据此证明曾经没有外部效果。

| 中断位置 | 恢复依据 |
|---|---|
| 客户端未收到接管响应 | 同一命令 ID 查询。未接管前保留本地草稿与附件，不与其他窗口重复消费 |
| 已登记步骤，未发出 | 重验资格、目标与预算；已停止或已替代则作废 |
| 已可能发出，未拿到 Turn ID | 按启动操作 ID 定向查询或取消，禁止用相同文本、最近的 Turn 或空闲状态推断 |
| 已接受，输出中断 | 核对执行身份后按该流游标续接。订阅可重复，执行不可重复；旧快照按版本丢弃 |
| 已有结果，缺少释放事实 | 核对执行和残余进程；只等冲突资源，不重新运行已完成步骤 |
| 副作用结果未知 | 展示最后可信步骤、可能受影响的文件或服务、可验证证据及确认操作。确认本身也带版本并留审计记录 |

**等待有出口**：审批和决策可长期等人；每次网络操作、资源等待和自动恢复都有持久截止时间、重试次数及升级动作。优先事件通知，缺失时有限查询并退避。达到预算转为明确的人工处置状态，不无限轮询。资源通知与定时器重复到达也只触发一次领取。

**可观测性**：用 Thread、Run、步骤、操作、Turn、绑定代次关联记录。分别统计命令接管、队列等待、取消受理到进程退出、退出到下一轮开始、阻塞原因、重复拦截、过期事件、孤儿资源和恢复耗时。区分模型耗时与调度开销。日志不含 Prompt、附件正文、完整命令行和凭据；恢复所需正文按数据域权限保存，限制保留期并支持清理。诊断时间线可以解释“B 为什么还没开始”。

### 7.1 清理、部分丢失与开发环境重置

开发模式的 `target/ewe-dev/data`、`state` 可分别消失，浏览器、独立 Worker、共享缓存及工作树 `.ewe/handoffs/` 可能仍在。**重启、重置、恢复备份是三件事**；数据域与 Worker 存储身份核对先于续流、派发和垃圾回收。

| 情况 | 处理 |
|---|---|
| 正常重启，权威库完好 | 沿用域和对象 ID，重新取得控制权后按 §7 对账；仅清缓存不换域 |
| 只清 `state`，权威库仍在 | 保留域和任务身份。重建可派生投影，重新申请授权；缺失的附件、信任或交接正文阻塞相关步骤，不用同名文件替代 |
| 清空 `data` 或整个开发目录后重新初始化 | 新域、新入口、新对象。旧 Worker 会话、旧审批、旧草稿和工作区交接单不自动挂载、取消、删除或续跑。没有其他副本的队列和历史无法恢复；相同路径不证明同一所有者 |
| 数据库读失败、损坏或从旧快照回滚 | 读失败不是空库，禁止覆盖初始化。显式恢复或克隆默认只导入历史到新域，不恢复执行权。原地恢复必须先排除并存写入者、核对外部收据和未决副作用；无法核实则只读 |
| 运行中目录被删或替换 | 发现存储身份变化、写入权丢失或提交失败后冻结派发，不原地重建后继续。新进程不能仅凭新目录的文件锁断定旧进程已退出；经 Worker 核实旧执行与写入资源后再开放冲突操作 |

重置不等于停机。正常重置先停止接管、核对在途任务并释放控制权；意外清理时保留隔离的旧资源，另经授权核对和处置。**工作区互斥不按 `domainId` 分区**：新旧域写同一工作树仍需竞争同一许可。Worker 收据或进程清单也丢失时，先排查遗留执行，无法证明释放就暂停写入。垃圾回收仅处理已核实归属、无引用且满足保留策略的对象，禁止凭新库为空批量删除旧域归档。

**复制与回滚限制**：数据库副本连同 UUID 一起被复制，不能用 UUID 证明新旧。显式克隆、迁移和恢复均先进入只读核对；迁移须先冻结源端、交还各设备控制权、核对未决操作，再允许目标端接管。遇同域活跃控制者拒绝双写。仅恢复一端时对照另一端的收据与代次；若两端同时回滚或副本完全隔离，仅凭两份库无法检测全部回滚、也无法证明外部操作未发生。首版不支持直接复制库继续执行；已知或疑似回滚必须独立核实现场，不能自动重放。

### 7.2 运行时、升级与存储故障

| 事件 | 行为 |
|---|---|
| 首个客户端或任务到达 | 按需启动数据域运行时，取得本地写入权与设备控制权后再推进。默认不随登录空启动 |
| 关闭最后一个 UI / 退出客户端 | 不停止任务。存在在途执行、待审批、等待条件、未结算收据或定时器则保持服务；无客户端且无待处理工作 5 分钟后可交权退出 |
| 停止服务 / 升级 Runtime | 先停新接管并排空发件箱中的在途确认，保存游标与等待，未发项保留；交接控制后新版本先对账。升级失败只允许兼容数据版本的旧进程接管，否则只读，禁止新旧并写 |
| 升级 Worker | 冻结目标设备派发，等待执行释放或显式停止并核对；重启后核对存储实例、能力与收据，再开放设备。其他设备仍可用 |
| 磁盘满、事务失败或目录替换 | 进入受限态，冻结全部新执行、自动验收和换底。紧急停止绕过失效的本地写入流程，仍须认证并定向到已知 Start；Worker 持久记录取消来源。任一端无法记录时如实标记未证实，不承诺重启能恢复意图 |

每次启动先核对未结算计划与 Worker 停止事实；发现紧急停止则使对应 Run 的旧计划失效。非干净关停后若停止意图可能丢失且无外部证据，相关自动链必须由用户再次确认。仅恢复可写或重启成功不能解除限制。

### 7.3 性能与长稳验收目标

首轮按本机、健康存储、无资源竞争、预热后至少 1,000 轮测量，记录硬件、模型、Profile 和样本分布。点击停止到输入可用 P95 ≤ 100 ms；本地提交到持久回执 P95 ≤ 150 ms；收到释放事实到发出下一条合格 Start P95 ≤ 200 ms。取消传输、ACP 清理、模型首字分段记录，不混入调度时间。输出合批投影，不逐 Token 同步写盘。真实环境连续运行至少 24 小时，跟踪队列、进程、句柄与收据增长。重发已执行 Prompt、越权推进和受管并发写入均为零容忍；延迟目标需实测，不能作为安全超时。

## 8. 实施顺序与取舍

**当前实现边界**：以下是库和测试已接通的路径，不是生产功能清单。[宿主](../../src/bootstrap.rs) 仍初始化 `AgentManager`，[发送与取消](../../crates/ewe-core/src/agent/module.rs) 仍调用 `agent.turn_*`，[工作台](../../defaults/extensions/conversation/store.ts) 仍维护 `queuedByConv`。旧链路中的 Hosted、Promote 和 [LoneWolf 自动交接](../../crates/ewe-core/src/agent/streams.rs) 不计作新调度器的策略实现。

- [Core](../../crates/ewe-core/src/turn_scheduler/mod.rs) 事务接管前景队列，持久记录 Open、Start、定向 Cancel、工具答复、输出游标、资源退避、Close、ACK 和核对进度。`TurnScheduler::open` 为 v2–v13 提供事务迁移到 v14 的路径，按需补齐 [预算](../../crates/ewe-core/src/turn_scheduler/budget.sql)、[效果复核](../../crates/ewe-core/src/turn_scheduler/review.sql)、[队列阻塞](../../crates/ewe-core/src/turn_scheduler/queue.sql)、[交接](../../crates/ewe-core/src/turn_scheduler/handoff.sql) 与 [输出恢复](../../crates/ewe-core/src/turn_scheduler/output_recovery.sql) 结构。旧 Session 缺少 `policy` 时仍为只读、无会话 MCP，不增设 token 或时间上限，不改变原命令摘要。
- **队列与重试（v13）**：`Submit.afterStop` 允许 B 先于 Stop 到达；`StopAndReplace` 可原子停止并入队。`Withdraw / ResumeQueue / Recheck / ConfirmQueued / RetryOpen` 比较 `queueRevision`。Held 恢复到新批次尾部，撤回不满足依赖。`Run.queueBlock` 为 `stop_missing` 时不能跳过；原提交人可对 `stop_not_accepted` 确认后重新排到队尾，或对 `predecessor_unsuccessful` 显式解除该前置条件。`RetryOpen` 只允许替换已明确拒绝的 Open，不适用于结果未知或实际绑定不符。
- **P1-1：Run 与 Turn 解耦**。`Submit` 仍创建新 Run。策略在当前 Turn 已接受、尚未结束或释放时，可提交 `PlanNextTurn { threadId, runId, afterTurnId, prompt }`。以实际 Turn ID 为本次计划的预期版本，每轮至多接管一个后续步骤。计划不会中断本轮，也不改变普通队列位置；没有计划时按原单轮语义结算，终态不可追加。
- [派发与结算](../../crates/ewe-core/src/turn_scheduler/execution.rs)：有后续计划的 Run 保持前景位。前一轮 `completed`、副作用明确且已释放后，仍须重验授权才能领取下一轮。领取时原子消费计划并登记独立 Start；失败或 Stop 清除未领取计划。Stop 只取消当前未结算的 Start，两轮间停止不向上一轮发 Cancel。
- `Run.turns` 按领取顺序记录每次 Start 的输入、真实 Turn ID、定向取消、结果、副作用和释放证据。`settled` 表示该次尝试已在本地结算，不等于 Worker 可以收到 ACK；未获接受的 Start 不虚构 Turn ID 或释放证据。Run 顶层的执行字段仅投影最近一次领取，`nextAfterTurnId / nextPrompt` 标识尚未领取的计划。
- **P1-2：Run 状态机与控制版本**。`running / waiting / pausing / paused` 记录执行、审批等待和暂停边界；同步到非空待审快照时 Run 投影为 `waiting`，暂停先进入 `pausing`，当前 Turn 结算或两轮间安全边界确认后才进入 `paused`。`Pause / Resume` 必须携带同一 Run 的 `controlRevision`；版本过期返回 `run_changed`，暂停期间只允许拒绝待审工具，终态不能被 `Resume` 复活。`Receipt.controlRevision` 与 `Snapshot.runs[].controlRevision` 均来自数据库控制版本，状态、停止意图、后续计划和等待条件的变化由触发器自增。
- **P1 输入（v9）**：[命令](../../crates/ewe-core/src/turn_scheduler/commands.rs) `Continue` 只关联同 Thread 的终态 Run，另建排队 Run 并保留 `continuesFrom`。`Supplement` 和 `Steer` 要求目标处于 `running / waiting` 且 `controlRevision` 匹配。补充按接管顺序组装到下一步；资源重试只迁移该次被拒 Start 的输入，不夹带等待中新到的补充。`supplements[].startId` 是领取关联，不代表后端已确认；终态仍未领取或已证明未启动的补充标记 `returned`，不自行另发。
- `Steer` 限已接受、未结束、未取消的 Turn。它覆盖后续计划，撤销待审，向该 Start 发 `reason=superseded` 的 Cancel。原 Turn 自然完成或被替代/取消后，仍须证实释放、效果明确并重验授权，才能在同一 Run 派发替换输入。Stop 优先清除计划，不重发已经领取的 Cancel；保留实际 Turn 结果。暂不覆盖子任务树和跨 Session 调整。
- **P1 准入与公平（v11）**：[准入](../../crates/ewe-core/src/turn_scheduler/admission.rs) 暂以一个前景 Run 为根，每领取一个 Start 消耗一次预算，最多 256 次，包含 Busy、未确认和资源重试；快照显示 `startsRemaining`。未结算的 Start 预占槽位，同域上限 8、同一提交主体上限 4（旧数据共用匿名桶，非权限依据）。未声明 `parallel_sessions` 的 Worker 收紧为 1 槽。结果已到但释放或效果不明时不归还槽位。按首次入队、Start 领取和前景核对的持久票序跨 Thread 轮转，优先定向 Cancel；Open 不把排头移到所有未开 Session 之后。审批答复核对和清理各留独立并发额度。
- **单 Run 预算（v12）**：[SessionPolicy](../../crates/ewe-core/src/turn_scheduler/mod.rs) 可设正数 `maxRunTokens / maxRunMs`。首次领取 Start 时建立余额和绝对截止时间，等待、暂停和重启不重置。按 Start 保存 Worker 的终态累计用量，输入与输出相加只扣一次，冲突样本拒绝，context 仅展示。余额耗尽或开启 token 限额却缺少用量时，阻止同 Run 的下一轮。到期不再放行新步骤或新 Allow，正在执行的 Turn 等到安全边界，有后续计划则暂停。Resume 和领取都检查时限，不等定时扫描。`budgetBlock` 不可用 Resume 清除；可 Stop。不是单次调用硬上限、计费或跨 Run 共享额度。
- **输入容量（v11）**：每份组装后的 Prompt 至多 256 KiB UTF-8，计入补充和分隔符；等待问题也限 256 KiB。域内待处理负载上限 8 MiB、1,024 项，计入未终结 Run、后续计划和未组装补充，保留在途和待重试的输入，问题计字节。不是整个历史库大小。超限的 `Steer / StopAndReplace` 同事务撤销计划、取消和队列变化，保留可重查的拒绝收据。容量不足不丢队首，也不阻塞 Stop。
- **决策与事件等待（v11）**：[PlanWait](../../crates/ewe-core/src/turn_scheduler/waits.rs) 给当前 Turn 的唯一后续计划附问题和可选事件 ID、绝对截止时间。宿主核实的同域、Thread、Run、Turn 和事件才可满足条件；早到不代替工具答复、释放或 Resume，超时转人工。前轮安全结算后，`AnswerDecision` 按 Run 控制版本确认、修改或拒绝；同版本竞争只接管一次；用户选择拒绝时，停止自动计划并将旧队列置为 Held。答复和重查该提交均须由宿主鉴权，派发时另验实际授权。Stop、Steer 使旧事件失效，脏重启保留暂停，等待超时不自行启动。
- **v6 状态迁移与不变量**。迁移为每个 Run 保存 `foreground` 与等待起点，并建立每个 Thread 至多一个前景 Run 的唯一索引；数据库触发器拒绝非法状态转换、未结算 Turn 越过暂停/终态边界和不合法的 `stopping` 组合，同时保留 Settling 的前景占用。迁移后执行外键检查；已有运行中且存在活跃审批的 Run 回填为 `waiting`。
- **LoneWolf 换底（v13）**：[PlanHandoff](../../crates/ewe-core/src/turn_scheduler/handoff.rs) 接收策略提供的摘要、正文和工作区版本，校验当前 Turn 与 Epoch，按 Run / Epoch 保存检查点和后续计划。现仅支持[先关后开](../../crates/ewe-core/src/turn_scheduler/sessions.rs)：前轮安全结算后关闭旧 Session，绑定新 Session 时递增 Epoch；恢复沿用前景位和同一 Run 的预算。`checkpoints[].stage` 从 Prepared、Bound 到 Accepted，仅 `input_ack=true` 记 Applied。连续三个检查点的工作区版本相同或超过默认自动交接上限时请求暂停；版本相同只是停滞判断的依据之一，不是对工作区的独立核验。
- [AgentRuntime](../../crates/ewe-bridges/src/sheepcote/exec_v1/runtime.rs) 是供宿主持有的库接口。用 `Sheepcote::acquire_local_execution` 获取本机控制权，再把同一 `TurnScheduler`、控制权和当前授权查询传给 `AgentRuntime::spawn`。限一个本机 Worker / Profile，默认硬只读。自动续租、按命令与收据推进；RPC 等待不阻塞接管，Stop 可越过未返回的 Start。重启先按原操作 ID 核对已领取项，派发新工作前重验授权。控制失效后停止驱动，需重新取得控制权并启动。
- **受管写入与会话 MCP（v12）**：显式选择 `Workspace` 需要 Worker 的 `workspace_exclusion`，拒绝 Full。由 `spawn_with_mcp` 从可信宿主内存解析会话配置。调度库只保存名称及非秘密上下文指纹，不保存 MCP 命令、环境或凭据。Open 和新 Start 前逐项比较当前授权、能力及 MCP 名称顺序，变更时阻塞，不降级。指纹必须覆盖有效工具与权限；同名配置变更、旧凭据失效及可信启动器由宿主负责。已有操作仍可核对或定向停止。
- [工具审批](../../crates/ewe-core/src/turn_scheduler/permissions.rs)：查询到 `waiting_permission` 后以 `inspect_session` 核对绑定、实际访问级别和执行身份，再投影 `Snapshot.permissions`。`AnswerPermission` 指定 Thread、卡片的 `key`（Run、Start、Turn、控制代次、许可 ID 和版本）及 `allow / deny`。宿主鉴权；授权查询在接管和派发时都接收答复主体，不从命令正文取主体。多窗口首答生效，命令 `accepted` 仅表示已接管，不表示 Worker 已批准。答复触发新一轮 Start 核对，须重新看到同版本、同摘要、同有效期的待审项才可领取。审批不扩大原访问范围，不代替方案决策。
- Stop、过期或控制者更换使未领取的答复失效。已领取的答复先标记 `unconfirmed`，丢回执只查原操作，核对预算与前景 Start 独立；即使 Run 已结束也能补记原答复，不能据此推断工具执行或释放。`permission_reply` 与 Stop 在途相遇时，最终执行许可仍由 Worker 裁决。
- [核对](../../crates/ewe-core/src/turn_scheduler/recovery.rs) 从 250 ms 退避至 10 s，最多 120 次或 15 分钟，次数和截止时间跨重启保留。`operation_changed` 仍可用于额外提示，`subscribe` 只通知本地快照版本变化。前景核对耗尽显示 `recheck_required`，工具答复耗尽见该项 `recheck.nextMs = null`。明确重新核对不重发原操作。
- **未确认 Start（v12）**：续租换窗口不使旧窗口失效。以收到授权时刻加窗口时长为保守上界，或确认旧控制代次已被替代。此后查询原 Start 返回 `not_found / unknown`、尚未绑定 Turn 且无 Cancel 时，只登记一次针对它的 `timeout` Cancel。须有匹配的禁止或明确未启动裁决才能以未启动失败收尾；已接受则保留真实结果并另核释放。`inspect_session` 未找到不是 Start 缺失，不重投 Prompt。
- **效果复核（v12）**：仅终态、已释放且 `effects=unknown` 的 Start 可复核。首次满足条件时更新 Run 控制版本并显示 `effects_unknown`。宿主按认证主体和当前上下文授权 `ReviewAndStop`（包括重复提交），核对 Thread、Run、Start 和 `controlRevision`。复核结论与证据、主体、命令 ID、时间保存在 `effectReview`；清除计划并停止 Run，旧依赖置 Held，不重新冻结既有 Stop 后的新批次。Worker 事实仍为 unknown，原 Start 和关联紧急 Cancel 都不 ACK，不自动续跑。未证实释放不能靠人工复核解锁。
- **SC5：订阅与恢复**。[Runtime](../../crates/ewe-bridges/src/sheepcote/exec_v1/runtime/feed.rs) 在取得控制权的连接上自动 [订阅 Watch](../../crates/ewe-bridges/src/sheepcote/exec_v1/control/watch.rs)。v7 按域库、Worker 存储 ID、所有者保存游标，与匹配操作的提前核对提示同事务提交，不重置预算。首次订阅或游标缺口先读完整的固定分页快照，再从快照游标续流；重复和旧游标忽略，普通断流和重启从已提交游标恢复。握手期间不派发新 Prompt，定向 Cancel 仍可发送。握手回执不明或失去控制时停止驱动。
- 普通清单项和控制事件只加速 `get_operation`，不结算、不推断释放。快照遗漏的本地未决 Start 也要核对。重启或补快照后，对仍在执行且未取消的 Start 额外 `inspect_session` 校验绑定与授权上下文；失败保留检查要求，按原预算重试。
- **D10 紧急 Stop**：[运行时](../../crates/ewe-bridges/src/sheepcote/exec_v1/runtime.rs) 仅在本地写端已冻结、原库仍可读时提供 `emergency_stop`。宿主先授权精确 Run，运行时按主体重新核对执行上下文，匹配域、Thread、前景 Run、当前 Start 或仍关联待发计划的上一 Turn，沿原连接、租约、窗口和绑定发 `reason=emergency`。等待驱动退出与 Cancel RPC 分别限 5 秒；失败不续租、不报接管，显式关闭可交还仍有效的授权。Worker 匹配回执仅证明请求的处置，不证明本地持久化或执行退出。
- **D10 重启（v10）**：[恢复事务](../../crates/ewe-core/src/turn_scheduler/recovery.rs) 在首次启动时固定单 Worker 存储与认证 Owner，派发前写入运行标记，正常排空并交权后才清除。若上次未干净退出，先暂停旧自动计划、将可派发旧队列置为 Held，继续核对在途项；没有停止证据不自动续跑，须显式 `Resume / ResumeQueue`。重启即使已有游标也先读完整清单，以免漏掉不发新事件的 `already_finished`。匹配的紧急收据使旧计划失效，历史 Start 不影响新 Turn；保留已提交游标续流，快照倒退时拒绝派发。真实结果、资源释放与副作用仍单独核实，`effects=unknown` 即使已释放也不自动放行。
- **回滚迹象与紧急收据（v11）**：Unix 首次创建或升级时固定库文件的设备号和 inode；复制到新文件不能作为原权威库打开。`AgentRuntime` 首次记录 Worker 控制代次，此后重新取得控制须恰好加一（续租不增加）；回退、重复或跳号均拒绝自动接管，即使是上次获权后尚未记账便崩溃，也须人工核实。完整快照中的普通操作必须能关联同一 Worker 的本地投递。仅可例外导入带 `reason=emergency` 且目标 Start 已知的 Cancel，按原操作 ID、目标和处置去重。冲突或未知操作使整个导入和游标更新回滚，驱动停止，不发新 Start 或 ACK。重复清单不重发取消；[清理](../../crates/ewe-core/src/turn_scheduler/maintenance.rs) 要等目标 Start 已证实未启动，或 Worker 已结束、释放、效果明确且末输出已消费，才可领取一次紧急 Cancel 的 ACK，丢回执只核对原 ACK。
- **普通会话占用**：[Bridge](../../crates/ewe-bridges/src/sheepcote/client.rs) 将工作区占用（`workspace_busy`）与会话或容量不足（`busy`）分开。聊天返回未投递提示，`retryAfterMs` 仅在可重试且为正数时给出等待建议。Thread / Subagent 直接向调用方报告占用，不让父任务持有资源等待子任务，不自动重发或关闭原会话。
- **受管 Start 的资源拒绝**：只有原 Start ID 对应的持久 `not_started` 拒绝且原因为 `session_busy / workspace_busy / capacity`，才允许同一步骤用新 Start ID 重试。仅采纳可重试 RPC 的正数 `data.retry_after_ms`，否则依次退避 500、1,000、2,000 ms。三次重试耗尽后 `waitingFor.retryMs = null`，可 Stop 或按队列版本撤回。丢回执先查原操作；未知、未找到、拒绝访问、已阻止和 Cancel 回执都不触发重发。
- **输出与清理**：[输出回放](../../crates/ewe-bridges/src/sheepcote/exec_v1/runtime/output.rs) 按 Start 合批持久化根助手文本、游标和截断标记。断流、无效序号、超出末游标或已知有待回放数据却持续无响应时，只重挂该流。连续无进展按 250、500、1,000、2,000、4,000 ms 退避，耗尽后显示 `output.blocked`，以该 Start ID 执行 `Recheck`。已结算的执行不因回放未完占用前景，但结算不等于已消费输出。Stop 与 Open 交错产生的未使用绑定须先确认关闭。
- **中断尾部（v14）**：`interrupted` 收据的 `last_seq` 先记为 [恢复水位](../../crates/ewe-core/src/turn_scheduler/output.rs) `recovery_seq`，不直接写 `final_seq`。本地落后则先回放；游标相等（含零）也须在收据之后重新 `output_attach`，只有返回相同水位且 `truncated=false` 才确认末序号。水位低于本地游标或等水位仍截断时，保留文本和游标，标记截断、阻塞，`final_seq` 留空。正常终态仍拒绝回退，重复收据的水位不得冲突。
- **缺口与 ACK**：输出挂载 RPC 或流关闭报告 `cursor_gap` 时标记截断，只提前已有、未耗尽的原 `start_id` 核对；不重置预算，不推断释放，不补发 Prompt。对已有输出的执行，Start 和关联紧急 Cancel 的新 [ACK](../../crates/ewe-core/src/turn_scheduler/maintenance.rs) 都要求 `cursor = final_seq`，不能用恢复水位替代。迁移时把仍需核实的旧中断末序号改作恢复水位；已领取的 ACK 只查不重发，也不放行另一份。释放、效果确认及人工复核限制不变。

### 8.1 版本配对与本轮证据

ewe 基线 `6d447deaa71c1b6844c15f2da1dbd3ebe9e6ae77+dirty`。[锁文件](../../Cargo.lock) 与 `cargo tree --offline --locked -p ewe-bridges --depth 1` 中的 Sheepcote core、proto、runtime、supervisor、transport 均为 0.2.4 / [`beaa1ec82dc3b528295a932540d1b405e0c53d44`](https://github.com/maojiaxing/sheepcote/tree/beaa1ec82dc3b528295a932540d1b405e0c53d44)。相对升级前工作树，锁文件只替换这五处 Git 修订。[共享向量 V01–V08](turn_execution_v1_cases.json) 与该提交的 proto 夹具逐字节相同。参见 [SC0–SC7 交付边界](https://github.com/maojiaxing/sheepcote/blob/beaa1ec82dc3b528295a932540d1b405e0c53d44/docs/designs/turn_execution_v1_tasks.md)。

**v14 本轮复核（Linux / aarch64，Sheepcote `beaa1ec`）**

构建使用 `CARGO_TARGET_DIR=$PWD/target/turn-tests CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`。库测试通过 Cargo runner 隔离 HOME、XDG 和临时目录；[联调](../../tests/turn_execution.rs)逐例清空子进程环境，使用私有配置、工作区、状态和运行目录，启动本次构建的 Embedded Worker 与 [Python ACP v2 / stdio MCP 夹具](../../tests/lib/managed_acp.py)。

| 命令 | 结果 |
|---|---|
| `RUST_TEST_THREADS=2 cargo test --offline --locked -p ewe-core -p ewe-bridges --lib` | Core 173 通过（调度 68），Bridge 49 通过（exec_v1 38），无忽略 |
| `cargo test --offline --locked --no-default-features --features web --test turn_execution -- --test-threads=1` | 11 通过，4 项 ENOSPC 按默认忽略 |
| `cargo test --offline --locked --no-default-features --features web --test turn_execution -- --test-threads=1 --ignored enospc::` | 另跑 4 项全部通过；定向注入 SQLite WAL / redb 写错误，未填盘 |

- **普通会话互斥**：三个并发槽下，同目录只读父会话运行时，子会话和同级会话都收到 `workspace_busy`（建议等待 500 ms）；父会话热空闲时同级仍被拒。独立目录可并发，父会话复用原生 Session 和进程组，关闭后同级才进入。实际 Prompt 依次为 `A → independent → reuse → released`，最终核验各进程组退出。聊天未投递、Thread 令牌和 Subagent 不等待由库测试覆盖。
- **崩溃输出**：输入确认、MCP 写入后，仅让夹具启动的首代 Worker 崩溃。两例重启后，在恢复水位挂载均返回 `truncated=true`；有实时尾部的一例按原游标挂载，断言错误详情为 `cursor_gap / unknown`，保留 `out-A` 和原游标。两例均复用原命令收据及 Run / Start / Turn ID，`final_seq` 为空；已释放但效果未知，Start 仍未结算，B 为 Held、无 Start。每例仅一次 A Prompt、一次 MCP 调用和一次写入。
- **补充证据**：[Core](../../crates/ewe-core/src/turn_scheduler/tests.rs) 覆盖零水位、等游标截断与未截断、回退、双 ACK 和模拟 v13 混合领取状态；[Bridge 帧测试](../../crates/ewe-bridges/src/sheepcote/exec_v1/control/tests/output.rs) 用假 Worker 验证挂载与 Close 两种缺口，查询只指向原 Start，未重复启动。升级前 `894d275` 的真实 Worker 对照中，同目录只读子会话被接纳，两条崩溃用例在恢复水位均返回 `truncated=false`，三项均未通过新断言。
- **边界**：未做真实 Pi / 模型、手动 UI、硬只读沙箱、原生 Windows、Cloud、Supervisor 或长稳验收。共享 Git 元数据的互斥依据锁定版本的实现，实测目录对照为同目录与独立非 Git 目录。Web 构建有 `src/orchestrator_mcp.rs` 两处既有 `dead_code` 警告。

**历史：v13 工作树复核（Linux / aarch64，Sheepcote `894d275386851e3c1ee7f74c731cf3cc5813a19f`，不计入本轮）**

- **库测试**：`CARGO_TARGET_DIR=$PWD/target/turn-tests CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --offline --locked -p ewe-core -p ewe-bridges --lib -- turn_scheduler:: exec_v1::`。Core 调度 **65 通过**，Bridge exec_v1 **37 通过**。其中 [队列](../../crates/ewe-core/src/turn_scheduler/tests/queue.rs) 2 例覆盖依赖确认、版本与主体、Open 重试；[交接](../../crates/ewe-core/src/turn_scheduler/tests/handoff.rs) 3 例覆盖重开库后的绑定与输入确认、换底中 Stop 与孤儿清理登记、连续同版本暂停。均为 Core 夹具，不是完整策略联调。
- **[前景提交点恢复](../../crates/ewe-core/src/turn_scheduler/tests/crash.rs) 通过**：沿用以上构建变量，`cargo test --offline --locked -p ewe-core --lib -- turn_scheduler::tests::crash::restart_at_each_foreground_commit --exact`，10 个业务提交点各在提交前、后退出一次。原 `unexpected replay at 9` 中，`[9,true]` 与 `[10,false]` 的 Cancel `delivery` 分别非空、为空，两者都只有一条 Start。夹具现在直接用已绑定 Session 领取 Cancel，绕开 `session_step` 的空换底写探测，不平移计数。重启后未领取的 Cancel 只向 A 投递一次，已领取的只查原收据，不重发 Start。这是落库状态对照，未跟踪 SQLite 内部，也未调用 ACP。
- **[本机受管生命周期](../../tests/turn_execution.rs) 串行、三线程各 8 通过、4 忽略**（忽略项见下方 R02 / D10 专项）：沿用以上构建变量，执行 `cargo test --offline --locked --no-default-features --features web --test turn_execution -- --test-threads=1`，再改用 `--test-threads=3`。各例在清空环境的子进程使用私有 HOME、配置、状态、工作区和运行目录，显式屏蔽系统代理预设。真实 Embedded Worker + [Python ACP v2 / stdio MCP 夹具](../../tests/lib/managed_acp.py)（需 `/usr/bin/python3`），不代表真实 Pi、只读沙箱或独立写审计。有续发时，B 在 `session/resume` 检查 A 进程组已退出；每例最终清理 Worker 前检查最后一个进程组已退出。
  - **延迟输入确认与释放窗口**：夹具在 idle 后才回复 Prompt。A 已输出但尚未确认时 Stop；用同一命令 ID 两次提交 `afterStop` B 得到同一收据。A 收到 SIGTERM 后在私有 Unix 套接字等待：此时已有 `cancelled` 终态，但 A 仍为 Settling、未释放、未结算，B 为 Queued 且无 Start。允许 A 退出后，B 复用原生 Session 并完成。A、B 各一次 Prompt，最终均确认输入、释放并结算，效果为 `confirmed`。
  - **跨域工作区互斥**：两个并发槽，另一域对同目录的 Start 落为 `workspace_busy`，无 Turn ID。A、B 各一次 Prompt，stdio MCP 探针分别在对应 ACP 进程组内写一次。B 用量 11 + 3，余额 100 → 86，context 31 / 4096。
  - **冻结写端**：A 已计划 A2、B 已排队时移走调度库目录。普通 Stop 失败且无本地收据；紧急 Cancel 返回 `Requested` 时本地仍未确认释放。恢复原目录、重开原库并重新获权后，同域同 Run / Start / Turn 的 A 已取消、释放、结算且效果确认；只发过一次 A，无 A2，原 B 为 Held 且无 Turn。未写满磁盘，Worker 收据库始终可用。
  - **旧控制者迟到（R05，本机 Start）**：首代控制者已完成 Open 并领取 A 的 Start，但暂不发送。通过本机 RPC 交权，重开原库，以新 Runtime ID 取得第二代控制权。保持原连接，在首代续租时间前送出旧 Start，Worker 返回关联原 ID 的 `stale_control / unknown`。新 Runtime 对账并定向禁止该 Start；第二代查得原 ID 的 `prevented` 收据后才提交 B。A 为 Failed、无 Turn ID，未把拒绝当作释放；实际仅 B 收到一次 Prompt，完成并释放。
  - **旧控制者迟到（R05，本机 Cancel / Allow）**：旧控制者通过独立分帧 IPC 启动 A，取得待批 `edit` 的 ID 和版本，备好定向 Cancel 与 Allow。交权后保持旧连接，待新控制者获权再发送，未超过原窗口时长和审批期限。Worker 对两条请求均返回 `stale_control / unknown`，分别匹配操作 ID，Cancel 还匹配 A 的 Start ID。新控制者查得原 Start 仍为 `accepted`，同一 Turn 未请求取消、未释放。交权使旧审批撤销（ACP 收到 `cancelled`），A 没有写入。新 `AgentRuntime` 恢复同一 Run / Start / Turn，未继承审批；重提 A 返回原收据，未重发 Prompt。有效 Stop 后续发 `afterStop` B，A 已取消并释放，B 复用原生 Session，获新授权后才写入。A、B 各一次 Prompt，唯一一条写入来自 B 的进程组。
  - **Worker 在外部调用与终态落库之间崩溃（R06，本机 3 例）**：在上述命令的测试参数中追加 `managed_worker_crash` 可单跑。Start 的 `accepted` 收据先于 Prompt，以下断点针对执行结果，不能把 Start 成功或 `input_ack` 当成写入确认。用私有 Unix 套接字卡住夹具，只通过本例启动的子进程句柄向首个 Worker 发 SIGKILL 并等待退出。显式重启 Worker、重开原调度库，新 `AgentRuntime` 以新代次核对同一 Worker 存储、Run / Start / Turn。重提 A 返回原命令收据；三例均只有一次 A Prompt 和一次 stdio MCP `tools/call`，原排队 B 为 Held、无 Start。Linux 须能回收失去父进程的 ACP。
    1. **请求已到，写入前**：ACP 尚未确认输入，MCP 已记录请求。先让原进程组退出，再重启 Worker；写入 0 次。
    2. **写入后，工具回包前**：输入已确认，MCP 追加一条标记并 `fsync`。重启时保留原进程组，原执行为 `unknown`、未释放；确认进程组退出后以定向 Stop 复查释放，写入仍为 1 次。前两例最终均为 `interrupted`、已释放但 `effects=unknown`，原 Start 仍在 `list_unsettled`，Run 为 Settling、未结算，提示 `effects_unknown`。
    3. **终态已落库，释放前（对照）**：相同写入已回包，Worker 已记录 `completed / confirmed`，ACP 收到 SIGTERM 后暂缓退出。崩溃后先等进程组退出再重启，原结果和 `out-A` 保留，A 成功结算，写入仍为 1 次。以上是进程崩溃，不模拟断电，也不保证任意外部服务恰好执行一次。
- **[R02 / D10 定向写入故障](../../tests/lib/managed_enospc.rs) 串行、三线程各 4/4 通过（单独运行，不计入上述 8 项）**。沿用上述构建变量，执行 `cargo test --offline --locked --no-default-features --features web --test turn_execution -- --ignored --test-threads=1 enospc::`，再改用 `--test-threads=3`。四例也分别用 `--ignored --exact enospc::<下列函数名>` 验证。
  - **故障边界**：在私有测试目录用 `/usr/bin/cc` 编译[测试夹具](../../tests/lib/managed_enospc.c)，只在对应的隔离测试进程、首代 Worker 或两者加载。比对文件设备号、inode 和写入内容：SQLite WAL 帧中的命令回执 ID，或 redb 页中 Cancel 的目标 Start ID。命中后该文件的 `pwrite64` 持续返回 `ENOSPC` 至关停；未命中则测试失败。真实 SQLite（rusqlite 0.44.0）、redb 2.6.4、Embedded Worker 与 Python ACP，**注入的是写错误，未挂载或填盘**。依赖动态链接及当前收据编码，不验证文件系统分配、短写或断电。
  - **R02 `submit_rollback_and_retry`**：Submit A 返回 `SQLITE_FULL`（13），冻结后拒绝重试。重开原库、重新获权，命令无收据，业务及队列版本不变，无 Run、Start、待派发线程、Worker 未结收据或 ACP 事件。调用方保留原命令和 ID，恢复后提交两次得同一收据，只派发一次 A；正常 Stop 后续发 B。未测试 UI 草稿。
  - **D10 `stop_rollback_and_emergency_cancel`**：A 已计划 A2、B 已排队，普通 Stop 返回 `SQLITE_FULL`。错误主体或不匹配的 Start 无权紧急停止；正确请求返回 `Requested`，不能据此认定已释放。重开原调度库无 Stop 收据和本地取消意图，Worker 清单有指向 A 的 `committed / emergency` 收据；对账后同一 A 为 Stopped（`cancelled`）、已释放结算、效果确认，A2 清除，B 为 Held。
  - **D10 `worker_cancel_preserves_local_stop` 与 `both_stores_leave_stop_unconfirmed`**：A 已确认输入，仍未释放。仅 Worker 故障时，用 `Control::execute` 取得同时匹配 Cancel 和 Start ID 的 `storage_unavailable / unknown`；调度库保留已提交 Stop、Cancel ID 与停止意图，B 已 Held。双端故障时，普通 Stop 回滚，紧急 Cancel 命中 redb 写故障，`AgentRuntime` 报停止未确认；重开调度库无 Stop 收据或取消意图，仍有 A2 和 Queued B。
  - **两例 Worker 恢复**：只通过自有子进程句柄终止首代 Worker，确认 ACP 进程组已退出，再用原两库和第二代控制权核对清单。无对应 Cancel 收据，原 Start / Turn 未记录取消；孤儿已释放，结果为 `interrupted`，效果未知。重提 A 返回原收据；对账后 A 仍为 Settling、未结算，提示 `effects_unknown`，原 Start 仍在清单中。无 A2 或 B 的 Prompt，A 只发一次，B 为 Held、无 Start。此处释放来自进程退出和重启核验，不是紧急停止成功。
- **[帧级 Start 故障](../../crates/ewe-bridges/src/sheepcote/exec_v1/control/tests/runtime.rs) 与 [冻结写端](../../crates/ewe-bridges/src/sheepcote/exec_v1/control/tests/watch.rs) 2 通过**（计入上述 37 项）：`cargo test --offline --locked -p ewe-bridges --lib -- dirty_restart_reconciles_start_across_storage_cuts frozen_writer_stops_only_the_authorized_start_and_recovers_before_replay`。真实帧、假 Worker，分别在发送前、Worker 写前/写后、ewe 保存收据前/后中断并重开原库。换代后只查原 Start；未写入须再取得定向禁止，已执行但效果未知即使释放也不结算、不 ACK，旧队列 Held。移走调度库目录冻结写端后，普通 Stop 无收据；紧急 Cancel 在 Worker 写前、写后返回相同的 `storage_unavailable / unknown`，两者都不报告成功。重启按清单和原 Start 区分无停止证据的暂停与已取消释放的停止，不自动续跑。Worker 写入为内存模拟，目录移走不是磁盘写满。

**历史记录（不计入本轮通过数）**

- **源码核查**：`6d447de:tests/worker_lifecycle.rs` 的 7 项是旧目录拒绝、独立 Worker、重挂、崩溃、升级、中断确认和 Supervisor 回归。当前工作树无此文件；本地 Git 全部引用中未找到 `p0_managed_*`（含 ENOSPC）、`sc6_managed_read_only` 或 `tests/sc6.py` 的提交记录。以下旧二进制结果不能由该提交复现。

- **v13 旧 Web 受管路径（构建时的快照）**：沿用以上构建变量，`cargo test --offline --locked --no-default-features --features web --test worker_lifecycle --no-run` 后，隔离运行 `p0_managed_`：**3 通过、1 忽略、8 过滤**。真实嵌入式 Worker + Python ACP 验证 A 释放后原生 Session 复用、A/B 各一次、跨域同目录互斥与 stdio MCP 进程组回收、移走目录后紧急停止和重启对账。未运行需私有 tmpfs 的 ENOSPC 或真实 Pi。
- **v12 库回归**：`CARGO_TARGET_DIR=$PWD/target/turn-tests CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --offline --locked -p ewe-core -p ewe-bridges`，Core 163 项（调度 60）、Bridge 46 项（exec_v1 36）通过，无失败或忽略。[准入](../../crates/ewe-core/src/turn_scheduler/tests/admission_limits.rs)、[等待](../../crates/ewe-core/src/turn_scheduler/tests/wait_cases.rs) 和 [恢复](../../crates/ewe-core/src/turn_scheduler/tests/turns.rs) 覆盖容量、预算、暂停/超时、冲突整批回滚、未知效果和末输出前拒绝 ACK、重启不重发及历史收据隔离。另有旧域队列升级、副本和代次拒绝。[真实帧 + 假 Worker](../../crates/ewe-bridges/src/sheepcote/exec_v1/control/tests/runtime.rs) 覆盖单槽 12 个 Thread 逆创建顺序入队、首两项按提交顺序启动、并行答复和撤权重试；[Watch](../../crates/ewe-bridges/src/sheepcote/exec_v1/control/tests/watch.rs) 覆盖非零游标重启、未识别操作拒绝、紧急 Cancel 的真实操作 ID 及一次 ACK。
- **v12 恢复和拒绝回归**：[Core](../../crates/ewe-core/src/turn_scheduler/tests/turns.rs) 覆盖旧库升级、首次可复核时拒绝旧版本、未释放或效果已知时拒绝、复核重启幂等、保留 Worker unknown、禁止普通与紧急 ACK、Held 依赖与 Stop 后新批次。[预算](../../crates/ewe-core/src/turn_scheduler/tests/budget.rs) 覆盖只有预算的 v12 开发库升级、重复或冲突用量、缺失用量、饱和扣减、暂停重启与 Resume 早于到期扫描。[Bridge](../../crates/ewe-bridges/src/sheepcote/exec_v1/control/tests/runtime.rs) 用真实帧、假 Worker 验证续租不误取消、模拟到期或新代次只发一次 Timeout Cancel、Session 缺失不当作 Start 缺失、复核重试撤权，以及缺 replay、工作区能力、MCP 或授权范围改变时不发 Open。
- **历史 SC6（v11 之前，未在本轮重跑，源码哈希不代表当前工作树）**：在 Linux 6.1.0-25-arm64 / aarch64、Node v26.13.1 下，使用不含旧 ewe 或 Sheepcote 产物的独立 `CARGO_TARGET_DIR`，从上述检出运行 `python3 -B <sheepcote>/tests/sc6/run.py --ewe .`（仅 `mode=fixture`）。复用旧工作区目标时曾命中旧 Worker，未计入结果。重编后 Worker SHA-256 `31fa71ec84a4ad8a4d114ccde59e2adf7f93d0a5c4d6c07172a5543fe1e2f076`，探针注入测试前 ewe 暂存源码 SHA-256 `6bcbaf74ce298fe36dae60c3986cfab3abb6c29f94334c943999e07944c0c86d`。实际能力为 `control, replay, durable_receipts, cancel_by_start, release_evidence, managed_session, enforced_read_only, scoped_approval`；租约与窗口均为 30,000 ms。单次有输入确认不代表 Profile 保证 `input_ack`。
- **历史 SC6 夹具三例通过（非真实 Pi）**：A/B 各一次实际 Prompt，工作区写审计无变更，进程组均退出。`cancel / complete` 在丢弃首次 Start 成功回包后找回审批，A 的真实结果分别是取消和完成；A 在游标 10 释放，B 于 11 开始准备，在同一原生 Session 完成并于 16 释放。`crash` 直连 Worker：SIGKILL 后同 Start/Turn 未知，孤儿 MCP 在时阻止 B；退出后定向复查释放 A，效果仍未知且拒绝 ACK，显式新绑定的 B 完成。不是 Runtime 自动重连或原任务自动续跑。
- **历史 Web 生命周期**：`worker_lifecycle` 只运行 `p0_ p3_ rejects_legacy` 筛选集：8 passed / 1 ignored / 2 filtered。真实嵌入式 Worker + Python ACP v2 验证延迟输入确认、A 释放后复用原 Session 只发一次 B、移走目录冻结写端和紧急停止。工作区例配置两个并发槽，另一域争用同一目录收到 `workspace_busy`；A、B 各发一次 Prompt，stdio MCP 探针各写一次且进程组与对应 ACP 一致。B 确认 A 进程组已退出，复用原生 Session，终态用量 11 + 3，余额 100 → 86，context 31 / 4096。另在私有 tmpfs 单跑默认忽略的 ENOSPC：1 passed / 10 filtered。写入填充文件实际返回 `StorageFull`，仅调度库写满，Worker 收据库在另一文件系统。普通 Stop 未获本地收据；恢复原库和新控制权后 A 已取消且释放、只发送一次，无后继，B 为 Held。

原隔离运行方式（Linux，须先取得对应版本的 `worker_lifecycle` 测试目标，`bin` 为 `--no-run` 打印的二进制绝对路径）。第一段为受管筛选集；第二段仅用于单独验证 ENOSPC，须可创建用户/挂载命名空间。挂载失败即停止；不得改用真实数据盘、共享 `/dev/shm` 或个人配置目录：

```bash
set -eu
: "${bin:?请指定本轮 worker_lifecycle 二进制}"
(
  d=$(mktemp -d /tmp/ew.XXXXXXXX)
  trap 'rm -rf -- "$d"' EXIT
  env -i HOME="$d" TMPDIR="$d" PATH=/usr/bin:/bin "$bin" --test-threads=1 p0_managed_
)
(
  d=$(mktemp -d /tmp/ew.XXXXXXXX)
  trap 'rm -rf -- "$d"' EXIT
  mkdir "$d/full"
  env -i HOME="$d" TMPDIR="$d" PATH=/usr/bin:/bin EWE_TEST_ENOSPC="$d/full" \
    unshare -Ur -m --propagation private sh -ec '
      mount -t tmpfs -o size=2M,nosuid,nodev,noexec ewe-enospc "$EWE_TEST_ENOSPC"
      exec "$1" --ignored --exact p0_managed_emergency_stop_after_enospc --test-threads=1
    ' sh "$bin"
)
```

### 8.2 未完成任务

以下只列新调度链的剩余工作。实现边界见 §8，回归证据见 [§8.1](#81-版本配对与本轮证据)，验收断言见 §9。缺少证据的事项单列为“待确认”，不据此判定功能未实现。

#### P0：生产切换前的本机验收

[Linux 受管测试](../../tests/turn_execution.rs)使用真实 Embedded Worker 和 Python ACP，已覆盖 A 释放后同 Session 续发 B、普通会话热连接与跨域同目录互斥、旧控制者迟到（R05）和 Worker 崩溃与输出恢复（R06）。[四项 ENOSPC 测试](../../tests/lib/managed_enospc.rs)向 SQLite WAL / redb 定向注入写错误，未实际填盘。

- [ ] **真实 Pi ACP/MCP 联调**（SC6、T01–T15、R03、R07）。在获授权的隔离环境从 ewe 发起 A → Stop → B，覆盖 Cancel 先到、自然完成先到、Start 丢回包、各启动阶段及审批/工具中取消、断流和写进程迟退。核对实际 Prompt 次数、原生 Session、写入与进程退出顺序；用独立写审计核验硬只读、工具和共享 Git 写域隔离，确认旧凭据失效。
- [ ] **文件系统实际写满**（R02、D10）。在获授权的独占限额文件系统上分别写满调度端、Worker 端和双端，证明目标 Submit、Stop 或 Cancel 事务确因空间不足失败，不能只看填充器报错。重开原库核对收据、停止意图和释放证据，验证不重发、不误续跑。原库不可读时不承诺精确定向停止；两端证据均丢失时隔离现场、人工核实。

#### P1：补齐前景调度与恢复

- [ ] **附件、排队与删除**（§1.1、§3.1）。[Start](../../crates/ewe-bridges/src/sheepcote/exec_v1/scheduler.rs) 只发送文本。附件须先落盘、按内容引用并计入容量，缺失时阻塞，无引用后回收。在[依赖确认和 Held 恢复](../../crates/ewe-core/src/turn_scheduler/commands.rs)之外，补齐显式独立排队。删除 Thread 时先标记、拒绝新提交、撤销未发项并核对在途执行，再清正文、留收据，防止迟到事件重建任务。
- [ ] **Session 变更与重建**（D02、§2.3）。当前按固定 `SessionSpec` 校验，Start 的 `model / effort` 均为 `None`。接入原位切换能力和实际生效确认；不支持切换、角色/目录/工具/权限变化、上下文损坏或 Worker 重启丢失动态 MCP 时，先核对旧占用，再经授权重建。只注入可信上下文并说明缺失。
- [ ] **根任务公平与预算**（§5、R13）。[准入](../../crates/ewe-core/src/turn_scheduler/admission.sql)按 Thread 轮转，已有域和主体并发限制；[预算](../../crates/ewe-core/src/turn_scheduler/budget.rs)按单 Run 结算。还需在根任务间轮转、根内选就绪子任务并提升久候项；派生、返工、Promote 共用根额度。补齐深度、总数、用户与设备配额、模型费用、根任务总时长及单次调用硬限额。
- [ ] **未释放执行与收据清理**（§4.2、§7）。[`ReviewAndStop`](../../crates/ewe-core/src/turn_scheduler/tests/turns.rs) 只处理已结束、已释放的未知效果，`Recheck` 不重发取消。仍需处理绑定不符或 [Close 被拒](../../crates/ewe-core/src/turn_scheduler/maintenance.rs)后的核对与回收。已有 Cancel 但孤儿仍未释放时，必要时用新操作 ID 定向复查原 Start，不以人工复核代替释放。保留 Worker 未决收据供后续核对与审计，不按时间清除。
- [ ] **重置、克隆与迁移**（ID01–ID06、D07）。[现有测试](../../crates/ewe-core/src/turn_scheduler/tests.rs)覆盖 Unix 副本拒绝、目录替换冻结与异常控制代次。仍需只读核对、仅导入历史到新域、冻结源端并交权后迁移。联调单独清理 `data` 或 `state`、时钟回拨、收据库重建与回滚，验证旧授权、交接与执行隔离；同文件或双端回滚不能仅靠 UUID 排除。

#### P2：接入宿主、客户端和策略

- [ ] **生产 Runtime**（§2.2、§3、§7.2、R11）。将桌面、Web、伴侣和 MCP 接到同一域写入者；把 [Chat / Code / `@ewe` 固定入口](../../crates/ewe-core/src/agent/mod.rs)映射到域内显式创建的 Thread。接入命令、查询和订阅鉴权、实时权限指纹与 MCP 解析。复用 [Runtime](../../crates/ewe-bridges/src/sheepcote/exec_v1/runtime.rs) 的续租、排空交权和重启对账，补齐按需启动、关窗后推进、空闲退出、失控后重新获权及 Runtime / Worker 升级流程。
- [ ] **客户端提交与恢复**（§1、R02、R12、R14、D04）。[工作台](../../defaults/extensions/conversation/store.ts)仍按 Running 选择 Steer、在面板排队。改为普通发送默认入队，显式区分补充、Steer、决策和工具审批。提交前保存命令 ID、草稿和附件，未获回执时按原 ID 查询，换域隔离旧请求。按收据、版本化快照和增量展示停止进度、Held 与阻塞原因，提供资源重试耗尽后的停止或撤回等操作。验证落盘失败不丢草稿、多窗口竞争和断线重连。
- [ ] **Coordinator**（§6.1、CO01–CO08、T16–T18、R08、D08）。[PlanWait](../../crates/ewe-core/src/turn_scheduler/waits.rs) 能等单轮决策或事件，不能汇合子 Run。接入 `@ewe` 独立路由、只读协调与受限委派；按调用 ID 原子登记子 Run、归属和等待批次，分开来源、所有权与依赖。实现 `AllSettled / AllSucceeded / FailFast`、单次验收、用户接管和有界返工；父任务等待时让出执行槽，暂停、停止和 Promote 按所有权裁决，独立任务不被级联停止。
- [ ] **LoneWolf**（§6.2、LW01–LW06、T19–T22、R09–R10、D03）。[换底测试](../../crates/ewe-core/src/turn_scheduler/tests/handoff.rs)已覆盖先关后开、重开库续接、Stop 时登记孤儿清理和同版本停滞暂停。还需接入窗口预留、交接触发与写入、事实及未决效果核验、应急暂停、完成归档和全程禁派生。补齐双 Session 可并存时的先准备后切换，以及先关后开失败时保留并从检查点恢复的策略。沿用 [Open 重试规则](../../crates/ewe-core/src/turn_scheduler/tests/queue.rs)：明确拒绝才可 `RetryOpen`，结果未知只查原操作。
- [ ] **策略联调验收**（§9）。在[前景提交点回归](../../crates/ewe-core/src/turn_scheduler/tests/crash.rs)之外，以可控时钟复现父子汇合与审批、接管、停止、重启交错，以及换底前后崩溃、跨 Epoch 的 Stop / Steer、手动与自动恢复竞争、熔断和缺少输入确认。核对授权、根预算、唯一后续步骤及实际副作用次数。

#### P3：跨设备、平台与长稳

- [ ] **多 Worker / Profile 与 Cloud**（SC7、D05–D06、D09）。[控制入口](../../crates/ewe-bridges/src/sheepcote/client.rs)只取本机连接，Runtime 固定一个 Worker / Profile。补齐多目标控制和按设备隔离的恢复。用 ewe 双端验证跨路由主体一致、断网切回本机、旧主迟到、租约和授权过期、收据回收后拒绝旧请求；共享卷无唯一写端时拒绝写入。
- [ ] **原生 Windows 验收**（§4.2、SC4）。[锁定版本](https://github.com/maojiaxing/sheepcote/blob/beaa1ec82dc3b528295a932540d1b405e0c53d44/docs/designs/turn_execution_v1_tasks.md)已有 Job 回收逻辑，但 `MANAGED_TREE_SUPPORTED` 仅在 Unix 开启。须与 Sheepcote 在原生 Windows 核验启动器、Node / ACP / MCP 子孙进程和受限 Job 的回收；能力不足或退出未证实不得放行。
- [ ] **诊断与长稳**（§7、§7.3、T23–T25）。补齐脱敏阻塞时间线与分段耗时；按 §7.3 实测至少 1,000 轮取消续发和三项 P95，连续运行至少 24 小时，记录队列、进程、句柄和收据增长，核对零重发、零越权、零受管并发冲突写。

#### 待确认

- **旧套件与 SC6 维护入口**。当前工作树没有 `tests/worker_lifecycle.rs`、`sc6_managed_read_only` 或 `tests/sc6.py`。待确认完整旧套件、私有填盘用例和 ewe 侧真实 Pi 联调的维护版本或替代入口，以及可信隔离启动器、回环模型与独立审计脚本。[上游 Pi 独立探针和历史跨仓夹具](https://github.com/maojiaxing/sheepcote/blob/beaa1ec82dc3b528295a932540d1b405e0c53d44/tests/sc6/README.md)不替代 P0。
- **旧库直升 v14 的覆盖范围**。[v4 夹具](../../crates/ewe-core/src/turn_scheduler/tests/turns.rs)验证升级至 v14 并保留终态历史、待发 Cancel 与审批核对；[模拟 v13](../../crates/ewe-core/src/turn_scheduler/tests.rs)验证已领取的紧急 Cancel ACK 不能放行未领取的 Start ACK。[预算用例](../../crates/ewe-core/src/turn_scheduler/tests/budget.rs)只在当前库移除复核列，未将 `user_version` 设为 12。含未结算操作的 v12 直接升级和其余旧库组合仍待核验。

首版不做通用工作流语言、分布式数据库、跨机自动接管、每任务常驻线程或全量事件溯源。只实现固定的任务策略、持久等待和必要执行收据。所有执行入口共用同一合约；Worker 不具备必要能力时拒绝接管该执行目标，不用字符串解析、固定睡眠或兼容分支降低安全条件。

## 9. 回归矩阵

| 编号 | 场景 | 必须断言 |
|---|---|---|
| T01–T04 | 正常发送；取消 A；取消后立即提交 B；连续提交 B、C | 复用可用原 Session，顺序正确，B/C 各一次，A 不重放 |
| T05–T06 | 连点停止五次；完成与取消同时发生 | 同一目标只收尾一次，保留真实结果，不误取消新回合 |
| T07–T09 | 启动、审批、工具执行期间取消 | 无迟发 Prompt，无悬空审批，工具和进程受控收尾 |
| T10–T12 | 取消时断线、切会话、A 的终态晚于 B 到达 | 意图和游标恢复；B 的流、Token、审批与状态不受影响 |
| T13–T15 | 延迟释放锁、启动响应丢失、启动成功但挂流失败 | 只有确认未启动才能创建新尝试；未知不重复发 Prompt；挂流失败恢复同一 Turn |
| T16–T18 | 前景、后台、独立或已 Promote 子任务 | 前景停止，后台及独立任务真实存活；验证 Worker 行为而非只检查 RPC 参数 |
| T19–T22 | LoneWolf 交接中停止、关闭重开、带附件续发、Worker 崩溃 | 无意外续跑；附件引用完整；未知结果需核对，不重放副作用 |
| T23–T25 | 两会话并发、Steer 与 Stop 竞争、连续取消续发 1,000 轮 | 无冲突的会话可并行，同一 Session 无重叠执行，无重复执行、永久 Busy 或持续资源增长 |
| CO01–CO02 | `@ewe` 默认派发 Coordinator 后停止；协调者追问、调整、自动唤醒 | 独立 Thread 存活；协调者 Turn 始终只读，子任务权限受限，本轮授权可用，旧授权失效 |
| CO03–CO04 | 父等待时并行启动多个 Hosted；子任务待审批超时后完成 | 子任务不被父队列阻塞，不超并发上限；同步与异步等待不会触发两次验收 |
| CO05–CO06 | 决策卡期间旧消息到达；停止或用户接管与最后一个子任务终态、重连竞争 | 不越过用户确认派发写任务；旧计划不复活，不重复派发子任务 |
| CO07–CO08 | 取消单个 Run；Promote 与父停止竞争 | 兄弟任务不受影响，等待者收到一次真实结果；所有权迁移失败不宣称独立 |
| LW01–LW02 | 交接需要替换执行；宽限取消与用户停止竞争 | 跟踪真实替换 Turn，不重复提交交接单；用户停止后不续跑 |
| LW03–LW04 | 交接期间排队 B；换底中停止或重启 | B 不抢占交接；恢复步骤加载正确上下文，旧计划不复活 |
| LW05–LW06 | 自动与手动恢复竞争；达到熔断条件后重连 | 同一周期仅启动一次恢复轮，旧队列不解除暂停，独狼权限不变 |
| R01–R02 | 同一命令重复投递、同 ID 不同内容；接管事务磁盘写满 | 返回同一结果或明确冲突；落盘失败不启动、不丢草稿 |
| R03–R04 | Cancel 先于 Start；B 先于依赖的 Stop 到达 | 迟到的 A 不启动，B 不误替换其他任务 |
| R05–R06 | 控制代次变更后旧主迟到；Worker 在外部操作与回执之间崩溃 | 不接受旧控制命令；无法核对的写入不重放 |
| R07–R08 | 不同 Session 写同一工作树；仅一个执行槽且父等子 | 无重叠写入，子任务有进展，父验收一次 |
| R09–R10 | 新 Session 创建后切换事务前后崩溃；旧终态与新授权交错 | 唯一有效绑定，回收孤儿，旧事件无权撤销新授权 |
| R11–R12 | 关闭全部窗口后子任务结束；两个窗口对同一审批给出不同答案 | 运行时继续推进或保留待办，审批最多生效一次 |
| R13–R14 | 连续大批量子任务与另一个交互任务竞争；旧队列遇 Stop | 不饿死其他任务，不超根预算；停止前旧消息保留待选，停止后 B 可执行 |
| ID01–ID02 | 只清 `data` 后保留 `state`；清空开发目录后保留旧浏览器、工作树和 Worker | 域和会话 ID 不复用；旧命令不执行、旧交接单不误读或误删，旧写入未退出时新域仍受互斥约束 |
| ID03–ID04 | 只清 `state`；正常重启并回拨系统时钟 | 权威库完好则身份稳定；缺失授权或附件不可跳过，排序与身份分离 |
| ID05–ID06 | 运行中替换目录；Worker 收据库重建或恢复旧备份 | 旧控制请求不生效，不因新文件锁或空收据获得执行权；不自动重发旧操作 |
| D01–D02 | 已完成后追问、返工；角色变化或权限收紧 | 原结果不可变，关联新 Run，不错误复用原生上下文 |
| D03–D04 | Stop 跨 Epoch；双窗口 Steer、暂停、批准与停止竞争 | 同 Run 停止不漏，新 Run 不误伤，过期控制不能复活执行 |
| D05–D06 | 双控制者与失效代次；回收收据后迟到 Start / Cancel | 旧控制者和旧窗口不能执行，历史查询不能变新尝试 |
| D07–D08 | 克隆库与回滚；Coordinator 三种等待策略、返工耗尽 | 不自动接管，失败不作成功，返工不重置预算 |
| D09–D10 | 跨设备共享目录；磁盘满时 Stop 后重启 | 无唯一写端拒绝强互斥写；紧急停止后无意外续跑 |

**验证方法**：

- 用可复现随机种子组合 Submit、Stop、Pause、Resume、Steer、Approve、Promote、断线和重启；覆盖“父等三个子任务 → 两个同时完成 → 第三个待审 → 停止 → 断线重启 → 迟到批准”。逐步检查终态不可逆、等待至多结算一次、过期权限与计划不生效；失败保存最短事件序列。
- 对策略和调度状态机使用可控时钟、重复和乱序事件，断言每步的所有权、等待、预算及终止不变量。对每个事务提交、外部请求发送和收据保存的前后注入崩溃；重启后检查持久记录及真实副作用次数。
- 用受控 ACP 夹具记录 Session、实际 Prompt 调用和可计数的文件写入，主动延迟取消、进程退出和输出回放；用信号而非固定睡眠同步。真实 Worker 与 Pi ACP 在隔离目录验证冷启动、工具执行、MCP、Windows 进程树和上下文延续。
- 按 [界面验收指引](../../defaults/AGENTS.md) 在桌面、Web 和伴侣核对提交中、已接管、正在停止、等待资源、等待用户和结果未知；验证另一窗口可回答同一待办，关窗不丢任务。Mock 和编译通过不能代替执行证据。

## 附录 A：原始问题与证据（历史基线）

原问题发生时的基线：ewe `ad04e55`，`Cargo.lock` 中 Sheepcote `e3270b5`。下述行为和路径仅描述当时的版本，不代表 §8.1 的配对或验证结果。

2026-12-29 本机审计摘录（本地时间，省略会话标识及正文）：

| 时间 | 事件 | 能证明什么 |
|---|---|---|
| 11:01:28.417–28.618 | `session_open`、`turn_start`、`turn_attach` 成功 | Worker 已接受回合并挂载输出；不代表模型已开始响应 |
| 11:04:07.174 | `agent.turn_cancel` 返回成功 | RPC 成功；审计不含 `cancelled` 值，也不证明执行已停止 |
| 11:04:18.093 | `agent.turn_start` 失败 | 结合界面 `-32006: session … already has an active turn`，新请求取不到该会话锁 |

两次操作间隔约 10.9 秒。会话落盘时为 `failed`，仍有旧 `active_turn_id`，`active_channel` 为空。该组合不能判断 Worker 是否仍在执行。**未确认**当时卡在 ACP 初始化、Prompt、工具还是退出清理；也不能从 Pi 进程存活推断仍有活跃回合。启动时的 Profile 探测超时是另一问题。

### A.1 基线调用链与缺口

```text
Composer → conversation/store.ts → ewe SDK agent.send / steer / cancel
  → v1.agent.* → AgentModule / AgentManager → Sheepcote Bridge
  → Worker HarnessManager → 会话锁、并发许可 → ACP 进程池 → Pi / MCP / 工具
  ← turn_attach / session_attach / 领域事件 → streams.rs → 会话快照 → UI
```

| 当时实现（相对仓库根目录） | 后果 |
|---|---|
| `defaults/extensions/conversation/store.ts` 用 `sending` 或 `running` 决定 Steer；从 `running` 转到其他状态便可能消费 `queuedByConv` | 等待审批、取消或断线被误当作可发送；消费依赖当前面板 |
| `crates/ewe-core/src/agent/module.rs` 的 `handle_agent_send` 在 Worker 接受前记录用户回合；`agent/mod.rs` 的 `record_turn_inner` 设置 Running 并清除显式取消标记 | Busy 会留下失败消息，新操作可能覆盖旧回合的取消意图 |
| `AGENT_CANCEL` 先设 Cancelled，再发控制帧与 RPC，忽略 RPC 结果；`set_turn_state` 清掉通道与审批 | `streams.rs` 的通道归属校验可能跳过最后事件；UI 提前允许下一轮 |
| `streams.rs` 主回合把 `turn_completed` 直接映射为 Completed；`ewe-bridges/src/sheepcote/protocol.rs` 的状态投影未保留停止原因 | 取消、替换、错误与自然完成的后续动作可能混淆 |
| `crates/ewe-bridges/src/sheepcote/client.rs` 将业务 RPC 错误格式化成字符串 | 难以可靠区分会话忙、并发上限及不确定结果 |
| `src/bootstrap.rs` 重连已按 `session_list` 与 `after_seq` 续流，但没有取消中、派发中及队列所有权记录 | 仅靠 `turn_state` 无法恢复用户意图 |

当时的上游 `sheepcote-runtime/src/harness/manager.rs` 中，`turn_cancel` 只触发取消信号；`turn_start` 非阻塞获取会话锁。旧回合可在持锁期间先发布终态，任务退出才释放锁。`turn_steer` 等待终态后再启动也有竞争窗口。`harness/acp/mod.rs` 的 Prompt 等待有取消分支，但部分前置请求（如 `session/new`、`session/resume`）没有同等保护。以上是可复现风险，不等于已定位单次长延迟的唯一原因。
