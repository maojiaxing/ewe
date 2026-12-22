export type AgentMessageRole = "user" | "assistant" | "system";

/** 会话工作台归属：普通对话（`chat`）与 Studio 编排（`studio`）。 */
export type SessionScope = "chat" | "studio";

/**
 * 判断会话是否归属 Studio 工作台：显式 `scope` 优先；存量无 `scope` 时按
 * `parent_conversation_id` / `subagent_origin` / `role_label` / ewe 系 `active_bot_tag`
 * 兜底，并沿 `allSessions` 中的父链向上追溯（防环上限 16 层）。
 */
export function isStudioSession(
  conv: Conversation | null | undefined,
  allSessions?: readonly Conversation[],
): boolean;

/** 返回会话的有效工作台归属（判定逻辑与后端 `effective_scope` 完全对齐）。 */
export function sessionScopeOf(
  conv: Conversation | null | undefined,
  allSessions?: readonly Conversation[],
): SessionScope;

/** 按工作台归属过滤会话列表（显式 `scope` 优先，其余按存量标记兜底判定）。 */
export function filterSessionsByScope(
  sessions: readonly Conversation[],
  scope: SessionScope,
): Conversation[];

export type SystemNoticeLevel = "info" | "warning" | "error";

export type AgentTurnState =
  | "idle"
  | "running"
  | "waiting_permission"
  | "completed"
  | "cancelled"
  | "failed"
  | "unknown";

export interface ToolSubstep {
  label: string;
  status?: string;
  duration?: string | null;
  timestamp?: string | null;
}

export interface ToolStep {
  id?: string | null;
  kind?: string;
  label: string;
  target?: string | null;
  meta?: string | null;
  command?: string | null;
  output?: string | null;
  detail?: string;
  status?: string;
  started_at?: number | null;
  duration_ms?: number | null;
  substeps?: ToolSubstep[];
  child_conversation_id?: string | null;
}

export type SubagentOrigin =
  | {
      kind: "embedded_readonly";
      parent_turn_id: string;
      parent_tool_call_id?: string | null;
      native_session_id?: string | null;
      description?: string | null;
      cwd?: string | null;
      can_cancel?: boolean;
      error_message?: string | null;
      background?: boolean;
      background_agent_id?: string | null;
    }
  | {
      kind: "hosted";
      parent_tool_call_id?: string | null;
    };

export interface SessionMessageMeta {
  direction: "incoming" | "outgoing" | string;
  sender_session_id?: string | null;
  recipient_session_id?: string | null;
  peer_conversation_id?: string | null;
  peer_title?: string | null;
}

export interface ChatMessage {
  id: string;
  role: AgentMessageRole;
  level?: SystemNoticeLevel | null;
  content: string;
  thinking?: string | null;
  thinking_duration_ms?: number | null;
  bot_tag?: string | null;
  turn_id?: string | null;
  steps?: ToolStep[];
  /** 随消息附带的文件附件（宿主已落盘的路径引用）。
   */
  attachments?: ChatAttachment[];
  /** 会话间消息元信息（ACP `session_message`）。 */
  session_message?: SessionMessageMeta | null;
}

export interface ChatAttachment {
  path: string;
  mime_type?: string | null;
  name?: string | null;
  size?: number;
}

export interface PendingPermission {
  request_id: string;
  conversation_id?: string;
  turn_id?: string;
  channel?: number;
  summary: string;
  options?: string[];
}

export interface AgentModelOption {
  model_id: string;
  name: string;
  description?: string | null;
}

export interface AgentEffortOption {
  value: string;
  name: string;
  description?: string | null;
}

export interface ResolvedModelProvenance {
  familyId?: string | null;
  profileId?: string | null;
  resolvedModelId?: string | null;
  resolvedModelName?: string | null;
  resolvedEffort?: string | null;
  matchedRule?: string | null;
  fellBack?: boolean;
  available?: boolean;
  error?: string | null;
}

