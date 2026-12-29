# ewe 会话级回合调度、取消与恢复设计

**状态**：提案，尚未实施。**核对基线**：ewe `ad04e55`，`Cargo.lock` 中 Sheepcote `e3270b5`。下文的调度阶段、接口扩展和测试项均为目标行为，除非明确标为现状。

**首要验收场景**：在原会话发送 A，点击停止，立即提交 B。ewe 立即接收并显示 B，确认 A 结束后在原 Session 执行 B 一次。用户无需等待固定秒数、重发、开新会话或重启 Worker。

配套阅读：[Sheepcote 集成](sheepcote_integration_design.md) · [Thread、Subagent 与 Workspace](thread_subagent_workspace_design.md)。本文补充两者的调度与恢复约束，不改变角色、访问权限和工作区隔离策略。

## 1. 问题与证据

2026-12-29 本机审计摘录（本地时间，省略会话标识及正文）：

| 时间 | 事件 | 能证明什么 |
|---|---|---|
| 11:01:28.417–28.618 | `session_open`、`turn_start`、`turn_attach` 成功 | Worker 已接受回合并挂载输出；不代表模型已开始响应 |
| 11:04:07.174 | `agent.turn_cancel` 返回成功 | RPC 成功；审计不含 `cancelled` 值，也不证明执行已停止 |
| 11:04:18.093 | `agent.turn_start` 失败 | 结合界面 `-32006: session … already has an active turn`，新请求取不到该会话锁 |

两次操作间隔约 10.9 秒。会话落盘时为 `failed`，仍有旧 `active_turn_id`，`active_channel` 为空。该组合不能判断 Worker 是否仍在执行。**未确认**当时卡在 ACP 初始化、Prompt、工具还是退出清理；也不能从 Pi 进程存活推断仍有活跃回合。启动时的 Profile 探测超时是另一问题。

### 1.1 当前调用链与缺口

```text
Composer → conversation/store.ts → ewe SDK agent.send / steer / cancel
  → v1.agent.* → AgentModule / AgentManager → Sheepcote Bridge
  → Worker HarnessManager → 会话锁、并发许可 → ACP 进程池 → Pi / MCP / 工具
  ← turn_attach / session_attach / 领域事件 → streams.rs → 会话快照 → UI
```

| 现状（相对仓库根目录） | 后果 |
|---|---|
| `defaults/extensions/conversation/store.ts` 用 `sending || running` 决定 Steer；从 `running` 转到其他状态便可能消费 `queuedByConv` | 等待审批、取消或断线被误当作可发送；消费依赖当前面板 |
| `crates/ewe-core/src/agent/module.rs` 的 `handle_agent_send` 在 Worker 接受前记录用户回合；`agent/mod.rs` 的 `record_turn_inner` 设置 Running 并清除显式取消标记 | Busy 会留下失败消息，新操作可能覆盖旧回合的取消意图 |
| `AGENT_CANCEL` 先设 Cancelled，再发控制帧与 RPC，忽略 RPC 结果；`set_turn_state` 清掉通道与审批 | `streams.rs` 的通道归属校验可能跳过最后事件；UI 提前允许下一轮 |
| `streams.rs` 主回合把 `turn_completed` 直接映射为 Completed；`ewe-bridges/src/sheepcote/protocol.rs` 的状态投影未保留停止原因 | 取消、替换、错误与自然完成的后续动作可能混淆 |
| `crates/ewe-bridges/src/sheepcote/client.rs` 将业务 RPC 错误格式化成字符串 | 难以可靠区分会话忙、并发上限及不确定结果 |
| `src/bootstrap.rs` 重连已按 `session_list` 与 `after_seq` 续流，但没有取消中、派发中及队列所有权记录 | 仅靠 `turn_state` 无法恢复用户意图 |

上游 `sheepcote-runtime/src/harness/manager.rs` 中，`turn_cancel` 只触发取消信号；`turn_start` 非阻塞获取会话锁。旧回合可在持锁期间先发布终态，任务退出才释放锁。`turn_steer` 等待终态后再启动也有竞争窗口。`harness/acp/mod.rs` 的 Prompt 等待有取消分支，但部分前置请求（如 `session/new`、`session/resume`）没有同等保护。以上是可复现风险，不等于已定位单次长延迟的唯一原因。

