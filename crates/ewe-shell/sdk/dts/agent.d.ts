export type AgentMessageRole = "user" | "assistant" | "system";

/** 会话所属作用域（三值正交：`chat`、`code`、`ewe`）。 */
export type SessionScope = "chat" | "code" | "ewe";

/** 按作用域分槽的活跃会话 ID。 */
export interface ActiveConversationsByScope {
  chat: string;
  code: string;
  ewe: string;
}

/** 判断会话是否归属 `@ewe` 正交元层。 */
export function isEweSession(conv: Conversation | null | undefined): boolean;

/** 判断会话是否归属 Code 工程工作台。 */
export function isCodeSession(conv: Conversation | null | undefined): boolean;

/** 返回会话的有效工作台归属。 */
export function sessionScopeOf(conv: Conversation | null | undefined): SessionScope;

/** 按工作台归属过滤会话列表。 */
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
  | "interrupted"
  | "failed"
  | "unknown";

export type StepLink =
  | { kind: "subagent"; run_id: string }
  | { kind: "thread"; thread_id: string };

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
  link?: StepLink | null;
}

export type ThreadOrigin =
  | { kind: "user" }
  | {
      kind: "spawned";
      parent_thread_id: string;
      parent_tool_call_id?: string | null;
    }
  | {
      kind: "promoted";
      parent_thread_id: string;
      subagent_run_id: string;
    }
  | {
      kind: "handed_off";
      source_thread_id: string;
      source_message_ids?: string[];
    };

export type SubagentCarrier =
  | {
      kind: "hosted";
      backend_session_id: string;
      active_turn_id?: string | null;
      machine_id?: string | null;
      profile_id?: string | null;
      access?: string | null;
      projected_seq?: number;
      active_channel?: number | null;
      history_incomplete?: boolean;
      background?: boolean;
    }
  | {
      kind: "embedded";
      native_session_id?: string | null;
      can_cancel?: boolean;
      background?: boolean;
    };

export interface SubagentUsage {
  input_tokens?: number;
  output_tokens?: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  diff_added?: number;
  diff_removed?: number;
}

export interface SubagentRunSummary {
  id: string;
  parent_turn_id: string;
  parent_tool_call_id?: string | null;
  title: string;
  role_label?: string | null;
  cwd?: string | null;
  carrier: SubagentCarrier;
  state: AgentTurnState;
  model_provenance?: ResolvedModelProvenance | null;
  started_at: number;
  finished_at?: number | null;
  error_message?: string | null;
  summary?: string | null;
  usage?: SubagentUsage | null;
  pending_permissions?: PendingPermission[];
  promoted_thread_id?: string | null;
  transcript_count?: number;
}

export interface SubagentRun extends SubagentRunSummary {
  transcript?: ChatMessage[] | null;
}

export interface SessionMessageMeta {
  direction: "incoming" | "outgoing" | string;
  sender_session_id?: string | null;
  recipient_session_id?: string | null;
  peer_conversation_id?: string | null;
  peer_title?: string | null;
}

export type SlashCommandKind = "builtin" | "skill" | "prompt_command" | "agent_native";

export type SlashCommandSource = "builtin" | "user" | "workspace" | "agent" | "mcp";

export interface AgentCommandOption {
  name: string;
  description?: string;
  input_hint?: string | null;
  kind?: string | null;
  source?: string | null;
  path?: string | null;
}

export interface InvokedSkill {
  name: string;
  source?: string | null;
  path?: string | null;
}

export interface InvokedCommand {
  name: string;
  kind: SlashCommandKind;
  args?: string | null;
}

export interface SlashCommandItem {
  id: string;
  name: string;
  description: string;
  kind: SlashCommandKind;
  source: SlashCommandSource;
  argumentHint?: string | null;
  acceptsArgs?: boolean;
  recommended?: boolean;
  skillPath?: string | null;
  profileId?: string | null;
  nativeSupported?: boolean;
  scopes?: SessionScope[];
}

export interface SlashCommandsListParams {
  conversationId?: string;
  machineId?: string;
  profileId?: string;
  projectId?: string;
  cwd?: string;
  botTag?: string;
  scope?: SessionScope;
  refresh?: boolean;
}

export interface SlashCommandsListResponse {
  items: SlashCommandItem[];
  untrustedWorkspaceSkills?: boolean;
}

export type AgentExecutionMode = "standard" | "lonewolf";

export interface LoneWolfPolicy {
  maxContextTokens: number;
  maxTurnsPerEpoch: number;
  steerGraceSteps: number;
  maxAutoHandoffsPerRun: number;
  maxRetainedEpochs: number;
}

export type LoneWolfHandoffPhase =
  | "working"
  | "handoff_requested"
  | "handoff_writing"
  | "rotating"
  | "resuming"
  | "paused_for_user";

export type HandoffTrigger = "context_limit" | "turn_limit" | "manual";

export type HandoffTaskStatus = "in_progress" | "waiting_user" | "completed";

export interface HandoffRecord {
  epoch: number;
  trigger: HandoffTrigger;
  status: HandoffTaskStatus;
  contextTokensAtHandoff: number;
  stepsAtHandoff: number;
  summary: string;
  fileName: string;
  fallbackGenerated?: boolean;
  createdAtMs: number;
  workspaceDiffHash?: string | null;
  firstNextStep?: string | null;
}

export interface LoneWolfState {
  epoch: number;
  phase: LoneWolfHandoffPhase;
  stepsInEpoch: number;
  stepsSinceHandoffReq?: number;
  autoHandoffChainCount?: number;
  pendingTrigger?: HandoffTrigger | null;
  committedEpoch?: number | null;
  pendingHandoffEpoch?: number | null;
  workspaceFallbackFile?: string | null;
  pauseReason?: string | null;
  epochStartMessageIdx?: number;
  history?: HandoffRecord[];
}

