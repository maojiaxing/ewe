export type {
  AgentAttachmentInput,
  AgentCommandOption,
  AgentEffortOption,
  AgentModelOption,
  AgentProfile as AgentProfileItem,
  ChatAttachment,
  ChatMessage,
  Conversation,
  ConversationFamilyOption,
  InvokedCommand,
  InvokedSkill,
  ModelFamilySpec,
  PendingPermission,
  ResolvedModelProvenance,
  SessionMessageMeta,
  SlashCommandItem,
  SlashCommandKind,
  SlashCommandSource,
  StepLink,
  SubagentRunSummary,
  SystemNoticeLevel,
  ToolStep,
} from "ewe/agent";
import type { ChatMessage, InvokedCommand, InvokedSkill, ToolStep } from "ewe/agent";

export interface MessageTurn {
  id: string;
  user: ChatMessage | null;
  responses: ChatMessage[];
}

export function groupMessagesIntoTurns(msgs: ChatMessage[]): MessageTurn[] {
  const turns: MessageTurn[] = [];
  for (const m of msgs) {
    if (m.role === "user") {
      turns.push({ id: m.id, user: m, responses: [] });
    } else if (turns.length > 0) {
      turns[turns.length - 1].responses.push(m);
    } else {
      turns.push({ id: m.id, user: null, responses: [m] });
    }
  }
  return turns;
}

export function withAlpha(color: string, alpha: number): string {
  const hex = (color || "").trim();
  if (hex.startsWith("#")) {
    const raw = hex.slice(1);
    const full =
      raw.length === 3
        ? raw.split("").map((c) => c + c).join("")
        : raw.length >= 6
          ? raw.slice(0, 6)
          : "";
    if (full.length === 6) {
      const r = parseInt(full.slice(0, 2), 16);
      const g = parseInt(full.slice(2, 4), 16);
      const b = parseInt(full.slice(4, 6), 16);
      if (!Number.isNaN(r) && !Number.isNaN(g) && !Number.isNaN(b)) {
        return `rgba(${r}, ${g}, ${b}, ${alpha})`;
      }
    }
  }
  return color;
}

/** 待发送的粘贴附件（文件字节在内存中，随下一条消息发送）。 */
export type PendingAttachment = {
  id: string;
  name: string;
  mimeType: string;
  /** base64（无 data URL 前缀）。 */
  data: string;
  size: number;
  /** 是否为图片（用于缩略芯片渲染）。 */
  isImage: boolean;
};

export type QueuedMessage = {
  id: string;
  text: string;
  /** 排队时随文本一起入队的附件快照（queuedByConv 仅内存 signal，不落盘），派发时只跟这条文本一起发出。 */
  attachments: PendingAttachment[];
  /** 排队时随文本一起入队的激活态 Skill / Command 快照。 */
  skills?: InvokedSkill[];
  command?: InvokedCommand | null;
};

export type MachineItem = {
  machine_id: string;
  name: string;
  os?: string;
  online?: boolean;
  is_local?: boolean;
};

export type DirEntry = {
  name: string;
  path: string;
};

export type ProjectItem = {
  id: string;
  name: string;
  instructions?: string;
  workspace_path?: string | null;
};

export type BotItem = {
  id: string;
  tag: string;
  name: string;
  description?: string;
  model?: string | null;
  model_family?: string | null;
  tools?: string[];
  metadata?: Record<string, unknown> | null;
};

export type TaskCheckpointState =
  | "running"
  | "waiting_approval"
  | "waiting_upgrade"
  | "unknown_outcome"
  | "completed"
  | "failed";

export type PendingSideEffect = {
  kind: string;
  target: string;
  idempotencyKey: string;
  expectedValue?: string | null;
};

export type VerifiedStep = {
  name: string;
  evidenceDigest: string;
  verifiedAt: number;
};

export type TaskCheckpoint = {
  taskId: string;
  conversationId: string;
  lastTurnId?: string | null;
  state: TaskCheckpointState;
  goal: string;
  workspaceRoot: string;
  worktreePath?: string | null;
  targetWorkerVersion?: string | null;
  verifiedSteps: VerifiedStep[];
  pendingSideEffects: PendingSideEffect[];
  remainingAcceptance: string[];
  updatedAt: number;
};

export type RecoveryAudit = {
  taskId: string;
  workspaceExists: boolean;
  gitHead?: string | null;
  gitDirty?: boolean | null;
  observedWorkerVersion?: string | null;
  unresolvedSideEffects: PendingSideEffect[];
  requiresHumanConfirmation: boolean;
  suggestedState: TaskCheckpointState;
  summary: string;
};

export type TaskCheckpointEntry = {
  checkpoint: TaskCheckpoint;
  audit: RecoveryAudit;
};