## 2. 设计约束与所有权

1. **停止 Turn，不关闭 Session。** 保留历史、部分输出、工作区及可用的原生上下文。沿用 `ensure_backend_session` 的机器、Profile、目录、访问级别与 MCP 绑定检查；取消本身不构成重建理由。若必须重建且无法恢复原生上下文，明确告知用户。
2. **提交不等于执行。** ewe 负责接收意图、决定顺序和呈现；Worker 负责真实执行、取消、锁与并发许可。前端不根据按钮或流断开推断 Worker 已空闲。
3. **同一后端会话最多一个执行者。** 每个 Conversation 串行决定派发；绑定后按 `(machine_id, backend_session_id)` 检查所有权，包括 Promote 和重连。不同会话可并行，最终互斥由 Worker 保证。
4. **旧事件不能支配新回合。** 用请求 ID、会话绑定、调度代次、真实 `turn_id` 和当前流归属验证异步结果。过期事件至多补齐自己的历史，不得清通道、撤新 Token、响应新审批或再次推进队列。
5. **只重试已知未执行的消息。** 响应丢失不能当作拒绝；不承诺在缺少协议幂等支持时跨崩溃恰好执行一次。宁可暂停核对，也不重复执行命令、写文件或调用模型。

建议在 `crates/ewe-core/src/agent/scheduler.rs` 实现 `ConversationScheduler`，复用 `AgentManager`、既有快照、持久化与 Tokio。用户发送、编排器、父任务自动唤醒、LoneWolf 续跑共用同一派发入口。无需新进程、数据库或每会话常驻线程。

在 Manager 短锁内完成「核对归属 → 更新记录 → 领取唯一派发权」，释放锁后执行 RPC，再携带领取时的代次提交结果。不得持全局锁等待网络、进程或定时器；取消可以与在途 RPC 协作，不得堵在被取消的任务后面。只有调度器可以领取队首，UI、流消费者和重连任务只能提交事件。

## 3. 状态与操作契约

### 3.1 分开表示执行结果和调度阶段

保留 `AgentTurnState` 的 `Idle / Running / WaitingPermission / Completed / Cancelled / Interrupted / Failed / Unknown`。新增本地主机视角的 `DispatchPhase`，对外提供单一快照。Running、WaitingPermission 从真实回合状态派生，不维护两份独立真值。`Idle` 可能表示等待子任务，不自动等于 `Ready`。

```text
Ready → Starting → Running ⇄ WaitingPermission
           │          │             │
           └──────────┴─────────────┴─ 用户停止 → Cancelling
正常结束、失败或取消的已确认终态 → Settling → Ready → 领取下一条
任何阶段结果不确定 → Recovering → 续接原回合 / 收尾 / 暂停待确认
```

| 阶段 | 普通提交 / 排队 | 调整方向（Steer） | 停止 |
|---|---|---|---|
| Ready | 领取队首，空队列时立即启动 | 等同新回合 | 无操作，幂等返回 |
| Starting | 暂存，不重复启动 | 等待启动结果，绑定目标后处理 | 标记取消；尚未派发时直接撤回 |
| Running | 按序等待 | 明确替换当前回合 | 请求取消当前回合 |
| WaitingPermission | 暂存，不推进 | 仅显式选择中断才替换 | 停止本轮并处理对应审批 |
| Cancelling / Settling | 接收并显示待发送 | 作为下一轮，不再中断 | 返回原操作进度 |
| Recovering | 保留消息，暂停执行 | 不覆盖未知任务 | 先核对目标，绝不取消不匹配的新回合 |

工作台保留运行中 Enter 调整方向、Ctrl+Enter 排队的习惯；只在明确 Running 时把普通 Enter 转成 Steer。停止后立即恢复输入和提交，不要求用户等到 Ready。停止只针对当前回合，不清空已排队消息；用户可移除尚未领取的消息。删除会话是独立操作，必须撤销待派发意图。

### 3.2 宿主与 SDK（拟议）

