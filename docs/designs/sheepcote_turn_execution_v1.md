# Sheepcote 并行改造规格：Turn Execution v1

**协议定稿，分阶段验证。** 本文是 ewe 与 Sheepcote 之间的协议与验收基线，不是当前 Worker 能力声明。业务裁决见 [TurnScheduler](turn_scheduler_design.md)，可执行测试的输入与预期见 [共享向量](turn_execution_v1_cases.json)。ewe 的 `Cargo.lock` 将五个 Sheepcote Git 依赖配对到 0.2.4 / [`beaa1ec82dc3b528295a932540d1b405e0c53d44`](https://github.com/maojiaxing/sheepcote/tree/beaa1ec82dc3b528295a932540d1b405e0c53d44)。[上游任务记录](https://github.com/maojiaxing/sheepcote/blob/beaa1ec82dc3b528295a932540d1b405e0c53d44/docs/designs/turn_execution_v1_tasks.md)划分了 SC0–SC7 的交付边界：Worker 独立测试与 ewe 产品验收分开，集成、真实 Pi、跨设备及长稳由 ewe 验证。当前证据和缺口见 [版本配对与本轮证据](turn_scheduler_design.md#81-版本配对与本轮证据)。下文 `crates/…` 均相对 Sheepcote 仓库，除非标明 ewe。

## 1. 分界与开工顺序

- **ewe**：唯一用户队列，Thread / Run / 等待批次、Stop 范围、派生预算、决策与审批 UI、LoneWolf 检查点、重试决策、旧域隔离。内部保存 `(domainId, runId, runGeneration, stepId, attempt) → operationId → (machineId, workerStoreId, sessionId, turnId)`；业务 ID 不作为 Worker 权限依据。
- **Sheepcote**：鉴权、签发控制权、操作收据、Session 与工作区互斥、受控审批、执行与进程回收、结果与释放事实、查询和重放。Worker 不解析 Bot、Thread、Run、Epoch、子任务树或用户意图；不排 Prompt 队列、不自动重试模型、不按父 Session 广播取消。保留既有 Profile、目录、深度、工具、MCP、访问上限等限制；委派凭证只可收紧，不把移除级联当作移除约束。
- **共用边界**：只新增 `agent.exec.*`，方法名和 JSON 字段采用 snake_case。不要在旧 `agent.turn_steer`、`cascade_cancel` 或 `session_detach_parent` 上叠加新语义。受管 Session 不允许经旧写接口、Session 流控制帧或其他传输绕过控制权；旧客户端即使保留也不得绕过同一工作区互斥。能力不足明确拒绝，不降级到旧路径。

| 包 / 负责方 | 落点与交付 | 依赖 / 可独立验证 |
|---|---|---|
| SC0 协议 | `sheepcote-proto/src/{methods/agent.rs,methods/events.rs,rpc.rs,openrpc.rs}`：下文 DTO、错误详情、能力与 OpenRPC；提供可固定依赖的提交号 | 立即开工，与 ewe E2 各自读向量做编解码 |
| SC1 控制与路由 | `sheepcote-runtime/src/services/router.rs`：本机、Cloud 转发、内部 Worker 入口统一认证主体、目标、租约与错误；拒绝旧控制帧 | 先用内存收据桩，接 SC0；Cloud 路由不重新签发身份或代次 |
| SC2 收据与恢复 | `sheepcote-runtime/src/local_sessions.rs` 及执行记录存储：存储实例、原子去重、取消先到、启动阶段、事件、回执确认与 GC | 与 SC1/3 并行，先测重启、并发重复与故障注入 |
| SC3 执行与释放 | `sheepcote-runtime/src/harness/{mod.rs,manager.rs}`：统一 Start/Cancel 入口、独占和并发许可、收尾与释放、去掉受管会话内部队列 | 用假 Harness 打乱结束与释放，接 SC2；不依赖真实 ACP |
| SC4 ACP 与资源 | `harness/acp/{mod.rs,codec.rs,pool.rs}`、`harness/permission.rs`（相对 runtime `src/`）：取消覆盖初始化到清理、进程树、写入许可、权限与输入证据 | 立即用可控 ACP 夹具做阶段屏障；与 SC3 约定退出证据 |
| SC5 订阅与对账 | `sheepcote-runtime/src/harness/event_log.rs`、Session 快照和路由：只读多订阅、流缺口、待审批、释放与未结算清单 | 接 SC0/2；模拟乱序、缓冲淘汰与重连 |
| SC6 本地验收 | `sheepcote-runtime/tests/agent_harness_acp.rs` 及专用契约测试：执行 §6；交付真实 Worker 构建号、平台能力表与事件轨迹 | SC1–5 本机路径；与 ewe E1/E2 联调 P0、P1 |
| SC7 Cloud 与长稳 | `sheepcote-runtime/tests/cloud_worker_architecture.rs` 及 ACP 跨机夹具：同向量跑 Cloud、断网切换与长稳 | 本机契约通过后验收，转发开发可并行；P3 门槛 |

同文件只设一名集成者：SC1 合并路由，SC3 合并 Harness 入口，SC2 管持久事务与事件提交；其他包提供独立模块和测试。**最小联调切片**：SC0 → 本机 SC1–5 的发现、控制、打开、Start、Cancel、查询、释放 → SC6 的 A 停止后 B 续发。E1/E2 同时用假 Worker；E3 基于运行时命令快照做策略，不直接调用 Worker。不要等 Cloud 或所有 UI 完成才验证真实 ACP。

## 2. SC0 / SC1：线协议与控制权

沿用 JSON-RPC 2.0；传输 `id` 只关联本次响应。版本 `protocol = "turn_execution_v1"`。下表省略 `agent.exec.` 前缀。新实体 ID 使用随机 UUID v4（规范小写带连字符，无前缀）；平台已有 `machine_id`、Profile 和原生 ID 是不透明字符串。计数器为无符号十进制字符串；时长为整数毫秒。缺失可选字段表示没有证据，不能推导成功。

| 方法 | params | result |
|---|---|---|
| `capabilities` | `machine_id, profile_id` | `protocol, machine_id, worker_store_id, features[], lease_ms, window_ms`。逐设备/Profile 返回，不可用能力不得宣称支持 |
| `control_acquire` | `machine_id, worker_store_id, domain_id, runtime_id, request_id` | `control_generation, lease_ms, window_id, window_ms`。`runtime_id` 每次运行时启动重新生成，`request_id` 仅用于本次握手去重 |
| `control_renew` | `scope, request_id` | `lease_ms, window_id, window_ms`；新窗口只用于新操作，不延长旧窗口 |
| `control_release` | `scope, request_id` | `released` 布尔值；同一释放请求幂等，不释放后来者 |

`scope` 必填：`{machine_id, worker_store_id, domain_id, runtime_id, control_generation}`。认证主体取自可信传输，不取自自报字段。Local IPC 与 Cloud 须将同一已授权控制者映射到同一稳定主体；无法证明映射时拒绝切路写入。Cloud 校验 ACL 后透传到指定 Worker；不得用缓存的成功答复、Cloud 本地 Session 摘要替代 Worker 收据。

- 认证所有者是域的固定拥有者，不是当前操作的窗口用户；同域协作者经授权后共享同一控制归属。Worker 按 `(认证所有者, domain_id, machine_id, worker_store_id)` 串行授予单个 Runtime 控制权。域须有经认证的授权绑定，不凭 UUID 认领；不同域可并存，但共享实际资源仲裁。同一有效握手重复返回原结果，不续期；其他活跃持有者得到 `control_conflict`。首版无强抢。过期握手 ID 不可用来重新授予控制权，需重新发起握手。控制连接须绑定持有者身份，不能只比较客户端给出的数字。
- 代次由 Worker 持久递增，重新授予前失效旧代次；重启时关闭旧租约及窗口，接管前先恢复执行占用。`worker_store_id` 在收据库初始化时生成，重启保留，重建更换。失效的控制者不能启动、批准、取消或释放。新持有者对同域旧执行可查询、定向停止，不能换代重发原 Start。
- 初始租约 30 s，客户端每 10 s 续租，投递窗口最长 30 s 且不超签发时租约剩余时间；Worker 用单调时钟判断，客户端用返回的剩余时长预留传输余量。续租响应丢失可重试同一握手 ID，不延长已签发窗口；租约失效立即禁止新副作用，不假定在途进程退出。交权不触发重启或杀进程。时长可由 Worker 调整，续租间隔取实际租期的 1/3。
- 基础能力集合为 `control, durable_receipts, cancel_by_start, release_evidence, replay, managed_session`；需要写入、硬只读、审批时另要求 `workspace_exclusion, enforced_read_only, scoped_approval` 中的对应项。`parallel_sessions, input_ack, in_place_model, in_place_effort` 为独立可选能力。Cloud 只能收窄。缺少所需能力在创建执行前拒绝。

## 3. SC2 / SC3：操作、收据与取消

所有业务写入 params 均为 `{scope, window_id, operation_id, ...下表字段}`；每个动作独立 `operation_id`。`request_id`（握手）、`operation_id`（执行动作）和 `start_id`（某次 Start 的 operation_id）不可混用。读请求只需 `scope` 与表中字段。`binding = {session_id, binding_generation}` 由 Worker 在打开时返回；不是控制代次。

| 方法 | 附加字段 | 成功结果 `value` |
|---|---|---|
| `session_open` | `profile_id, cwd, extra_dirs[], access, mcp_servers[]`，可选 `model` | `binding, effective_profile_id, effective_cwd, effective_access, healthy`；准备上下文但不发 Prompt。用户指定的目录、设备或配置不可静默变更 |
| `session_close` | `binding` | `closed: true`，活跃占用返回冲突；不是 Stop 的替代品 |
| `start` | `binding, prompt[], access, approval_mode`；可选 `model, effort, permission_timeout_ms` | `start_id, binding, turn_id, effective_access`；`accepted` 后真实 ID 固定，不提供 queued / steer 隐式替换 |
| `cancel` | `target_start_id, reason`；已知时附 `binding` | `target_start_id, disposition, reason?`，其中 `disposition` 为 `prevented / requested / already_finished`。请求的 `reason` 为 `user_stop / superseded / parent_stop / handoff / timeout / shutdown / emergency`，只标识来源，不触发级联 |
| `permission_reply` | `start_id, turn_id, permission_id, permission_revision, decision` | `permission_id, disposition` 为 `allowed / denied`，只消费一次；`decision` 取 `allow / deny` |
| `ack` | `target_operation_id` | `acknowledged: true`；幂等确认已持久消费最终结果，ack 自身不再要求 ack |

`prompt`、`access`、`approval_mode`、MCP 项沿用 `sheepcote-proto` 的 `AgentPromptBlock`、`AgentAccessLevel`、`ApprovalMode`、`McpServerSpec`。MCP 配置通过原有可信通道传递，不明文持久化或写日志。`session_open` 只登记 Session 和访问上限，不启动 ACP 或执行工具，不代表后续 Turn 获得写权限。进程启动及 ACP Session 初始化推迟到可定向取消的 Start。已失效的暂存 Session 由运行时查原打开收据后定向关闭。配置切换不支持时返回 `unsupported`；不能假装原位生效。

ewe 受管 Session 默认只读、无会话 MCP。显式 Workspace 要求相应能力、受信 Profile 和唯一写端。调度库只记录名称和非秘密上下文指纹；宿主负责解析 MCP、绑定工具与权限范围、撤销失效凭据。Open 与 Start 前对照实时授权，原地变更权限或换工具不能继续沿用旧绑定。当前验证使用本机 Worker 与 Python ACP 夹具，不是 SC6 真实 Pi 验收。

**业务写入返回收据** `{operation_id, status, value}`。`status=accepted` 表示 Start 已获得执行权，不证明 Prompt 已发；其余写入 `status=committed` 表示本动作的决定已提交（取消请求已登记不等于执行已退出）。拒绝通过 §5 的错误返回。`get_operation` 查询返回 `{operation_id, status, value, execution?}`，并支持 `status=rejected`（`value` 为拒绝详情）及 `status=prevented`（目标 Start 先被禁止，`value={start_id, reason?}`）。Start 的初始收据不因执行结束变成另一次接受；最新结果放在 `execution`。

旧 Cancel / Prevented 记录可以缺少 `reason`；缺失不证明是紧急停止。新 Cancel 响应须匹配操作 ID、目标 Start 和所返回的来源。`execution.cancel_reason` 是首次实际取消的来源，可与后来针对同一 Start 的 Cancel 收据不同。`already_finished` 仍可持久记录 `emergency` 而不产生新执行事件；ewe 重启先核对完整 `list_unsettled`，使匹配的自动计划失效，不能据此把已完成的 Turn 改写为取消，也不能据此推断释放。

### 3.1 原子边界与崩溃

1. 验证认证主体、scope、有效窗口和权限；按 `(worker_store_id, 认证所有者, domain_id, operation_id)` 唯一。对规范化后的方法和业务字段（包括绑定、Prompt 及权限，不含传输 ID）比较内容摘要；已绑定的操作还要匹配原始控制代次与投递窗口。相同操作返回同一决定，不同内容或改绑拒绝。查询历史只看当前授权，不要求旧窗口仍有效。
2. 同一目标 Start 的创建和禁止记录必须在同一串行化边界裁决。**Cancel 先到**：持久写入目标禁止记录与取消收据，即使尚不知道 Session；后到的 Start 返回 `start_prevented`，不打开 ACP。**Start 先到**：先原子提交执行占用、真实 Turn、初始收据及可查询阶段，再调用 ACP。取消先持久记录目标与来源，再通知执行者。绑定不匹配不产生取消。重复取消不再次启动清理。
3. Start 已接受但未发 Prompt 时检查禁止/取消标记；在外部调用前先持久标注 `invoking`。取消与进入调用窗口共用同一控制点，先取消则不发，先进入则视为可能已发。崩溃后不得把 `invoking` 回退成可启动。能够证明尚未调用的中断也先结算原操作，由 ewe 决定是否新尝试。`session_open`、工具和审批同样保护外部调用窗口；失败要保留已创建资源的归属。
4. 终态、释放、取消来源、审批状态和控制事件与对应状态变化同事务持久化；实际进程等待不持数据库锁。Worker 启动先恢复持久占用并核实残留进程，再开放有冲突的资源。无法证明退出则标记 `unknown`，不清锁放行。

### 3.2 回收与失效

- 原始写请求只在**原始窗口**有效；过期先拒绝，再按当前 scope 查询旧收据。窗口由 Worker 签发且不可回拨或复用。运行时发件箱首次绑定窗口后不可改写；Start 过期且结果不明时，先查收据；已接管则续接或按停止意图取消，查不到时用新的定向 Cancel 禁止迟到启动并核对。其他写操作只查原收据，不凭 `not_found` 新建尝试。
- 仅当执行及外部效果已结算、已获消费确认、旧投递不再有效时才可压缩收据。禁止记录、已拒绝 ID 与已完成操作至少保留不可重用的轻量标记（ID、摘要、原窗口、结论），直到域明确退役且所有控制权失效，避免旧 ID 被换窗口当成新操作。未接收过的目标禁止记录按目标 ID 拒绝任何改绑。已压缩时返回 `receipt_retired` 而非 `not_found`。未知执行、未决审批、未释放资源不得按时间自动删除。
- `ack` 的调用方必须先持久提交终态与释放事实，其他写操作则提交其最终决定。未结算时拒绝提前 ack。紧急停止在运行时库不可写时仍可由当前获权方提交；Worker 自身无法持久记录时可尽力定向制止，但必须报 `storage_unavailable / unknown`，不得宣称可靠接管。

ewe 只在原 Start 尚未绑定 Turn、原窗口保守上界（收到授权时刻加窗口时长）已过或控制代次已被替代，且此后查询原操作得到 `not_found / unknown` 时，才为该 Start 登记一次 `timeout` Cancel。续租换窗口、清单遗漏、`inspect_session` 未找到都不够。Cancel 本身不是释放证据；只有匹配的 `prevented` 或持久未启动拒绝才可证明未启动。

ewe 对紧急 Cancel 采用更保守的确认顺序：完整清单中的已提交紧急 Cancel 可按原 ID 关联本地 Start，不补造原投递窗口。先持久记录停止意图和待确认操作，再独立核对目标 Start。已证实未启动，或执行已结束、释放、效果明确且输出消费到末序号，才允许发送该 Cancel 的 ACK。对已执行的 Start，普通 ACK 与关联紧急 Cancel 的 ACK 均须等 `cursor = final_seq`。`recovery_seq` 不是末序号；已领取的 ACK 只查原操作，不重发，也不解锁另一份 ACK。已结束、已释放但效果未知时，ewe 的版本化 `ReviewAndStop` 只记录本地复核并停止 Run，不修改 `execution.effects`，不确认该 Start 或其紧急 Cancel。未释放的孤儿进程不适用此命令。

## 4. SC4 / SC5：执行、订阅与核对

| 读方法 | 附加字段 | result |
|---|---|---|
| `get_operation` | `operation_id` | §3 收据；未找到或已压缩按 §5 处理 |
| `inspect_session` | `binding` | `binding, healthy, effective_profile_id, effective_cwd, effective_access, active_start_id?, execution?, pending_permissions[], cursor` |
| `list_unsettled` | 可选 `page_token` | `items[]`（收据及未释放、未确认、紧急停止的关联事实）、`snapshot_cursor, next_page_token?`。固定快照分页，页令牌失效重新取全量；分页失败不表示为空 |
| `watch` | `after_cursor` | `channel`，沿现有 framed stream 返回该主体与域的控制事件。先接快照再续流；游标越界返回 `cursor_gap` 重取快照 |
| `output_attach` | `start_id, after_seq` | `channel, earliest_seq, last_seq, truncated`，只读增量可截断。重挂不抢占其他订阅，断开不取消执行 |

`execution` 至少含 `start_id, binding, turn_id, phase, cancel_requested, released, effects, last_seq`；`phase=preparing / invoking / running / waiting_permission / finished / unknown`，`effects=none / confirmed / unknown`。已知时附 `cancel_reason, stop_reason, input_ack`；`stop_reason=completed / cancelled / superseded / failed / interrupted`，诊断与原因分开。`input_ack=true` 只表示后端确认输入送达。若有真实用量，附 `usage={input_tokens,output_tokens,context_tokens?,context_limit?}`（计数器字符串，累计值按执行去重）；不可观测时缺省而非填零。仅收到末个输出、连接中断或进程存活不能推导终态。

`output_attach` 的下行 Data 为 [`ExecOutputFrame`](https://github.com/maojiaxing/sheepcote/blob/beaa1ec82dc3b528295a932540d1b405e0c53d44/crates/sheepcote-proto/src/methods/agent/exec.rs)：`{seq, timestamp_ms, scope_tool_call_id?, scope_session_id?, event}`。`seq` 是十进制字符串，不是旧 `turn_attach` 的 JSON 数字；`timestamp_ms` 是整数，`event` 为 `AgentTurnStreamEvent`。ewe 仅把无子作用域的助手 `text_delta` 写入根文本，其余合法事件仍推进游标。截断可见，缺口不补发 Prompt，末游标未到不确认消费。

**崩溃后的输出水位**：Worker 未保留日志且无法证明尾部完整时，`after_seq = last_seq` 也返回 `truncated=true`；超过可用水位则返回 `details.reason=cursor_gap, outcome=unknown`，不能只看通用冲突码。ewe 调度库 v14 对 `interrupted` 先保存 `recovery_seq`；游标追平后（包括原本相等或为零）须在收据之后重新挂载，仅同水位且未截断的响应可确定 `final_seq`。若水位回退或等水位仍截断，保留本地文本和游标，标记截断、阻塞，不发新的双 ACK。非中断终态仍拒绝水位回退。

输出挂载或流关闭的 `cursor_gap` 只标记缺口并加速已有且未耗尽的原 `start_id` 核对，不改变执行、释放或效果，不重投 Prompt。它与 `watch` 的控制游标缺口不同。

ewe 重启即使有控制游标也先核对完整固定清单，再从原游标续流。清单不含已确认项，缺项不证明操作未执行；普通项只能提示核对。除上述紧急 Cancel 外，清单出现未在本域为该 Worker 领取的操作、收据冲突或快照游标回退，均停止自动派发，不推进游标或确认未知操作。详见[本地接管与回滚边界](turn_scheduler_design.md#8-实施顺序与取舍)。

ewe 复用上游 `ExecPhase / ExecUsage / ExecErrorReason / ExecOutcome`。按 Start 的终态用量一次扣减输入和输出 token；上下文计数只展示，不从余额重复扣减。可选的单 Run 预算只约束后继派发和安全暂停，不是 Worker 单次调用硬限额。

控制事件 `{worker_store_id, domain_id, cursor, kind, payload}`，游标在该存储实例、主体、域内连续递增，重复按完整范围与游标去重；输出 `seq` 仅属于该执行。`kind` 为 `execution_changed / permission_changed / turn_finished / execution_released`；执行类 payload 为完整 `execution`，审批类为 `{start_id, turn_id, permission_id, permission_revision, state, expires_at_ms, tool_summary}`，`state=pending / allowed / denied / revoked / expired`，时间为 Unix 毫秒。拒绝过期、重复相反答案或参数已变的审批。批准与取消共享最终执行许可检查，已进入调用窗口的工具标记待核对。

- `turn_finished` 表示结果已记录；`execution_released` 仅在该执行的受管进程树不再写入、占用和许可按 **start_id** 条件解除后发布。健康 ACP 池连接可复用，不要求父进程退出。两事实允许跨查询与订阅乱序，不可用旧释放清空新占用。读取不到控制事实不重跑 Prompt。
- Session、工作区写入范围、共享 Git 元数据和模型额度一次尝试取得，失败释放本次临时预留。按真实目录和工作树身份识别重叠写入，不按域、URI 拼写或 Session 分区。受控写入持有到工具和后代进程退出；无法证明独占、硬只读或唯一写端时拒绝相应模式。不同工作树的非共享写入可并行。
- 普通 ACP（legacy）也参与互斥。`read_only` 不保证硬隔离；不同 Session 即使是父子，目录重叠或 worktree 共享 Git 元数据也会冲突。空闲热连接仍可持有占用，只能由原 Session 在相同范围和启动参数下直接复用。并行须选已授权且范围及 Git 元数据独立的目录，不强制回收后台任务。
- 受管 Start 内的进程启动、initialize、new/resume/load、MCP、模型设置、Prompt、审批、工具与清理各阶段可取消且有截止时间。先协作取消，再按已配置宽限期隔离并回收归属明确的异常进程树；覆盖 Unix 进程组与 Windows launcher / Node / MCP 子进程。不可仅丢弃 Future、按名称杀进程或超时强制释放。无法证明受控时报告 `unknown`，隔离占用。

## 5. 错误裁决

沿用 `RpcError.code/message` 和 `data.kind/retryable/retry_after_ms/details`。`details` 必含 `reason, outcome`，已知时附 `operation_id, target_start_id`。`outcome` 指**本次目标操作**的执行证据，不是传输成功与否。缺失结构化证据、超时、Cloud 转发不明一律按 `unknown`。`retryable` 仅供提示，不能单独触发重发。

| `details.reason` | `outcome` 与处理 |
|---|---|
| `session_busy / workspace_busy / capacity` | 仅受管 Start 有匹配原 ID 的持久 `not_started` 拒绝时，才允许用新 ID 重试。采纳可重试错误的正数 `retry_after_ms`，否则按 500/1000/2000 ms 退避，最多三次。不得重放原拒绝 ID |
| `start_prevented` | `not_started`，已取消目标终止，绝不自动重试 |
| `invalid_spec / access_denied / unsupported / binding_conflict / permission_stale` | 明确从未接受的操作才报 `not_started`；有历史可能性报 `unknown`。不降权绕行、不换目标 |
| `control_conflict / stale_control / store_mismatch / window_expired / operation_conflict` | `unknown`，不执行本次请求；不能据此否定历史执行。重获合法控制后查询原目标 |
| `not_found / receipt_retired / cursor_gap / storage_unavailable / execution_unknown` | `unknown`，按对象重新对账。流缺口不改变执行状态；不能因收据缺失发新 Prompt |

普通 `agent.session_open / turn_start / turn_steer` 的 Busy 不是上述持久拒绝。ewe 区分 `workspace_busy` 和一般 `busy`，有效等待时间仅供核对占用。聊天提示未投递，Thread / Subagent 将占用返回调用方，不自动重试，不让父任务持有资源等待子任务。

### 5.1 共享向量执行约定

向量文件每个 case 独立运行，初始为同一测试主体、已打开的空闲 Session、有效控制权与投递窗口。按 `steps` 顺序将 `requests[step.request]` 作为 JSON-RPC 方法与参数，另加传输 ID。`expect` 是返回对象的递归子集断言，不能忽略其中的 ID。假端可固定时钟和 ID；真实端将示例中的设备、域、存储、租约、窗口、会话及代次映射为准备阶段的实际值，首次接受时绑定真实 Turn ID，之后必须相等。每例结束核对夹具实际收到的 `expected_prompt_texts` 序列，再显式清理仍活跃执行。V01–V08 均涉及明确的执行次数或“未执行”断言；V04 中第二次同 ID 的 Busy 是历史拒绝，不是一次新尝试。

| `harness` 屏障（不属于 RPC） | 动作 |
|---|---|
| `prompt_a / prompt_b` | 等待对应 Prompt 首次进入夹具；保留执行直到后续动作。重复请求、查询和清理不能增加计数 |
| `finish_a_hold_release / release_a` | 前者只提交 A 的真实终态（已取消则 cancelled，否则 completed），暂停释放；后者让进程与占用退出并等到释放事实 |
| `replay_a_terminal` | 重放 A 旧事件，断言 B 仍占有同一 Session |
| `replace_controller / expire_window_keep_control` | 前者让旧租约失效并重新授权另一实例，旧请求仍带原 scope；后者已续租但旧窗口过期。错误优先级为存储实例、控制代次、窗口 |
| `rebuild_worker_store` | 在隔离环境初始化新收据库，旧请求保留原存储实例 ID |

## 6. 两仓交付与联调门槛

1. SC0 与 ewe E2 用共享向量独立验证字段、状态与错误；向量是投影断言，不替代完整的 OpenRPC 类型检查。SC1–5 的测试必须能注入时钟、取消屏障、响应丢失、提交前后崩溃和进程未退出。控制权失效、权限和重置在本机即须生效，不等到 Cloud 阶段。
2. Sheepcote 运行 `cargo test -p sheepcote-proto`、`cargo test -p sheepcote-runtime --test agent_harness_acp`、`cargo test -p sheepcote-runtime --test cloud_worker_architecture` 及新增收据单测。保留原有 ACP 权限与进程测试，新增受管路径；旧队列或抢占式 attach 测试不能代替新契约。
3. ewe E1/E2 运行 `cargo test -p ewe-core -p ewe-bridges` 和 [Linux Web 本机受管生命周期回归](turn_scheduler_design.md#81-版本配对与本轮证据)。本轮 Linux / aarch64 库测试（`--lib`）222 项通过，真实 Embedded Worker + Python ACP v2 / stdio MCP 串行 11 项通过，另跑 R02 / D10 定向注入 WAL 与 redb 的 `ENOSPC` 写错误 4 项通过。上述结果不含真实 Pi；私有文件系统实际写满仅有历史记录，仍需单独验收。SC6 联调记录两仓提交、平台、实际能力、同一 Session 的 A/B 事件序列、真实 Prompt 与文件写入次数、进程树和许可释放；SC7 加入 Cloud 断线切回本机、旧控制者迟到和跨路由查询。不得用 Mock 代替真实 Worker + Pi ACP。
4. 交付顺序：SC0 类型与向量通过 → 锁定上游提交进行隔离联调 → ewe 本地 SC6 真实后端验收后再决定生产切换 → P2 两种策略验收 → SC7 后才声明远程支持。更新锁文件只确定版本配对，不等于启用受管执行。正文、附件、凭据与完整命令行不进入联调日志。
