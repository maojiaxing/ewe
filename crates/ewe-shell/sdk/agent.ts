import { host, signal } from "nsh";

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
export function isEweSession(conv: Conversation | null | undefined): boolean {
  return sessionScopeOf(conv) === "ewe";
}

/** 判断会话是否归属 Code 工程工作台。 */
export function isCodeSession(conv: Conversation | null | undefined): boolean {
  return sessionScopeOf(conv) === "code";
}

/** 返回会话的有效工作台归属。 */
export function sessionScopeOf(conv: Conversation | null | undefined): SessionScope {
  if (!conv) return "chat";
  if (conv.scope === "code") return "code";
  if (conv.scope === "ewe") return "ewe";
  return "chat";
}

/** 按工作台归属过滤会话列表。 */
export function filterSessionsByScope(
  sessions: readonly Conversation[],
  scope: SessionScope,
): Conversation[] {
  return sessions.filter((s) => sessionScopeOf(s) === scope);
}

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
}

const stateSignal = signal<AgentState>({
  activeConversationId: "",
  activeByScope: { chat: "session-1", code: "session-code-1", ewe: "session-ewe-1" },
  conversation: null,
  sessions: [],
});
const profilesSignal = signal<AgentProfile[]>([]);

const stateListeners = new Set<(state: AgentState) => void>();
const profileListeners = new Set<(profiles: AgentProfile[]) => void>();
const subagentListeners = new Set<(ev: SubagentChangeEvent) => void>();

let stateSubscribed = false;
let stateFetched = false;
let profilesSubscribed = false;
let subagentSubscribed = false;

function normalizeAgentState(raw: any): AgentState | null {
  if (!raw || typeof raw !== "object") return null;
  const prev = stateSignal();
  const activeConversationId =
    typeof raw.activeConversationId === "string"
      ? raw.activeConversationId
      : typeof raw.conversation?.id === "string"
        ? raw.conversation.id
        : prev.activeConversationId;
  const rawByScope = raw.activeByScope;
  const activeByScope: ActiveConversationsByScope =
    rawByScope && typeof rawByScope === "object"
      ? {
          chat: typeof rawByScope.chat === "string" ? rawByScope.chat : prev.activeByScope.chat,
          code: typeof rawByScope.code === "string" ? rawByScope.code : prev.activeByScope.code,
          ewe: typeof rawByScope.ewe === "string" ? rawByScope.ewe : prev.activeByScope.ewe,
        }
      : prev.activeByScope;
  const conversation =
    raw.conversation !== undefined ? (raw.conversation ?? null) : prev.conversation;
  const sessions = Array.isArray(raw.sessions) ? raw.sessions : prev.sessions;
  return { activeConversationId, activeByScope, conversation, sessions };
}

function applyState(raw: any, notifyListeners: boolean): AgentState | null {
  const next = normalizeAgentState(raw);
  if (!next) return null;
  stateFetched = true;
  stateSignal.set(next);
  if (notifyListeners) {
    for (const listener of stateListeners) {
      listener(next);
    }
  }
  return next;
}

function applyProfiles(raw: any, notifyListeners: boolean): AgentProfile[] | null {
  const items = Array.isArray(raw) ? raw : Array.isArray(raw?.items) ? raw.items : null;
  if (!items) return null;
  profilesSignal.set(items);
  if (notifyListeners) {
    for (const listener of profileListeners) {
      listener(items);
    }
  }
  return items;
}

function ensureStateSubscribed(eagerFetch: boolean): void {
  if (!stateSubscribed) {
    stateSubscribed = true;
    queueMicrotask(() => {
      host.on("v1.agent.changed", (payload: any) => {
        applyState(payload, true);
      });
    });
  }
  if (eagerFetch && !stateFetched) {
    stateFetched = true;
    host
      .call<any>("v1.agent.active.get", {})
      .then((payload) => {
        applyState(payload, true);
      })
      .catch(() => {
        stateFetched = false;
      });
  }
}

function ensureProfilesSubscribed(): void {
  if (profilesSubscribed) return;
  profilesSubscribed = true;
  queueMicrotask(() => {
    host.on("v1.agent.profiles.changed", (payload: any) => {
      applyProfiles(payload, true);
    });
  });
}

function ensureSubagentSubscribed(): void {
  if (subagentSubscribed) return;
  subagentSubscribed = true;
  queueMicrotask(() => {
    host.on("v1.agent.subagent.changed", (payload: any) => {
      if (!payload || typeof payload !== "object") return;
      for (const listener of subagentListeners) {
        listener(payload as SubagentChangeEvent);
      }
    });
  });
}

function history(conversationId: string): Promise<Conversation>;
function history(): Promise<Conversation[]>;
function history(conversationId?: string): Promise<Conversation | Conversation[]> {
  return host.call<any>(
    "v1.agent.history",
    conversationId ? { conversationId } : {},
  );
}