- 复用 `v1.agent.send / steer / cancel`。发送返回稳定 `requestId` 及 `mode`，区分 `queued / started / restarted / recovering`；尚无真实 ID 时 `turnId` 为 `null`。SDK 目前声明 `turnId: string`，而已有 queued 分支可返回空值，须同步修正调用方与声明。正式拒绝和未确认结果分开返回，不能用本地临时 ID 冒充后端 ID。
- 取消携带目标代次或 `turnId`（启动中为 `requestId`），旧调用未传目标时在入口原子绑定当前目标。响应保留 `ok`，另区分 `requested / already_pending / already_finished / recovering`；`ok` 不表示已释放。明确失败携带可读原因。重复点击只返回同一操作进度。
- Conversation 快照增加调度阶段、当前请求标识和待发送摘要；按 `requestId` 移除排队项或显式调整方向。优先复用现有消息操作，缺少宿主能力时再添加最小队列操作。UI 不持有第二份可消费队列，不广播附件正文或临时授权。
- `crates/ewe-shell/sdk/agent.ts`、`sdk/dts/agent.d.ts`、宿主注册、快照和默认工作台一起更新。老快照缺少调度字段时按现有绑定核对，不把缺字段视为可自动重发。

## 4. 从提交到取消后续发

### 4.1 消息归属与持久化

每次提交生成稳定 `request_id`，与 UI 消息 ID、后端 `turn_id` 分开。按会话保存 FIFO：提交顺序、请求 ID、投递方式、文本、附件引用、Bot、模型或模型族、Effort、Skill、Slash Command、目录、设备、Profile 和必要上下文。排队期间切换页面不改变目标；派发前重新校验工作区、附件、权限、信任及 MCP 授权，不持久化凭据、Token 或原始进程句柄。

```text
Pending（宿主持有）→ Dispatching（可能已发出）→ Accepted（绑定真实 Turn）→ 终态
                        ├─ 明确拒绝且可恢复 → 同一请求退回队首
                        └─ 响应未知 → Recovering，禁止自动重发
```

- 用户提交只产生一条可跟踪消息。宿主确认接管前保留草稿和附件；接管后展示待发送项，Worker 接受时原位绑定正式回合，不二次追加。明确拒绝允许修改或移除，不能静默丢掉后续消息。
- 复用会话持久化，在发 RPC 前先持久化 Dispatching，收到接受响应后先保存真实绑定再挂流。保存失败不得声称已安全接管或继续发起未记录的副作用。重启仅自动推进可证明未派发的 Pending。移除或删会话时回收不再引用的附件。
- 同一请求只有一个队列所有者。默认工作台使用宿主队列；若 `turn_steer` 已由 Worker 返回 `queued`，记录为后端持有，等待权威执行事件，不再次发送。后端无可靠关联信息时先核对，不凭相同文本猜测。

### 4.2 正常启动与 Steer

1. 调度器领取请求，解析角色、模型、机器、工作区和访问策略，复用或打开 Session，准备本轮 MCP 句柄。取消意图在每个可中断阶段重新检查。
2. 普通派发使用 `agent.turn_start`。只有显式 Steer 能替换运行中的目标；目标已变化时重新核对，不把普通 Busy 转成 Steer。处理 `started / restarted / queued`，旧回合的 `steered` 不触发普通完成或自动恢复。
3. 接受后保存 `(session_id, turn_id)`，按本轮更新编排授权，再 `agent.turn_attach`。挂载失败只恢复该 Turn，不再发 Prompt。已在运行的回合不能因一条排队消息而提前丢失 Token。

### 4.3 停止 A 并立即发送 B

```text
用户             ewe 调度器                         Worker / ACP
停止 A   →  绑定 A，标记 Cancelling     →  发出取消信号，等待执行退出
提交 B   →  持久化 B，显示“上一轮停止后发送”      │
             保留 A 的流与游标          ←  终态事件或 turn_get 确认
             Settling：完成 A 的收尾              │
             领取 B，复用原 Session     →  turn_start(B)
             绑定 B 并挂载输出          ←  接受 B，返回新 turn_id
```

