export type {
  AgentEffortOption,
  AgentModelOption,
  AgentProfile as AgentProfileItem,
  ChatMessage,
  Conversation,
  PendingPermission,
  SystemNoticeLevel,
  ToolStep,
} from "ewe/agent";
import type { ToolStep } from "ewe/agent";

export type QueuedMessage = {
  id: string;
  text: string;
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

export function summarizeToolSteps(steps: ToolStep[]): string {
  const order: string[] = [];
  const counts: Record<string, number> = {};
  let failed = 0;
  let blocked = 0;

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
  return out ? out.charAt(0).toUpperCase() + out.slice(1) : "";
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

export function getGreeting(): string {
  const hour = new Date().getHours();
  if (hour < 12) return "Good morning";
  if (hour < 18) return "Good afternoon";
  return "Good evening";
}