export function summarizeToolSteps(steps: ToolStep[]): string {
  const order: string[] = [];
  const counts: Record<string, number> = {};
  let failed = 0;
  let blocked = 0;
  let cancelled = 0;

  for (const st of steps) {
    const kind = (st.kind || "command").toLowerCase();
    if (!(kind in counts)) {
      counts[kind] = 0;
      order.push(kind);
    }
    counts[kind] += 1;
    const status = (st.status || "done").toLowerCase();
    if (status === "failed" || status === "error") failed += 1;
    else if (status === "blocked") blocked += 1;
    else if (status === "cancelled" || status === "canceled" || status === "aborted") cancelled += 1;
  }

  const phraseFor = (kind: string, n: number) => {
    switch (kind) {
      case "command": return n === 1 ? "ran a command" : `ran ${n} commands`;
      case "skill": return n === 1 ? "ran a skill" : `ran skill ${n} times`;
      case "subagent": return n === 1 ? "ran a subagent" : `ran ${n} subagents`;
      case "fetch": return n === 1 ? "fetched a page" : `fetched ${n} pages`;
      case "search_files": return "searched for files";
      case "search_text": return "searched code";
      case "search_web": return "searched the web";
      case "read": return n === 1 ? "read a file" : `read ${n} files`;
      case "edit": return n === 1 ? "edited a file" : `edited ${n} files`;
      default: return n === 1 ? "ran an action" : `ran ${n} actions`;
    }
  };

  const phrases = order.slice(0, 3).map((k) => phraseFor(k, counts[k]));
  const rest = order.slice(3);
  if (rest.length > 0) {
    const restTotal = rest.reduce((s, k) => s + counts[k], 0);
    phrases.push(`and ${restTotal} more action${restTotal > 1 ? "s" : ""}`);
  }
  let out = phrases.join(", ");
  if (failed > 0) out += `, ${failed} failed`;
  if (blocked > 0) out += `, ${blocked} blocked`;
  if (cancelled > 0) out += `, ${cancelled} cancelled`;
  return out ? out.charAt(0).toUpperCase() + out.slice(1) : "";
}