1. **登记意图**：原子记录 A 的身份、代次与 `UserStop`，撤销 A 的编排授权，阻止派生任务和自动唤醒。冻结 A 的审批入口，拒绝迟到的批准；保留流、游标和相关标识，直到确认终态。不得先调用会清除通道的 `set_turn_state(Cancelled)`。
2. **取消启动**：尚未发出 `turn_start` 时撤回 A，释放本次准备的资源；已发出但尚未返回则保留意图，拿到真实 ID 后立即定向取消。若响应未知，转 Recovering，不能用上一次保存的 Turn ID 代替。
3. **发送控制**：统一管理现有流取消帧和 `agent.turn_cancel`，只操作 A 的绑定，不通过会话级广播误伤后续任务。`cancelled: true` 表示受理；`false` 可能已结束或不存在，需查询。RPC 错误不得丢弃。无目标或重复请求不产生第二次副作用。
4. **确认终态**：优先消费原流及 `AgentTurnStateChanged`。断流、等待过久、取消结果不明或重连时用 `agent.turn_get(session_id, turn_id)` 兜底，必要时用 `agent.session_get` 核对活跃回合。不对正常任务持续轮询。
5. **收尾与交接**：归并 A 的最终结果，清理属于 A 的审批、通道和授权，核对关联前景任务。退出收尾后允许唯一派发者尝试 B。旧 Worker 没有单独的锁释放通知，不能把终态当作已获锁的证明；若明确被拒绝，按第 5 节处理。

## 5. 终态、Busy 与结果不确定

### 5.1 统一归并

主回合、Hosted、领域事件和重连共用终态解析。先按绑定与代次判定归属，再按来源游标去重；Turn 与 Session 的序号不可直接混用。重复终态只能收尾一次。旧流关闭不能删除新的流映射；重挂同一 Turn 不重置回放进度或覆盖取消意图。

| 输入 | 处理 |
|---|---|
| `turn_completed` 正常结束 | Completed；若用户恰好同时停止，保留真实完成结果，但不恢复已明确停止的自动化 |
| `stop_reason=cancelled` 或 `turn_cancelled` | 区分显式停止和被动中断，沿用父任务等待规则 |
| `stop_reason=steered` | 记录旧回合被替换，交给替换请求，不另取队首 |
| `stop_reason=error`、`turn_failed` | Failed，保留诊断；不因事件名含 completed 记为成功 |
| 断流、RPC 超时、事件冲突 | Recovering；流关闭本身不是终态 |
| Worker 确认中断或结果无法判断 | Interrupted 或 Unknown；可能有外部副作用时暂停，等待用户确认 |

### 5.2 有限重试与恢复

Bridge 保留 RPC `code`、`message`、`data` 和可用的 `retry_after`，同时提供便于阅读的错误。`-32006` 不等同于“刚取消的回合尚未释放”。优先采信结构化原因；旧 Worker 缺少分类时查询会话和目标回合，不依赖英文字符串决定破坏性操作。

| 情况 | 动作 |
|---|---|
| 已确认 A 终止、无其他活跃回合、B 被明确拒绝 | B 保持原 ID 与队首位置；优先遵守 `retry_after`，缺省按 500 ms、1 s、2 s 有限退避，耗尽后转核对，不无限重试 |
| A 仍在运行或取消中 | 等待事件或核对 A，不能反复提交 B |
| 其他客户端或未知回合占用 | 恢复真实状态，不自动 Steer 或取消陌生回合 |
| 全局或子任务并发已满 | 在相应资源队列等待，不能当作 A 取消失败 |
| Profile、参数、访问策略错误 | 明确提示，保留原输入，不自动降低权限约束或切换执行目标 |
| 启动 RPC 已发出、响应丢失 | 核对是否已接受。无可靠关联则显示“执行结果待确认”，不自动重发 |
| 已接受但挂流失败 | `turn_get` + `turn_attach(after_seq)` 恢复；回放截断时标记历史不完整 |

### 5.3 重连与崩溃恢复

扩展 `src/bootstrap.rs` 现有 `session_list` 分页核对、`turn_attach` 和 `session_attach`。恢复期间暂停派发，不抢占无本地归属的流。核对机器、Worker 代次、Session、Turn 和游标：