export interface AgentHandoffReadParams {
  conversationId?: string;
  epoch?: number;
}

export interface AgentHandoffReadResult {
  epoch: number;
  fileName: string;
  path: string;
  content: string;
  record?: HandoffRecord | null;
}

export interface AgentHandoffRotateParams {
  conversationId?: string;
}

export interface AgentHandoffRotateResult {
  ok: boolean;
  mode: "steered" | "writing";
  epoch: number;
}

export interface AgentHandoffResumeParams {
  conversationId?: string;
}

export interface AgentHandoffResumeResult {
  ok: boolean;
  turnId: string;
  conversation: Conversation;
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
  attachments?: ChatAttachment[];
  invoked_skills?: InvokedSkill[];
  invoked_command?: InvokedCommand | null;
  session_message?: SessionMessageMeta | null;
  handoff_record?: HandoffRecord | null;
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
  scope?: SessionScope | null;
  thread_type?: string;
  capability_tags?: string[];
  origin?: ThreadOrigin | null;
  active_bot_tag?: string | null;
  execution_mode?: AgentExecutionMode;
  lone_wolf_policy?: LoneWolfPolicy | null;
  lone_wolf_state?: LoneWolfState | null;
  model_family?: string | null;
  pinned_model?: string | null;
  effort_override?: string | null;
  last_model_provenance?: ResolvedModelProvenance | null;
  model?: string | null;
  available_models?: AgentModelOption[];
  effort?: string | null;
  available_efforts?: AgentEffortOption[];
  available_commands?: AgentCommandOption[];
  permission_mode?: string;
  branch?: string | null;
  context_tokens?: number;
  input_tokens?: number;
  output_tokens?: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  context_window?: number | null;
  diff_added?: number;
  diff_removed?: number;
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
  subagent_runs?: SubagentRunSummary[];
}

export interface UiContextSnapshot {
  workspaceMode?: "chat" | "code" | "ewe";
  activeSurface?: string;
  activePanelId?: string | null;
  layoutSlots?: string[];
  recentErrors?: string[];
  extensionRevisions?: Record<string, string>;
}

export interface AgentState {
  activeConversationId: string;
  activeByScope: ActiveConversationsByScope;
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
  scope?: SessionScope;
  threadType?: string;
  botTag?: string | null;
}

export interface AgentAttachmentInput {
  name?: string;
  mimeType?: string;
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
  scope?: SessionScope;
  threadType?: string;
  attachments?: AgentAttachmentInput[];
  skills?: InvokedSkill[];
  command?: InvokedCommand;
  uiContext?: UiContextSnapshot;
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
  concluded?: boolean;
  scope?: SessionScope | null;
  threadType?: string | null;
  loneWolfPolicy?: Partial<LoneWolfPolicy> | null;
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

export interface AgentSubagentGetParams {
  conversationId: string;
  runId: string;
}

export interface AgentSubagentCancelParams {
  conversationId: string;
  runId: string;
  reason?: string;
}

export interface AgentSubagentApproveParams {
  conversationId: string;
  runId: string;
  requestId: string;
  allow: boolean;
  optionId?: string;
  remember?: boolean;
}

export interface AgentSubagentPromoteParams {
  conversationId: string;
  runId: string;
}

export interface SubagentChangeEvent {
  conversationId: string;
  runId: string;
  run?: SubagentRun | null;
}

export interface AgentProfilesListParams {
  machine?: string;
  machineId?: string;
  refresh?: boolean;
}

export interface AgentClient {
  state(): AgentState;
  activeConversationId(): string;
  activeByScope(): ActiveConversationsByScope;
  activeConversationIdForScope(scope: SessionScope): string;
  conversation(): Conversation | null;
  conversationForScope(scope: SessionScope): Conversation | null;
  sessions(): Conversation[];
  profiles(): AgentProfile[];

  onChange(listener: (state: AgentState) => void): () => void;
  onProfilesChange(listener: (profiles: AgentProfile[]) => void): () => void;
  onSubagentChange(listener: (ev: SubagentChangeEvent) => void): () => void;

  getActive(): Promise<AgentState>;
  setActive(params?: AgentSetActiveParams): Promise<AgentState>;
  history(conversationId: string): Promise<Conversation>;
  history(): Promise<Conversation[]>;
  send(params: AgentSendParams): Promise<AgentSendResult>;
  steer(params: AgentSendParams): Promise<AgentSendResult>;
  update(params: AgentUpdateParams): Promise<AgentUpdateResult>;
  delete(conversationId: string): Promise<AgentDeleteResult>;
  approve(params: AgentApproveParams): Promise<AgentApproveResult>;
  cancel(params?: AgentCancelParams): Promise<AgentCancelResult>;
  getSubagent(params: AgentSubagentGetParams): Promise<SubagentRun>;
  cancelSubagent(params: AgentSubagentCancelParams): Promise<AgentCancelResult>;
  approveSubagent(params: AgentSubagentApproveParams): Promise<AgentApproveResult>;
  promoteSubagent(params: AgentSubagentPromoteParams): Promise<AgentState>;
  listProfiles(params?: AgentProfilesListParams): Promise<AgentProfilesResponse>;
  listCommands(params?: SlashCommandsListParams): Promise<SlashCommandsListResponse>;
  handoffRead(params?: AgentHandoffReadParams): Promise<AgentHandoffReadResult>;
  handoffRotate(params?: AgentHandoffRotateParams): Promise<AgentHandoffRotateResult>;
  handoffResume(params?: AgentHandoffResumeParams): Promise<AgentHandoffResumeResult>;
}

/**
 * Typed client for ewe's host agent capabilities (`v1.agent.*`).
 */
export const agent: AgentClient;
