import { host, signal } from "nsh";

export type AgentMessageRole = "user" | "assistant" | "system";

export type SystemNoticeLevel = "info" | "warning" | "error";

export type AgentTurnState =
  | "running"
  | "waiting_permission"
  | "completed"
  | "cancelled"
  | "failed";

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
      parent_tool_call_id: string;
    }
  | {
      kind: "hosted";
      parent_tool_call_id?: string | null;
    };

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

export interface Conversation {
  id: string;
  title?: string;
  updated_at?: number;
  project_id?: string | null;
  active_bot_tag?: string | null;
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
  effort?: string;
  delivery?: "steer" | "queue";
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
  model?: string | null;
  effort?: string | null;
  branch?: string;
  machineId?: string | null;
  profileId?: string | null;
  cwd?: string | null;
  parentConversationId?: string | null;
  roleLabel?: string | null;
  concluded?: boolean;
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

const stateSignal = signal<AgentState>({
  activeConversationId: "",
  conversation: null,
  sessions: [],
});
const profilesSignal = signal<AgentProfile[]>([]);

const stateListeners = new Set<(state: AgentState) => void>();
const profileListeners = new Set<(profiles: AgentProfile[]) => void>();

let stateSubscribed = false;
let stateFetched = false;
let profilesSubscribed = false;

function normalizeAgentState(raw: any): AgentState | null {
  if (!raw || typeof raw !== "object") return null;
  const prev = stateSignal();
  const activeConversationId =
    typeof raw.activeConversationId === "string"
      ? raw.activeConversationId
      : typeof raw.conversation?.id === "string"
        ? raw.conversation.id
        : prev.activeConversationId;
  const conversation =
    raw.conversation !== undefined ? (raw.conversation ?? null) : prev.conversation;
  const sessions = Array.isArray(raw.sessions) ? raw.sessions : prev.sessions;
  return { activeConversationId, conversation, sessions };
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
    // 通过 queueMicrotask 脱离当前响应式 Owner，避免组件内首次读取把全局订阅绑在子 effect 生命周期上被误清。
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

function history(conversationId: string): Promise<Conversation>;
function history(): Promise<Conversation[]>;
function history(conversationId?: string): Promise<Conversation | Conversation[]> {
  return host.call<any>(
    "v1.agent.history",
    conversationId ? { conversationId } : {},
  );
}

/**
 * Typed client for ewe's host agent capabilities (`v1.agent.*`).
 *
 * Reactive readers (`state`, `activeConversationId`, `conversation`, `sessions`, `profiles`)
 * subscribe lazily to host events and update automatically inside NSH JSX expressions.
 */
export const agent: AgentClient = {
  state(): AgentState {
    ensureStateSubscribed(true);
    return stateSignal();
  },

  activeConversationId(): string {
    ensureStateSubscribed(true);
    return stateSignal().activeConversationId;
  },

  conversation(): Conversation | null {
    ensureStateSubscribed(true);
    return stateSignal().conversation;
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
};