export type FallbackRule =
  | string
  | {
      profile?: string | null;
      model: string;
      effort?: string | null;
    };

export interface ModelFamilySpec {
  profile?: string | null;
  model?: string | null;
  effort?: string | null;
  fallbacks?: FallbackRule[];
  select?: "first" | "latest" | null;
  hidden?: boolean;
  color?: string | null;
  description?: string | null;
}

export interface ConversationFamilyOption {
  familyId: string;
  name: string;
  description?: string | null;
  color?: string | null;
  profile?: string | null;
  resolvedProfileId?: string | null;
  resolvedModelId?: string | null;
  resolvedModelName?: string | null;
  effort?: string | null;
  available: boolean;
  fellBack: boolean;
  matchedBy?: string | null;
  error?: string | null;
  hidden: boolean;
  source: "builtin" | "user" | "workspace" | "project";
  isBuiltin: boolean;
  usedByBots: string[];
  spec: ModelFamilySpec;
}

export interface Conversation {
  id: string;
  title?: string;
  updated_at?: number;
  project_id?: string | null;
  /** 会话工作台归属（存量历史会话可能缺失，缺失时按存量标记兜底判定）。 */
  scope?: SessionScope | null;
  active_bot_tag?: string | null;
  model_family?: string | null;
  pinned_model?: string | null;
  effort_override?: string | null;
  last_model_provenance?: ResolvedModelProvenance | null;
  model?: string | null;
  available_models?: AgentModelOption[];
  effort?: string | null;
  available_efforts?: AgentEffortOption[];
  permission_mode?: string;
  branch?: string | null;
  context_tokens?: number;
  input_tokens?: number;
  output_tokens?: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  context_window?: number | null;
  tokens_per_sec?: number | null;
  diff_added?: number;
  diff_removed?: number;
  parent_conversation_id?: string | null;
  subagent_origin?: SubagentOrigin | null;
  role_label?: string | null;
  concluded?: boolean;
  turn_state?: AgentTurnState | null;
  awaiting_children_resume?: boolean;
  active_turn_id?: string | null;
  active_channel?: number | null;
  backend_session_id?: string | null;
  machine_id?: string | null;
  profile_id?: string | null;
  cwd?: string | null;
  messages: ChatMessage[];
  pending_permissions: PendingPermission[];
}

export interface AgentState {
  activeConversationId: string;
  conversation: Conversation | null;
  sessions: Conversation[];
}

export interface AgentProfile {
  profile_id: string;
  display_name?: string | null;
  available?: boolean;
  auth_status?: string;
  version?: string | null;
  available_models?: AgentModelOption[] | null;
  [key: string]: unknown;
}

export interface AgentProfilesResponse {
  items: AgentProfile[];
  [key: string]: unknown;
}

export interface AgentSetActiveParams {
  conversationId?: string | null;
  projectId?: string | null;
  /** 新建空白会话时的工作台归属；切到已存在会话时不覆写其已有归属。 */
  scope?: SessionScope;
}

export interface AgentAttachmentInput {
  /** 原始文件名（如 `shot.png`）。
   */
  name?: string;
  /** MIME 类型（如 `image/png`）。
   */
  mimeType?: string;
  /** 文件字节：标准 base64 或 data URL（`data:image/png;base64,…`）。
   */
  data: string;
}

export interface AgentSendParams {
  text: string;
  conversationId?: string;
  projectId?: string;
  machineId?: string;
  profileId?: string;
  cwd?: string;
  botTag?: string;
  model?: string;
  modelFamily?: string;
  effort?: string;
  delivery?: "steer" | "queue";
  /** 归属固化：仅当会话尚未有显式 `scope` 时写入；已有则不覆写。 */
  scope?: SessionScope;
  /** 随消息附带的文件（宿主写盘后经 `local_file` prompt 块透传给 harness）。
   */
  attachments?: AgentAttachmentInput[];
}