- Running / WaitingPermission：仍活跃则续流；终态则补齐结果。Cancelling：仅对仍匹配的旧 Turn 延续取消，不影响其后的新 Turn。
- Starting / Dispatching：能关联已接受 Turn 就恢复；不能证明未执行就停在待确认。既有本地 Worker 路由未传递 `idempotency_key`，本地 `request_id` 不是跨进程去重保证。
- 只有完整分页且确认后端已丢失时才按中断规则处理。分页失败、无权限、重连超时均非“回合不存在”。旧查询结果不能覆盖更新的流事件。
- 核对已完成且无冲突后，继续处理宿主持有的 Pending。关闭窗口不是用户停止；不得自动重放历史 Prompt、文件修改、命令或子任务。

## 6. 编排、子任务与交接

在 `crates/ewe-core/src/orchestrator.rs` 与 `agent/streams.rs` 的自动派发路径共享调度检查。取消来源至少区分 `UserStop`、`Steer`、`ParentCancelled`、内部 `Handoff`、超时和关闭；显式用户停止优先于尚未领取的自动续跑。

| 场景 | 约束 |
|---|---|
| 常驻 `@ewe` 收到行首 `@lonewolf` | 保留主角色和原文，由编排器决定是否派发 Thread；停止父回合后可继续接收指令 |
| Hosted 前景子任务 | 仅级联本轮实际关联的未 Promote 前景任务，按各自 ID 确认终态，通知同步等待者一次 |
| Hosted 后台、Spawned 或已 Promote 的 Thread | 保留独立执行权。Promote 原子迁移路由、流、审批与调度归属，旧父回调失效 |
| Embedded 子任务 | 根据 ACP 能力定向取消或随父执行收尾；不伪造不支持的独立控制或成功结果 |
| Idle 父线程自动唤醒 | 仅被动等待且子任务满足唤醒条件时可领取；显式停止或用户接管后旧计划失效 |
| LoneWolf 交接 | 内部取消可继续交接；用户停止则暂停自动链，保留已完成的交接记录，等待用户继续 |

**跨仓库风险**：ewe 已发送 `cascade_cancel: !background`，但基线 Sheepcote `AgentSessionOpenParams` 未见该字段，Worker 取消会遍历关联后代。仅断言出站参数不足以证明后台任务存活。需要上游实现并验证该语义；旧版本不能宣称具备隔离保证。不能以删掉父关系绕过权限、深度或并发限制。

## 7. Sheepcote 侧配套修改

1. **锁与终态**：在 `harness/manager.rs` 将正常 Start、Steer 和队列推进放入同一会话交接规则，明确“已结束”与“可再次执行”的先后关系。完成旧执行清理后再交接，不以提前解锁制造并行执行。领取失败不能静默清空后续队列。
2. **可取消的 ACP 阶段**：在 `harness/acp/{mod,codec,pool}.rs` 覆盖进程启动、initialize、new/resume/load、MCP、模型配置、Prompt、审批、工具及清理。每阶段可响应取消并有等待上限；未发送 Prompt 时绝不在取消后补发。仅丢弃等待中的 Future 不等于停止子进程。
3. **分级回收**：先正常取消，等待配置的宽限期，再确认是否仍占用；只隔离和回收归属明确的异常 ACP 进程。健康池连接继续复用。Windows 核对 launcher、Node 与 MCP 子进程树，按需使用受控 Job Object，不按进程名全杀。无法确认归属时暂停并告知影响范围。
4. **通用协议**：在 `services/router.rs` 与 `sheepcote-proto` 补全本地幂等键、可识别的 Busy 原因、级联策略及必要的就绪信息。按能力协商兼容旧 Worker，不引入 ewe 的 Bot 或 Thread 产品语义。独立仓库提交后更新 ewe 依赖与锁文件，不修改 Cargo 缓存。

日志按请求、会话、回合、代次关联，记录各阶段耗时、取消受理、终态、锁释放、恢复与派发次数；不记录 Prompt、附件正文、MCP 凭据或完整命令行。先用这些证据区分初始化卡顿、取消宽限与锁交接，不通过全局延长超时掩盖问题。

## 8. 实施顺序与验收门槛