export const agent: AgentClient = {
  state(): AgentState {
    ensureStateSubscribed(true);
    return stateSignal();
  },

  activeConversationId(): string {
    ensureStateSubscribed(true);
    return stateSignal().activeConversationId;
  },

  activeByScope(): ActiveConversationsByScope {
    ensureStateSubscribed(true);
    return stateSignal().activeByScope;
  },

  activeConversationIdForScope(scope: SessionScope): string {
    ensureStateSubscribed(true);
    return stateSignal().activeByScope[scope] || stateSignal().activeConversationId;
  },

  conversation(): Conversation | null {
    ensureStateSubscribed(true);
    return stateSignal().conversation;
  },

  conversationForScope(scope: SessionScope): Conversation | null {
    ensureStateSubscribed(true);
    const st = stateSignal();
    const id = st.activeByScope[scope];
    if (st.conversation && st.conversation.id === id) return st.conversation;
    return st.sessions.find((s) => s.id === id) ?? null;
  },

  sessions(): Conversation[] {
    ensureStateSubscribed(true);
    return stateSignal().sessions;
  },

  profiles(): AgentProfile[] {
    ensureProfilesSubscribed();
    return profilesSignal();
  },

  onChange(listener: (state: AgentState) => void): () => void {
    ensureStateSubscribed(false);
    stateListeners.add(listener);
    return () => {
      stateListeners.delete(listener);
    };
  },

  onProfilesChange(listener: (profiles: AgentProfile[]) => void): () => void {
    ensureProfilesSubscribed();
    profileListeners.add(listener);
    return () => {
      profileListeners.delete(listener);
    };
  },

  onSubagentChange(listener: (ev: SubagentChangeEvent) => void): () => void {
    ensureSubagentSubscribed();
    subagentListeners.add(listener);
    return () => {
      subagentListeners.delete(listener);
    };
  },

  async getActive(): Promise<AgentState> {
    const res = await host.call<AgentState>("v1.agent.active.get", {});
    return applyState(res, false) ?? res;
  },

  async setActive(params: AgentSetActiveParams = {}): Promise<AgentState> {
    const res = await host.call<AgentState>("v1.agent.active.set", params);
    return applyState(res, false) ?? res;
  },

  history,

  async send(params: AgentSendParams): Promise<AgentSendResult> {
    const res = await host.call<AgentSendResult>("v1.agent.send", params);
    if (res?.conversation) {
      applyState({ conversation: res.conversation }, false);
    }
    return res;
  },

  async steer(params: AgentSendParams): Promise<AgentSendResult> {
    const res = await host.call<AgentSendResult>("v1.agent.steer", params);
    if (res?.conversation) {
      applyState({ conversation: res.conversation }, false);
    }
    return res;
  },

  async update(params: AgentUpdateParams): Promise<AgentUpdateResult> {
    const res = await host.call<AgentUpdateResult>("v1.agent.update", params);
    if (res?.conversation || Array.isArray(res?.sessions)) {
      applyState(res, false);
    }
    return res;
  },

  async delete(conversationId: string): Promise<AgentDeleteResult> {
    const res = await host.call<AgentDeleteResult>("v1.agent.delete", {
      conversationId,
    });
    applyState(res, false);
    return res;
  },

  approve(params: AgentApproveParams): Promise<AgentApproveResult> {
    return host.call<AgentApproveResult>("v1.agent.approve", params);
  },

  cancel(params: AgentCancelParams = {}): Promise<AgentCancelResult> {
    return host.call<AgentCancelResult>("v1.agent.cancel", params);
  },

  getSubagent(params: AgentSubagentGetParams): Promise<SubagentRun> {
    return host.call<SubagentRun>("v1.agent.subagent.get", params);
  },

  cancelSubagent(params: AgentSubagentCancelParams): Promise<AgentCancelResult> {
    return host.call<AgentCancelResult>("v1.agent.subagent.cancel", params);
  },

  approveSubagent(params: AgentSubagentApproveParams): Promise<AgentApproveResult> {
    return host.call<AgentApproveResult>("v1.agent.subagent.approve", params);
  },

  async promoteSubagent(params: AgentSubagentPromoteParams): Promise<AgentState> {
    const res = await host.call<AgentState>("v1.agent.subagent.promote", params);
    return applyState(res, false) ?? res;
  },

  async listProfiles(
    params: AgentProfilesListParams = {},
  ): Promise<AgentProfilesResponse> {
    const res = await host.call<AgentProfilesResponse>(
      "v1.agent.profiles.list",
      params,
    );
    if (!params.machine && !params.machineId) {
      applyProfiles(res, false);
    }
    return res;
  },

  listCommands(
    params: SlashCommandsListParams = {},
  ): Promise<SlashCommandsListResponse> {
    return host.call<SlashCommandsListResponse>("v1.commands.list", params);
  },

  handoffRead(
    params: AgentHandoffReadParams = {},
  ): Promise<AgentHandoffReadResult> {
    return host.call<AgentHandoffReadResult>("v1.agent.handoff.read", params);
  },

  handoffRotate(
    params: AgentHandoffRotateParams = {},
  ): Promise<AgentHandoffRotateResult> {
    return host.call<AgentHandoffRotateResult>("v1.agent.handoff.rotate", params);
  },

  async handoffResume(
    params: AgentHandoffResumeParams = {},
  ): Promise<AgentHandoffResumeResult> {
    const res = await host.call<AgentHandoffResumeResult>(
      "v1.agent.handoff.resume",
      params,
    );
    if (res?.conversation) {
      applyState({ conversation: res.conversation }, false);
    }
    return res;
  },
};