export interface AgentSendResult {
  turnId: string;
  conversation: Conversation;
}

export interface AgentUpdateParams {
  conversationId?: string;
  title?: string;
  permissionMode?: string;
  projectId?: string | null;
  botTag?: string | null;
  model?: string | null;
  modelFamily?: string | null;
  pinnedModel?: string | null;
  effort?: string | null;
  effortOverride?: string | null;
  branch?: string;
  machineId?: string | null;
  profileId?: string | null;
  cwd?: string | null;
  parentConversationId?: string | null;
  roleLabel?: string | null;
  concluded?: boolean;
  /** 显式设置会话工作台归属。 */
  scope?: SessionScope | null;
}

export interface AgentUpdateResult {
  conversation: Conversation;
  sessions: Conversation[];
}

export interface AgentDeleteResult {
  deleted: boolean;
  activeConversationId: string;
  conversation: Conversation;
  sessions: Conversation[];
}

export interface AgentApproveParams {
  conversationId?: string;
  requestId: string;
  allow: boolean;
  optionId?: string;
  remember?: boolean;
}

export interface AgentApproveResult {
  ok: boolean;
  resolved: boolean;
}

export interface AgentCancelParams {
  conversationId?: string;
  reason?: string;
}

export interface AgentCancelResult {
  ok: boolean;
  cancelled?: boolean;
  message?: string;
}

export interface AgentProfilesListParams {
  machine?: string;
  machineId?: string;
  refresh?: boolean;
}

export interface AgentClient {
  /** Reactive snapshot of the active conversation and session list. */
  state(): AgentState;
  /** Reactive active conversation id. */
  activeConversationId(): string;
  /** Reactive active conversation, or `null` before initial load. */
  conversation(): Conversation | null;
  /** Reactive list of sessions ordered by most recently updated. */
  sessions(): Conversation[];
  /** Reactive list of discovered agent profiles. */
  profiles(): AgentProfile[];

  /** Subscribe to `v1.agent.changed` state updates. Returns an unsubscribe callback. */
  onChange(listener: (state: AgentState) => void): () => void;
  /** Subscribe to `v1.agent.profiles.changed` updates. Returns an unsubscribe callback. */
  onProfilesChange(listener: (profiles: AgentProfile[]) => void): () => void;

  /** Fetch the current active agent state (`v1.agent.active.get`). */
  getActive(): Promise<AgentState>;
  /** Switch to an existing session or start a new one (`v1.agent.active.set`). */
  setActive(params?: AgentSetActiveParams): Promise<AgentState>;
  /** Fetch a single conversation or all sessions (`v1.agent.history`). */
  history(conversationId: string): Promise<Conversation>;
  history(): Promise<Conversation[]>;
  /** Send a user message to the agent (`v1.agent.send`). */
  send(params: AgentSendParams): Promise<AgentSendResult>;
  /** Steer an in-flight turn with new user input (`v1.agent.steer`). */
  steer(params: AgentSendParams): Promise<AgentSendResult>;
  /** Update conversation metadata such as title, model, effort, cwd, or mode (`v1.agent.update`). */
  update(params: AgentUpdateParams): Promise<AgentUpdateResult>;
  /** Delete a conversation (`v1.agent.delete`). */
  delete(conversationId: string): Promise<AgentDeleteResult>;
  /** Respond to a pending permission request (`v1.agent.approve`). */
  approve(params: AgentApproveParams): Promise<AgentApproveResult>;
  /** Cancel the active turn (`v1.agent.cancel`). */
  cancel(params?: AgentCancelParams): Promise<AgentCancelResult>;
  /** List available agent profiles on the local or target machine (`v1.agent.profiles.list`). */
  listProfiles(params?: AgentProfilesListParams): Promise<AgentProfilesResponse>;
}

/**
 * Typed client for ewe's host agent capabilities (`v1.agent.*`).
 */
export const agent: AgentClient;