| 阶段 | 交付范围 | 通过条件 |
|---|---|---|
| P0：原会话续发 | `agent/{mod,module,streams,scheduler}.rs`、Bridge 错误、SDK 与 `conversation/{store.ts,composer.tsx}`；先实现取消确认、单一待发入口、终态归并及有限 Busy 恢复 | A 停止后立即提交 B，原会话只执行一次 B；待审批不误发，旧事件不影响 B。若真实 ACP 无法取消，对应上游修复提前到 P0 |
| P1：统一调度 | 完成宿主 FIFO、请求 ID、持久化、切页与 `bootstrap.rs` 重连，移除前端独立消费路径 | 多页面、重载、断线后不丢已接管消息，不重复执行不确定任务 |
| P2：编排一致性 | Orchestrator、Hosted、Embedded、Idle 自动唤醒、LoneWolf、Promote | 停止不误伤独立任务，旧计划不能复活；依赖的上游级联能力未验证前不判通过 |
| P3：上游可靠性 | 锁交接、可取消初始化、进程回收、幂等与能力协商；另跟踪启动探测耗时 | 真实 Worker 与 Pi ACP 异常测试通过，无永久占锁或误杀；旧 Worker 安全降级 |

每阶段先写失败用例，再验证修复。队列所有权切换必须一次完成，同一请求不能同时留在 UI 与宿主两侧。回退时保留待确认记录，不把未知请求降级为新消息。

## 9. 回归矩阵

| 编号 | 场景 | 必须断言 |
|---|---|---|
| T01–T04 | 正常发送；取消 A；取消后立即提交 B；连续提交 B、C | 复用可用原 Session，顺序正确，B/C 各一次，A 不重放 |
| T05–T06 | 连点停止五次；完成与取消同时发生 | 同一目标只收尾一次，保留真实结果，不误取消新回合 |
| T07–T09 | 启动、审批、工具执行期间取消 | 无迟发 Prompt，无悬空审批，工具和进程受控收尾 |
| T10–T12 | 取消时断线、切会话、A 的终态晚于 B 到达 | 意图和游标恢复；B 的流、Token、审批与状态不受影响 |
| T13–T15 | 延迟释放锁、启动响应丢失、启动成功但挂流失败 | 只有明确拒绝可重试；响应未知不重放；挂流失败恢复同一个 Turn |
| T16–T18 | 前景、后台、独立或已 Promote 子任务 | 前景停止，后台及独立任务真实存活；验证 Worker 行为而非只检查 RPC 参数 |
| T19–T22 | LoneWolf 交接中停止、关闭重开、带附件续发、Worker 崩溃 | 无意外续跑；附件引用完整；未知结果需核对，不重放副作用 |
| T23–T25 | 两会话并发、Steer 与 Stop 竞争、连续取消续发 100 轮 | 会话间不阻塞，同一 Session 无重叠执行，无重复请求、永久 Busy 或持续资源增长 |

**验证层次**：

- `crates/ewe-core/src/agent/{tests,module,streams}.rs`、`orchestrator.rs`：可控 Bridge、事件乱序、重复终态、取消期间抢占和权威状态核对。运行 `cargo test -p ewe-core -p ewe-bridges`。
- `tests/worker_lifecycle.rs`：扩展现有 ACP 夹具与 `prompt_invocations`，用可控信号延迟取消、丢响应、断流和重连。核对 Session ID、实际 Prompt 次数和顺序，不用固定睡眠断言成功。在支持该夹具的平台运行 `cargo test --test worker_lifecycle`。
- 默认工作台按 [界面验收指引](../../defaults/AGENTS.md) 检查桌面与 Web 的停止、排队、移除、切页、重载和错误文案。取消中显示“正在停止当前任务”，待发显示“上一轮停止后发送”，异常显示“执行结果待确认”；不把正常取消显示为红色 RPC 错误。
- 真实 Windows Worker + Pi ACP：验证冷启动、带 MCP 的正常对话、取消后立即续发、旧进程清理与上下文延续。用无副作用任务和隔离目录，保存脱敏事件时序。`--mock`、单次握手或仅编译通过均不能替代此项。
