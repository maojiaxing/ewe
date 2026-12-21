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
  botTag?: string | null;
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

/**
 * Typed client for ewe's host agent capabilities (`v1.agent.*`).
 */
export const agent: AgentClient;