function shortTargetName(target?: string | null): string {
  const raw = (target || "").trim();
  if (!raw) return "";
  if (/^https?:\/\//i.test(raw)) {
    const match = raw.match(/^https?:\/\/([^/?#]+)/i);
    if (match?.[1]) return match[1];
  }
  const normalized = raw.replace(/[\\/]+$/, "");
  const parts = normalized.split(/[\\/]/);
  const name = parts[parts.length - 1] || normalized;
  return name.length > 32 ? `${name.slice(0, 31)}…` : name;
}

function looksLikeRawCommand(label: string, command?: string | null): boolean {
  const trimmed = label.trim();
  if (!trimmed || trimmed.length > 48) return true;
  if (/^(tool call|bash|sh|zsh|cmd|powershell|terminal|exec|run_command)$/i.test(trimmed)) {
    return true;
  }
  const cmd = (command || "").trim();
  if (cmd && (trimmed === cmd || cmd.startsWith(trimmed) || trimmed.startsWith(cmd))) {
    return true;
  }
  if (/[\n\r|;&><`$]/.test(trimmed)) return true;
  if (/\s--?[a-zA-Z0-9]/.test(trimmed)) return true;
  if (/(^|\s)([.~]?\/|[a-zA-Z]:\\)/.test(trimmed)) return true;
  if (
    /^(bash|sh|zsh|cmd|powershell|git|npm|npx|pnpm|yarn|cargo|rustc|rg|grep|find|ls|cat|sed|awk|curl|wget|python|python3|node|cd|cp|mv|rm|mkdir|echo)\b/i.test(
      trimmed,
    )
  ) {
    return true;
  }
  return false;
}

function withEllipsis(text: string): string {
  const t = text.trim();
  return t.endsWith("…") || t.endsWith("...") ? t : `${t}…`;
}

function parseToolCommandInput(raw?: string | null): Record<string, unknown> | null {
  const s = (raw || "").trim();
  if (!s.startsWith("{")) return null;
  try {
    const parsed = JSON.parse(s);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : null;
  } catch {
    return null;
  }
}

function firstStringField(obj: Record<string, unknown> | null, keys: string[]): string {
  if (!obj) return "";
  for (const k of keys) {
    const v = obj[k];
    if (typeof v === "string" && v.trim()) return v.trim();
  }
  return "";
}

function toolDescription(input: Record<string, unknown> | null): string {
  const summary = firstStringField(input, ["displaySummary", "display_summary", "description", "summary"]);
  return summary === firstStringField(input, ["command", "cmd"]) ? "" : summary;
}

/** Prefer the tool's display description; keep shell input inside IN. */
export function getToolStepTitle(step: ToolStep): string {
  const input = parseToolCommandInput(step.command);
  const summary = toolDescription(input);
  if (summary) return summary;

  const label = (step.label || "").trim();
  const kind = (step.kind || "command").toLowerCase();
  const target =
    shortTargetName(step.target) ||
    shortTargetName(firstStringField(input, ["path", "file_path", "filePath", "url"]));
  const pattern = firstStringField(input, ["pattern", "query", "glob"]);
  const cmdText = firstStringField(input, ["command", "cmd"]);

  // Preserve descriptive ACP titles, but replace bare tool names with an action.
  if (
    label &&
    !/^(tool call|bash|sh|zsh|cmd|powershell|terminal|exec|run_command|read|edit|write|grep|rg|find|glob|ls|search|web_search|fetch|fetch_content)$/i.test(
      label,
    ) &&
    !looksLikeRawCommand(label, cmdText || step.command)
  ) {
    return label;
  }

  switch (kind) {
    case "read":
      return target ? `Read ${target}` : "Read file";
    case "edit":
      return target ? `Edit ${target}` : "Edit file";
    case "search_files":
      return pattern ? `Search files (${pattern})` : "Search files";
    case "search_text":
      return pattern ? `Search "${pattern}"` : "Search code";
    case "search_web":
      return pattern ? `Search web: ${pattern}` : "Search the web";
    case "fetch":
      return target ? `Fetch ${target}` : "Fetch page";
    case "skill":
      return target ? `Run skill ${target}` : "Run skill";
    case "subagent":
      return target ? `Run subagent ${target}` : "Run subagent";
    case "command":
      return "Run terminal command";
    default:
      return target ? `Work on ${target}` : "Run action";
  }
}

/** Extract clean command/input text for the expanded IN section. */
export function getToolStepInputText(step: ToolStep): string {
  const raw = (step.command || "").trim();
  if (!raw) return "";
  const input = parseToolCommandInput(raw);
  if (input) {
    const cmd = firstStringField(input, ["command", "cmd"]);
    if (cmd) return cmd;
    const path = firstStringField(input, ["path", "file_path", "filePath", "url"]);
    if (path) return path;
  }
  return raw;
}

/** Concise human-readable status for active running tool steps (never raw shell commands). */
export function describeRunningSteps(steps: ToolStep[]): string | null {
  const running = steps.filter((s) => (s.status || "done").toLowerCase() === "running");
  if (running.length === 0) return null;

  if (running.length > 1) {
    const kinds = new Set(running.map((s) => (s.kind || "command").toLowerCase()));
    if (kinds.size === 1) {
      const only = running[0].kind?.toLowerCase() || "command";
      const n = running.length;
      switch (only) {
        case "command": return `Running ${n} commands…`;
        case "read": return `Reading ${n} files…`;
        case "edit": return `Editing ${n} files…`;
        case "fetch": return `Fetching ${n} pages…`;
        case "subagent": return `Running ${n} subagents…`;
        case "skill": return `Running ${n} skills…`;
        case "search_files": return "Searching files…";
        case "search_text": return "Searching code…";
        case "search_web": return "Searching the web…";
        default: return `Running ${n} actions…`;
      }
    }
    return `Running ${running.length} actions…`;
  }

  const step = running[0];
  const input = parseToolCommandInput(step.command);
  const summary = toolDescription(input);
  if (summary) return withEllipsis(summary);
  const command = firstStringField(input, ["command", "cmd"]) || step.command;

  const kind = (step.kind || "command").toLowerCase();
  const label = (step.label || "").trim();
  const shortName =
    shortTargetName(step.target) ||
    shortTargetName(firstStringField(input, ["path", "file_path", "filePath", "url"]));

  switch (kind) {
    case "read":
      return shortName ? `Reading ${shortName}…` : "Reading file…";
    case "edit":
      return shortName ? `Editing ${shortName}…` : "Editing file…";
    case "search_files":
      return "Searching files…";
    case "search_text":
      return "Searching code…";
    case "search_web":
      return "Searching the web…";
    case "fetch":
      return shortName ? `Fetching ${shortName}…` : "Fetching page…";
    case "skill":
      return "Running skill…";
    case "subagent":
      return "Running subagent…";
    case "command":
      return !looksLikeRawCommand(label, command)
        ? withEllipsis(label)
        : "Running command…";
    default:
      return !looksLikeRawCommand(label, command)
        ? withEllipsis(label)
        : "Working…";
  }
}

export function formatThinkingDuration(ms?: number | null): string {
  if (ms == null || ms < 0) return "";
  if (ms < 1000) return "<1s";
  const totalSec = Math.max(1, Math.round(ms / 1000));
  if (totalSec < 60) return `${totalSec}s`;
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
}

/** Format live elapsed turn duration as `3s`, `1m 12s`, etc. */
export function formatElapsedDuration(ms?: number | null): string {
  if (ms == null || ms < 1000) return "";
  const totalSec = Math.floor(ms / 1000);
  if (totalSec < 60) return `${totalSec}s`;
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
}

export function getGreeting(): string {
  const hour = new Date().getHours();
  if (hour < 12) return "Good morning";
  if (hour < 18) return "Good afternoon";
  return "Good evening";
}
