import { host, Scroll, signal, Text } from "nsh";
import { agent, filterSessionsByScope, isStudioSession, theme, themeMeta, type AgentState, type Conversation } from "ewe";
import { Button, Icon, type IconName, Input, View } from "ewe/ui";
import {
  formatRelativeTime,
  sessionDisplayTitle,
  sessionStatus,
  workspaceLabel,
  type NavigatorProjectItem,
} from "./session-rail";

export type SidebarTopTone = "default" | "accent" | "working" | "amber" | "done" | "blocked";

export interface SidebarTopSlotItem {
  id: string;
  label: string;
  badge?: string | number;
  tone?: SidebarTopTone;
  icon?: IconName;
  active?: boolean;
  onPress?: () => void;
  command?: { name: string; args?: Record<string, unknown> };
  surface?: string;
  conversationId?: string;
}

interface SidebarTopContributor {
  id: string;
  contributor: () => SidebarTopSlotItem[];
}

const sidebarTopContributors = signal<SidebarTopContributor[]>([]);

export function registerSidebarTopContributor(
  id: string,
  contributor: () => SidebarTopSlotItem[],
): () => void {
  sidebarTopContributors.update((list) => [
    ...list.filter((entry) => entry.id !== id),
    { id, contributor },
  ]);
  return () => {
    sidebarTopContributors.update((list) => list.filter((entry) => entry.id !== id));
  };
}

interface SubagentRowItem {
  id: string;
  label: string;
  status: "running" | "waiting" | "done" | "cancelled" | "failed" | "idle";
  conversationId?: string;
  depth: number;
  background?: boolean;
}

interface PendingCandidateItem {
  scope: string;
  createdAtMs?: number;
}

interface PendingCheckpointItem {
  taskId: string;
  updatedAtMs?: number;
}

const MIN_EPOCH_MS = 1_000_000_000_000;
const MIN_EPOCH_SEC = 1_000_000_000;

function normalizeEpochMs(ts?: number | null): number | undefined {
  if (typeof ts !== "number" || !Number.isFinite(ts) || ts <= 0) return undefined;
  if (ts >= MIN_EPOCH_MS) return ts;
  if (ts >= MIN_EPOCH_SEC) return ts * 1000;
  return undefined;
}

function withAlpha(color: string, alpha: number): string {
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

function hashTagColor(label: string): string {
  const c = theme();
  const isDark = themeMeta().is_dark;
  const palette = isDark
    ? [c.ansi12, c.ansi13, c.ansi14, c.ansi10, c.ansi11, c.ansi9]
    : [c.ansi4, c.ansi5, c.ansi6, c.ansi2, c.ansi3, c.ansi1];
  let h = 0;
  for (let i = 0; i < label.length; i++) {
    h = (h * 31 + label.charCodeAt(i)) >>> 0;
  }
  return palette[h % palette.length] || c.accent;
}

function shortId(id: string): string {
  const sessionMatch = id.match(/^session[-_]?(\d+)$/i);
  if (sessionMatch) return `#${sessionMatch[1]}`;
  const cleaned = id.replace(/^(?:as_|sub:[^:]+:)/i, "").replace(/[^a-zA-Z0-9]/g, "");
  if (cleaned.length > 6) return `#${cleaned.slice(-6)}`;
  return `#${cleaned || id.slice(0, 6)}`;
}

function formatStudioAgo(updatedAt?: number): string {
  const raw = formatRelativeTime(normalizeEpochMs(updatedAt));
  return raw ? raw.toLowerCase() : "";
}

function deriveFeatureTag(
  item: Conversation,
  projectNames: Record<string, string>,
): string {
  const ws = workspaceLabel(item, projectNames);
  if (ws) return ws;
  if (item.branch && item.branch !== "main" && item.branch !== "master") {
    return item.branch;
  }
  if (item.active_bot_tag) return `@${item.active_bot_tag}`;
  return "General";
}

function subagentRowStatus(child: Conversation): SubagentRowItem["status"] {
  const st = sessionStatus(child);
  if (st === "running") return "running";
  if (st === "waiting_permission") return "waiting";
  if (st === "failed") return "failed";
  if (child.turn_state === "cancelled") return "cancelled";
  if (child.turn_state === "completed") return "done";
  const origin = child.subagent_origin;
  if (origin?.kind === "embedded_readonly" && origin.background) return "running";
  return "idle";
}

function extractSubagentRows(
  item: Conversation,
  childrenByParent: Record<string, Conversation[]>,
): SubagentRowItem[] {
  const rows: SubagentRowItem[] = [];
  const visited = new Set<string>([item.id]);

  const walk = (parentId: string, depth: number) => {
    if (depth > 8) return;
    const childConvs = childrenByParent[parentId] ?? [];
    for (const child of childConvs) {
      if (visited.has(child.id)) continue;
      visited.add(child.id);
      const role =
        typeof child.role_label === "string" && child.role_label.trim()
          ? child.role_label.trim()
          : "";
      const title = sessionDisplayTitle(child);
      const label =
        title && title !== "New chat" && role && title.toLowerCase() !== role.toLowerCase()
          ? `${title} · ${role}`
          : title && title !== "New chat"
            ? title
            : `${role || title} ${shortId(child.id)}`;
      const origin = child.subagent_origin;
      rows.push({
        id: child.id,
        label,
        status: subagentRowStatus(child),
        conversationId: child.id,
        depth,
        background: origin?.kind === "embedded_readonly" ? Boolean(origin.background) : false,
      });
      walk(child.id, depth + 1);
    }
  };

  walk(item.id, 0);
  if (rows.length > 0) {
    return rows;
  }

  const out: SubagentRowItem[] = [];
  const msgs = item.messages ?? [];
  for (let i = msgs.length - 1; i >= 0 && out.length < 5; i--) {
    const steps = msgs[i].steps ?? [];
    for (let j = steps.length - 1; j >= 0 && out.length < 5; j--) {
      const st = steps[j];
      if ((st.kind || "").toLowerCase() !== "subagent") continue;
      const statusLower = (st.status || "running").toLowerCase();
      out.push({
        id: st.id || `${msgs[i].id}-${j}`,
        label: st.target ? `${st.label} ${st.target}` : st.label,
        status:
          statusLower === "running" || statusLower === "in_progress"
            ? "running"
            : statusLower === "waiting" || statusLower === "waiting_permission" || statusLower === "blocked"
              ? "waiting"
              : statusLower === "cancelled" || statusLower === "canceled" || statusLower === "aborted"
                ? "cancelled"
                : statusLower === "failed" || statusLower === "error"
                  ? "failed"
                  : statusLower === "done" || statusLower === "completed"
                    ? "done"
                    : "idle",
        conversationId: st.child_conversation_id ?? undefined,
        depth: 0,
      });
    }
  }
  return out.reverse();
}

function extractSummarySnippet(conv: Conversation | null): string {
  if (!conv) return "";
  const ext = conv as any;
  if (typeof ext.summary === "string" && ext.summary.trim()) {
    return ext.summary.trim();
  }
  const msgs = conv.messages ?? [];
  for (let i = msgs.length - 1; i >= 0; i--) {
    if (msgs[i].role === "assistant" && msgs[i].content?.trim()) {
      const plain = msgs[i].content
        .replace(/```[\s\S]*?```/g, "")
        .replace(/[#>*`]/g, "")
        .replace(/\s+/g, " ")
        .trim();
      if (plain.length > 0) {
        return plain.length > 220 ? `${plain.slice(0, 220)}…` : plain;
      }
    }
  }
  return "";
}

function parseStaticTopSlotItems(raw: unknown): SidebarTopSlotItem[] {
  if (!Array.isArray(raw)) return [];
  const out: SidebarTopSlotItem[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const obj = item as Record<string, unknown>;
    if (typeof obj.id !== "string" || !obj.id.trim()) continue;
    if (typeof obj.label !== "string" || !obj.label.trim()) continue;
    out.push(obj as unknown as SidebarTopSlotItem);
  }
  return out;
}

function extractAttentionCheckpoints(items: unknown): PendingCheckpointItem[] {
  if (!Array.isArray(items)) return [];
  const out: PendingCheckpointItem[] = [];
  for (const entry of items) {
    const cp = (entry as any)?.checkpoint;
    const audit = (entry as any)?.audit;
    if (!cp || typeof cp.taskId !== "string") continue;
    const needsHuman =
      audit?.requiresHumanConfirmation === true ||
      audit?.suggestedState === "unknown_outcome" ||
      cp.state === "waiting_approval" ||
      cp.state === "unknown_outcome";
    if (!needsHuman) continue;
    out.push({
      taskId: cp.taskId,
      updatedAtMs: normalizeEpochMs(cp.updatedAt),
    });
  }
  return out;
}

export function StudioSidebar() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const surfaceStackId =
    typeof params.surfaceStackId === "string" ? params.surfaceStackId : "studio-surface";
  const staticTopItems = parseStaticTopSlotItems(params.sidebarTop);

  const sessions = signal<Conversation[]>([]);
  const activeConversationId = signal<string>("");
  const activeConversation = signal<Conversation | null>(null);
  const activeLayout = signal<string>("");
  const studioSessions = () => filterSessionsByScope(sessions(), "studio");
  let agentStateReady = false;
  let scopeSwitchInFlight = false;
  let lastScopeAttempt = "";
  const activeSurface = signal<string>("surface-agent");
  const projects = signal<NavigatorProjectItem[]>([]);
  const pendingCandidates = signal<PendingCandidateItem[]>([]);
  const attentionCheckpoints = signal<PendingCheckpointItem[]>([]);

  const inFlightOpen = signal(true);
  const concludedOpen = signal(false);

  const menuSessionId = signal<string | null>(null);
  const confirmDeleteId = signal<string | null>(null);
  const editingId = signal<string | null>(null);
  const editingDraft = signal("");

  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  const isEweTag = (tag?: string | null): boolean =>
    (tag || "").trim().replace(/^@/, "").toLowerCase() === "ewe";

  const enforceStudioScope = () => {
    if (!agentStateReady || activeLayout() !== "studio") return;
    const conv = activeConversation();
    if (!conv || isStudioSession(conv, sessions())) {
      lastScopeAttempt = "";
      return;
    }
    const key = `${activeLayout()}|${conv.id}`;
    if (scopeSwitchInFlight || lastScopeAttempt === key) return;
    lastScopeAttempt = key;
    scopeSwitchInFlight = true;
    const next = inFlightSessions()[0]?.id ?? standingSession()?.id ?? studioSessions()[0]?.id;
    void agent.setActive({ conversationId: next ?? null, scope: "studio" })
      .then(applyAgentState)
      .catch(() => {})
      .finally(() => {
        scopeSwitchInFlight = false;
        enforceStudioScope();
      });
  };

  const applyShellState = (state: any) => {
    if (typeof state?.active_layout === "string") {
      if (activeLayout() !== state.active_layout) lastScopeAttempt = "";
      activeLayout.set(state.active_layout);
    }
    const cur = state?.active_stacks?.[surfaceStackId];
    if (typeof cur === "string" && cur) {
      activeSurface.set(cur);
    }
    enforceStudioScope();
  };

  const applyAgentState = (payload: AgentState) => {
    if (!payload) return;
    if (typeof payload.activeConversationId === "string") {
      activeConversationId.set(payload.activeConversationId);
    }
    if (Array.isArray(payload.sessions)) {
      sessions.set(payload.sessions);
    }
    const nextConv =
      payload.conversation ??
      (Array.isArray(payload.sessions)
        ? payload.sessions.find((s) => s.id === payload.activeConversationId) ?? null
        : null);
    activeConversation.set(nextConv);
    agentStateReady = true;
    enforceStudioScope();
  };

  const refreshMemoryCandidates = async (projectList: NavigatorProjectItem[] = projects()) => {
    const scopes = new Set<string>(["global", "ewe"]);
    for (const p of projectList) {
      if (typeof p?.id === "string" && p.id.trim()) {
        scopes.add(p.id.trim());
      }
    }
    const found: PendingCandidateItem[] = [];
    await Promise.all(
      Array.from(scopes).map(async (scope) => {
        try {
          const diff = await host.call<any>("v1.memory.candidate.get", { scope });
          if (diff?.hasCandidate) {
            found.push({
              scope,
              createdAtMs: normalizeEpochMs(diff.createdAt),
            });
          }
        } catch {}
      }),
    );
    pendingCandidates.set(found);
  };

  const refreshCheckpoints = async () => {
    try {
      const tasksRes = await host.call<any>("v1.task.checkpoint.list", {});
      attentionCheckpoints.set(extractAttentionCheckpoints(tasksRes?.items));
    } catch {}
  };

  const refresh = async () => {
    try {
      const shellState = await host.call<any>("v1.state.get", {});
      applyShellState(shellState);
    } catch {}
    try {
      const st = await agent.getActive();
      applyAgentState(st);
    } catch {}
    let loadedProjects: NavigatorProjectItem[] = projects();
    try {
      const list = await host.call<NavigatorProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(list)) {
        loadedProjects = list;
        projects.set(list);
      }
    } catch {}
    await Promise.all([refreshMemoryCandidates(loadedProjects), refreshCheckpoints()]);
  };

  agent.onChange(applyAgentState);
  host.on("v1.state.changed", applyShellState);
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) {
      projects.set(list);
      void refreshMemoryCandidates(list);
    }
  });
  host.on("v1.memory.changed", () => {
    void refreshMemoryCandidates();
  });
  host.on("v1.tasks.changed", (payload: any) => {
    if (Array.isArray(payload?.items)) {
      attentionCheckpoints.set(extractAttentionCheckpoints(payload.items));
    } else {
      void refreshCheckpoints();
    }
  });

  void refresh();

  const projectMap = () => {
    const map: Record<string, string> = {};
    for (const p of projects()) map[p.id] = p.name;
    return map;
  };

  const standingSession = (): Conversation | null => {
    const all = studioSessions();
    return (
      all.find((s) => !s.parent_conversation_id && isEweTag(s.active_bot_tag)) ??
      all.find((s) => isEweTag(s.active_bot_tag)) ??
      null
    );
  };

  const childrenByParent = () => {
    const map: Record<string, Conversation[]> = {};
    for (const s of studioSessions()) {
      const pid = s.parent_conversation_id;
      if (typeof pid === "string" && pid) {
        if (!map[pid]) map[pid] = [];
        map[pid].push(s);
      }
    }
    return map;
  };

  const topLevelSessions = () => {
    const all = studioSessions();
    const standingId = standingSession()?.id;
    const idSet = new Set(all.map((s) => s.id));
    return all.filter((s) => {
      if (s.id === standingId) return false;
      const pid = s.parent_conversation_id;
      if (!pid) return true;
      // 常驻 `@ewe` 直接派发的任务会话或父会话不在列表中的孤儿子会话，提升为 `IN FLIGHT` 一级卡片，其下子 Agent 缩进挂载。
      return Boolean((standingId && pid === standingId) || !idSet.has(pid));
    });
  };

  const hasActiveDescendant = (parentId: string, seen = new Set<string>()): boolean => {
    if (seen.has(parentId) || seen.size > 32) return false;
    seen.add(parentId);
    const children = childrenByParent()[parentId] ?? [];
    for (const c of children) {
      const cst = subagentRowStatus(c);
      if (cst === "running" || cst === "waiting") return true;
      if (hasActiveDescendant(c.id, seen)) return true;
    }
    return false;
  };

  const isSessionConcluded = (s: Conversation): boolean => {
    if (s.concluded === true) return true;
    const st = sessionStatus(s);
    if (st !== "idle") return false;
    if (hasActiveDescendant(s.id)) {
      return false;
    }
    const cutoff = Date.now() - 3 * 86_400_000;
    return Boolean(s.updated_at && s.updated_at >= MIN_EPOCH_MS && s.updated_at < cutoff);
  };

  const concludedSessions = () => topLevelSessions().filter(isSessionConcluded);

  const inFlightSessions = () => {
    const concludedSet = new Set(concludedSessions().map((s) => s.id));
    return topLevelSessions().filter((s) => !concludedSet.has(s.id));
  };

  const inboxSummary = () => {
    let count = 0;
    let oldestMs: number | undefined;
    const recordTs = (ts?: number) => {
      if (ts === undefined) return;
      if (oldestMs === undefined || ts < oldestMs) oldestMs = ts;
    };

    for (const s of studioSessions()) {
      const perms = Array.isArray(s.pending_permissions) ? s.pending_permissions : [];
      if (perms.length > 0) {
        count += perms.length;
        recordTs(normalizeEpochMs(s.updated_at));
      }
    }

    for (const cand of pendingCandidates()) {
      count += 1;
      recordTs(cand.createdAtMs);
    }

    for (const cp of attentionCheckpoints()) {
      count += 1;
      recordTs(cp.updatedAtMs);
    }

    return {
      count,
      oldestAgo: count > 0 && oldestMs !== undefined ? formatStudioAgo(oldestMs) : "",
    };
  };

  const sidebarTopItems = (): SidebarTopSlotItem[] => {
    const merged: SidebarTopSlotItem[] = [...staticTopItems];
    for (const entry of sidebarTopContributors()) {
      try {
        const items = entry.contributor();
        if (Array.isArray(items)) {
          for (const it of items) {
            if (it && typeof it.id === "string" && typeof it.label === "string") {
              merged.push(it);
            }
          }
        }
      } catch {}
    }
    return merged;
  };

  const ensureAgentSurface = () => {
    if (activeSurface() !== "surface-agent") {
      activeSurface.set("surface-agent");
      void run("stack.select", { stackId: surfaceStackId, blockId: "surface-agent" });
    }
  };

  const openSession = async (id: string) => {
    menuSessionId.set(null);
    confirmDeleteId.set(null);
    ensureAgentSurface();
    const st = await agent.setActive({ conversationId: id });
    applyAgentState(st);
  };

  const startNewSession = async () => {
    menuSessionId.set(null);
    confirmDeleteId.set(null);
    ensureAgentSurface();
    const st = await agent.setActive({ conversationId: null, scope: "studio" });
    applyAgentState(st);
  };

  const openStandingEwe = async () => {
    ensureAgentSurface();
    const existing = standingSession();
    if (existing) {
      await openSession(existing.id);
      return;
    }
    const st = await agent.setActive({ conversationId: null, scope: "studio" });
    applyAgentState(st);
    if (st?.activeConversationId) {
      try {
        const upd = await agent.update({
          conversationId: st.activeConversationId,
          botTag: "ewe",
          scope: "studio",
          title: "EWE Coordinator",
        });
        if (upd?.sessions) sessions.set(upd.sessions);
      } catch {}
    }
  };

  const openInbox = () => {
    activeSurface.set("surface-review");
    void run("stack.select", { stackId: surfaceStackId, blockId: "surface-review" });
  };

  const activateTopSlotItem = (item: SidebarTopSlotItem) => {
    if (item.onPress) {
      item.onPress();
    } else if (item.command) {
      void run(item.command.name, item.command.args ?? {});
    } else if (item.surface) {
      activeSurface.set(item.surface);
      void run("stack.select", { stackId: surfaceStackId, blockId: item.surface });
    } else if (item.conversationId) {
      void openSession(item.conversationId);
    }
  };

  const startRename = (item: Conversation) => {
    menuSessionId.set(null);
    confirmDeleteId.set(null);
    editingId.set(item.id);
    editingDraft.set(sessionDisplayTitle(item));
  };

  const commitRename = async (id: string) => {
    const next = editingDraft().trim();
    editingId.set(null);
    editingDraft.set("");
    if (!next) return;
    const res = await agent.update({ conversationId: id, title: next });
    if (Array.isArray(res?.sessions)) sessions.set(res.sessions);
  };

  const toggleConclude = async (item: Conversation, nextConcluded?: boolean) => {
    menuSessionId.set(null);
    confirmDeleteId.set(null);
    const concluded = nextConcluded ?? !isSessionConcluded(item);
    try {
      const res = await agent.update({ conversationId: item.id, concluded });
      if (Array.isArray(res?.sessions)) sessions.set(res.sessions);
      if (res?.conversation && res.conversation.id === activeConversationId()) {
        activeConversation.set(res.conversation);
      }
    } catch {}
  };

  const handleDelete = async (id: string) => {
    if (confirmDeleteId() !== id) {
      confirmDeleteId.set(id);
      return;
    }
    confirmDeleteId.set(null);
    menuSessionId.set(null);
    const res = await agent.delete(id);
    if (res) {
      applyAgentState({
        activeConversationId: res.activeConversationId,
        conversation: res.conversation,
        sessions: res.sessions,
      });
    }
  };

  const isStandingActive = () =>
    activeSurface() !== "surface-review" &&
    Boolean(standingSession()?.id && standingSession()?.id === activeConversationId());

  const isInboxActive = () => activeSurface() === "surface-review";

  const standingStatus = () => {
    const s = standingSession();
    if (!s) return { text: "idle", color: colors.dim, dot: colors.dim, ago: "" };
    const st = sessionStatus(s);
    const ago = formatStudioAgo(s.updated_at);
    if (st === "running") {
      return { text: "working", color: colors.working, dot: colors.working, ago };
    }
    if (st === "waiting_permission") {
      return { text: "waits on you", color: colors.ansi3, dot: colors.ansi3, ago };
    }
    if (st === "failed") {
      return { text: "failed", color: colors.blocked, dot: colors.blocked, ago };
    }
    return { text: "idle", color: colors.dim, dot: colors.dim, ago };
  };

  const statusTextInfo = (item: Conversation) => {
    const st = sessionStatus(item);
    if (st === "running") {
      return { label: "working", color: colors.working, dot: colors.working };
    }
    if (st === "waiting_permission") {
      return { label: "waits on you", color: colors.ansi3, dot: colors.ansi3 };
    }
    if (st === "failed") {
      return { label: "failed", color: colors.blocked, dot: colors.blocked };
    }
    if (item.turn_state === "cancelled") {
      return { label: "cancelled", color: colors.dim, dot: colors.dim };
    }
    if (item.turn_state === "completed") {
      return { label: "done", color: colors.done, dot: colors.done };
    }
    return { label: "idle", color: colors.dim, dot: colors.idle };
  };

  const slotToneColor = (tone?: SidebarTopTone, active?: boolean) => {
    if (tone === "accent") return colors.accent;
    if (tone === "working") return colors.working;
    if (tone === "amber") return colors.ansi3;
    if (tone === "done") return colors.done;
    if (tone === "blocked") return colors.blocked;
    return active ? colors.foreground : colors.muted;
  };

  const summarySnippet = () => {
    const conv = activeConversation();
    if (!conv) return "";
    if (conv.id === standingSession()?.id || isEweTag(conv.active_bot_tag)) return "";
    if (isSessionConcluded(conv)) return "";
    return extractSummarySnippet(conv);
  };

  return (
    <View
      testID="studio-sidebar"
      class="flex-1 flex-col border-r"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* 40px sub-header aligned with Conversation & Right Stack */}
      <View
        class="h-10 flex-row items-center justify-between px-3 border-b"
        style={{ borderColor: colors.border }}
      >
        <Text
          class="font-mono"
          style={{
            fontSize: 10.5,
            fontWeight: "600",
            letterSpacing: 1.1,
            color: colors.dim,
          }}
        >
          CONVERSATIONS
        </Text>
        <Button
          variant="icon"
          testID="studio-new-session"
          class="w-6 h-6 rounded-md flex-row items-center justify-center"
          onPress={startNewSession}
        >
          <Icon name="squarePen" size={14} color={colors.muted} />
        </Button>
      </View>

      <Scroll class="flex-1">
        <View class="flex-col pt-2 pb-2">
          {/* Top standing block: @ewe + Inbox */}
          <View
            class="mb-2 px-2 flex-col gap-0.5 border-b pb-2"
            style={{ borderColor: colors.border }}
          >
            {/* ① Standing Agent Row: EWE @ewe */}
            <Button
              variant="ghost"
              testID="studio-standing-ewe"
              class="w-full h-12 px-2 rounded-md flex-row items-center justify-start gap-2.5"
              style={{
                backgroundColor: isStandingActive() ? colors.raised : "transparent",
              }}
              hoverStyle={{
                backgroundColor: isStandingActive() ? colors.raised : colors.hover,
              }}
              onPress={openStandingEwe}
            >
              {/* AgentMark 24x24 with presence dot */}
              <View
                class="items-center justify-center"
                style={{
                  position: "relative",
                  width: 24,
                  height: 24,
                  borderRadius: 5,
                  borderWidth: 1,
                  backgroundColor: withAlpha(
                    colors.accent,
                    themeMeta().is_dark ? 0.14 : 0.12,
                  ),
                  borderColor: withAlpha(colors.accent, 0.28),
                }}
              >
                <Text
                  style={{
                    fontSize: 12,
                    fontWeight: "700",
                    lineHeight: 14,
                    color: colors.accent,
                  }}
                >
                  E
                </Text>
                <View
                  style={{
                    position: "absolute",
                    right: -2,
                    bottom: -2,
                    width: 8,
                    height: 8,
                    borderRadius: 4,
                    borderWidth: 2,
                    borderColor: colors.chrome,
                    backgroundColor: standingStatus().dot,
                  }}
                />
              </View>

              <View class="flex-1 flex-col" style={{ minWidth: 0 }}>
                <View class="flex-row items-baseline gap-1.5">
                  <Text
                    style={{
                      fontSize: 11.5,
                      fontWeight: "600",
                      letterSpacing: 2.8,
                      lineHeight: 18,
                      color: colors.accent,
                    }}
                  >
                    EWE
                  </Text>
                  <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                    @ewe
                  </Text>
                </View>
                <View class="flex-row items-center justify-between gap-2">
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 10,
                      lineHeight: 15,
                      color: standingStatus().color,
                      numberOfLines: 1,
                    }}
                  >
                    {standingStatus().text}
                  </Text>
                  <If when={Boolean(standingStatus().ago)}>
                    <Text
                      class="font-mono"
                      style={{ fontSize: 10, lineHeight: 15, color: colors.dim }}
                    >
                      {standingStatus().ago}
                    </Text>
                  </If>
                </View>
              </View>
            </Button>

            {/* ② Inbox Row */}
            <Button
              variant="ghost"
              testID="studio-sidebar-inbox"
              class="w-full py-1.5 pr-2 pl-9 rounded-md flex-row items-center justify-start gap-1.5"
              style={{
                backgroundColor: isInboxActive() ? colors.raised : "transparent",
              }}
              hoverStyle={{
                backgroundColor: isInboxActive() ? colors.raised : colors.hover,
              }}
              onPress={openInbox}
            >
              <Icon
                name="artifacts"
                size={12}
                color={inboxSummary().count > 0 ? colors.ansi3 : colors.dim}
              />
              <Text
                class="flex-1 font-mono"
                style={{
                  fontSize: 10.5,
                  color: inboxSummary().count > 0 ? colors.ansi3 : colors.muted,
                  numberOfLines: 1,
                }}
              >
                {inboxSummary().count > 0 ? `Inbox · ${inboxSummary().count}` : "Inbox"}
              </Text>
              <If when={Boolean(inboxSummary().oldestAgo)}>
                <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                  {`oldest ${inboxSummary().oldestAgo}`}
                </Text>
              </If>
              <Icon name="chevronRight" size={12} color={colors.dim} />
            </Button>
          </View>

          {/* ③ sidebar.top Generic Slot (zero footprint when empty) */}
          <If when={sidebarTopItems().length > 0}>
            <View
              testID="studio-sidebar-top-slot"
              class="mb-2 px-2 flex-col gap-0.5 border-b pb-2"
              style={{ borderColor: colors.border }}
            >
              <Each of={sidebarTopItems()} key={(slotItem) => slotItem.id}>
                {(slotItem) => {
                  const isActive = () => Boolean(slotItem().active);
                  const toneColor = () => slotToneColor(slotItem().tone, isActive());
                  return (
                    <Button
                      variant="ghost"
                      class="w-full px-2 py-1.5 rounded-md flex-row items-center justify-start gap-2"
                      style={{
                        backgroundColor: isActive() ? colors.raised : "transparent",
                      }}
                      hoverStyle={{
                        backgroundColor: isActive() ? colors.raised : colors.hover,
                      }}
                      onPress={() => activateTopSlotItem(slotItem())}
                    >
                      <If when={Boolean(slotItem().icon)}>
                        <Icon
                          name={slotItem().icon!}
                          size={12}
                          color={toneColor()}
                        />
                      </If>
                      <Text
                        class="flex-1 font-mono"
                        style={{
                          fontSize: 10.5,
                          color: toneColor(),
                          numberOfLines: 1,
                        }}
                      >
                        {slotItem().label}
                      </Text>
                      <If when={slotItem().badge !== undefined && slotItem().badge !== ""}>
                        <Text
                          class="font-mono"
                          style={{
                            fontSize: 10,
                            color:
                              slotItem().tone && slotItem().tone !== "default"
                                ? toneColor()
                                : colors.dim,
                          }}
                        >
                          {String(slotItem().badge)}
                        </Text>
                      </If>
                    </Button>
                  );
                }}
              </Each>
            </View>
          </If>

          {/* ④ IN FLIGHT Active Work Tree */}
          <View class="px-2 flex-col gap-0.5">
            <Button
              variant="ghost"
              class="w-full h-7 px-1 rounded-md flex-row items-center justify-start gap-1.5"
              onPress={() => inFlightOpen.update((v) => !v)}
            >
              <Icon
                name={inFlightOpen() ? "chevronDown" : "chevronRight"}
                size={12}
                color={colors.dim}
              />
              <Text
                class="font-mono"
                style={{
                  fontSize: 11,
                  fontWeight: "600",
                  letterSpacing: 0.4,
                  color: colors.dim,
                }}
              >
                In flight
              </Text>
              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim, opacity: 0.7 }}>
                {String(inFlightSessions().length)}
              </Text>
            </Button>

            <If when={inFlightOpen()}>
              <If
                when={inFlightSessions().length > 0}
                else={
                  <View class="px-2.5 py-2">
                    <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                      No active conversations
                    </Text>
                  </View>
                }
              >
                <View class="flex-col gap-0.5">
                  <Each of={inFlightSessions()} key={(s) => s.id}>
                    {(item) => {
                      const isActive = () =>
                        activeSurface() !== "surface-review" &&
                        activeConversationId() === item().id;
                      const isEditing = () => editingId() === item().id;
                      const isMenuOpen = () => menuSessionId() === item().id;
                      const isConfirmDelete = () => confirmDeleteId() === item().id;
                      const stInfo = () => statusTextInfo(item());
                      const tag = () => deriveFeatureTag(item(), projectMap());
                      const tagColor = () => hashTagColor(tag());
                      const isDark = () => themeMeta().is_dark;
                      const relTime = () => formatStudioAgo(item().updated_at);
                      const hasDiff = () =>
                        (item().diff_added ?? 0) > 0 || (item().diff_removed ?? 0) > 0;
                      const subagents = () => extractSubagentRows(item(), childrenByParent());

                      return (
                        <View class="flex-col gap-0.5">
                          <If
                            when={isEditing()}
                            else={
                              <View
                                class="w-full rounded-md flex-col"
                                style={{
                                  backgroundColor: isActive() ? colors.raised : "transparent",
                                }}
                              >
                                <View class="w-full flex-row items-start pr-1">
                                  <Button
                                    variant="ghost"
                                    testID={`studio-session-${item().id}`}
                                    class="flex-1 py-1.5 pr-2 pl-2.5 rounded-md flex-col items-stretch gap-0.5"
                                    style={{ backgroundColor: "transparent" }}
                                    hoverStyle={{
                                      backgroundColor: isActive() ? colors.raised : colors.hover,
                                    }}
                                    onPress={() => openSession(item().id)}
                                  >
                                    {/* Line 1: 6px dot + 12px title */}
                                    <View class="w-full flex-row items-center gap-1.5">
                                      <View
                                        class="rounded-full"
                                        style={{
                                          width: 6,
                                          height: 6,
                                          backgroundColor: stInfo().dot,
                                        }}
                                      />
                                      <Text
                                        class={isActive() ? "flex-1 font-medium" : "flex-1"}
                                        style={{
                                          fontSize: 12,
                                          lineHeight: 16,
                                          color: isActive() ? colors.foreground : colors.muted,
                                          numberOfLines: 1,
                                        }}
                                      >
                                        {sessionDisplayTitle(item())}
                                      </Text>
                                    </View>

                                    {/* Line 2: feature tag + status word + relative time */}
                                    <View class="w-full flex-row items-center justify-between gap-1.5 pl-3">
                                      <View
                                        class="flex-1 flex-row items-center gap-1.5"
                                        style={{ minWidth: 0 }}
                                      >
                                        <View
                                          class="px-1.5 rounded flex-row items-center"
                                          style={{
                                            height: 16,
                                            backgroundColor: withAlpha(
                                              tagColor(),
                                              isDark() ? 0.16 : 0.12,
                                            ),
                                          }}
                                        >
                                          <Text
                                            class="font-mono"
                                            style={{
                                              fontSize: 9.5,
                                              fontWeight: "500",
                                              color: tagColor(),
                                              numberOfLines: 1,
                                            }}
                                          >
                                            {tag()}
                                          </Text>
                                        </View>
                                        <Text
                                          class="font-mono"
                                          style={{
                                            fontSize: 10,
                                            lineHeight: 15,
                                            color: stInfo().color,
                                            numberOfLines: 1,
                                          }}
                                        >
                                          {stInfo().label}
                                        </Text>
                                      </View>
                                      <If when={Boolean(relTime())}>
                                        <Text
                                          class="font-mono"
                                          style={{ fontSize: 10, color: colors.dim }}
                                        >
                                          {relTime()}
                                        </Text>
                                      </If>
                                    </View>

                                    {/* Optional Line 3: diff summary */}
                                    <If when={hasDiff()}>
                                      <View class="w-full flex-row items-center pl-3">
                                        <Text
                                          class="font-mono"
                                          style={{ fontSize: 10, color: colors.dim }}
                                        >
                                          {`+${item().diff_added ?? 0} -${item().diff_removed ?? 0} edits`}
                                        </Text>
                                      </View>
                                    </If>
                                  </Button>

                                  <Button
                                    variant="icon"
                                    class="w-5 h-5 mt-1 rounded flex-row items-center justify-center"
                                    style={{
                                      opacity: isActive() || isMenuOpen() ? 0.9 : 0.35,
                                      backgroundColor: isMenuOpen() ? colors.hover : "transparent",
                                    }}
                                    hoverStyle={{ opacity: 1, backgroundColor: colors.hover }}
                                    onPress={() => {
                                      confirmDeleteId.set(null);
                                      menuSessionId.set(isMenuOpen() ? null : item().id);
                                    }}
                                  >
                                    <Icon name="dots" size={12} color={colors.muted} />
                                  </Button>
                                </View>
                              </View>
                            }
                          >
                            {/* Inline rename */}
                            <View
                              class="w-full px-1.5 py-1 rounded-md border flex-row items-center gap-1"
                              style={{
                                backgroundColor: colors.surface,
                                borderColor: colors.accent,
                              }}
                            >
                              <View class="flex-1">
                                <Input
                                  value={editingDraft()}
                                  autoFocus
                                  placeholder="Session title"
                                  class="w-full px-1.5 py-0.5 text-xs"
                                  style={{
                                    backgroundColor: "transparent",
                                    borderWidth: 0,
                                    color: colors.foreground,
                                  }}
                                  onChangeText={(t: string) => editingDraft.set(t)}
                                  onSubmit={() => commitRename(item().id)}
                                />
                              </View>
                              <Button
                                variant="icon"
                                class="w-5 h-5 rounded flex-row items-center justify-center"
                                onPress={() => commitRename(item().id)}
                              >
                                <Icon name="check" size={12} color={colors.accent} />
                              </Button>
                              <Button
                                variant="icon"
                                class="w-5 h-5 rounded flex-row items-center justify-center"
                                onPress={() => editingId.set(null)}
                              >
                                <Icon name="close" size={12} color={colors.dim} />
                              </Button>
                            </View>
                          </If>

                          {/* Action menu: Rename, Conclude/Resume, Delete (2-step) */}
                          <If when={isMenuOpen() && !isEditing()}>
                            <View
                              class="w-full mb-1 p-1 rounded-md border flex-col gap-0.5"
                              style={{
                                backgroundColor: colors.popover,
                                borderColor: colors.border,
                              }}
                            >
                              <Button
                                variant="ghost"
                                class="w-full h-7 px-2 rounded-md flex-row items-center justify-start gap-2"
                                onPress={() => startRename(item())}
                              >
                                <Icon name="pencil" size={12} color={colors.muted} />
                                <Text class="text-xs" style={{ color: colors.foreground }}>
                                  Rename
                                </Text>
                              </Button>
                              <Button
                                variant="ghost"
                                class="w-full h-7 px-2 rounded-md flex-row items-center justify-start gap-2"
                                onPress={() => toggleConclude(item())}
                              >
                                <Icon name="checkCircle" size={12} color={colors.muted} />
                                <Text class="text-xs" style={{ color: colors.foreground }}>
                                  {isSessionConcluded(item()) ? "Resume" : "Conclude"}
                                </Text>
                              </Button>
                              <View class="flex-row items-center gap-1">
                                <Button
                                  variant="ghost"
                                  class="flex-1 h-7 px-2 rounded-md flex-row items-center justify-start gap-2"
                                  style={{
                                    backgroundColor: isConfirmDelete()
                                      ? colors.selected
                                      : "transparent",
                                  }}
                                  onPress={() => handleDelete(item().id)}
                                >
                                  <Icon name="trash" size={12} color={colors.blocked} />
                                  <Text class="text-xs" style={{ color: colors.blocked }}>
                                    {isConfirmDelete() ? "Confirm delete" : "Delete"}
                                  </Text>
                                </Button>
                                <If when={isConfirmDelete()}>
                                  <Button
                                    variant="ghost"
                                    class="h-7 px-2 rounded-md"
                                    onPress={() => confirmDeleteId.set(null)}
                                  >
                                    <Text class="text-xs" style={{ color: colors.dim }}>
                                      Cancel
                                    </Text>
                                  </Button>
                                </If>
                              </View>
                            </View>
                          </If>

                          {/* Nested Subagent tree rows with left guide border */}
                          <If when={subagents().length > 0}>
                            <View
                              class="ml-3 pl-2 border-l flex-col gap-0.5"
                              style={{ borderColor: colors.border }}
                            >
                              <Each of={subagents()} key={(sub) => sub.id}>
                                {(sub) => {
                                  const isSubActive = () =>
                                    Boolean(
                                      sub().conversationId &&
                                        activeSurface() !== "surface-review" &&
                                        activeConversationId() === sub().conversationId,
                                    );
                                  const subColor = () =>
                                    sub().status === "running"
                                      ? colors.working
                                      : sub().status === "waiting"
                                        ? colors.ansi3
                                        : sub().status === "failed"
                                          ? colors.blocked
                                          : sub().status === "cancelled"
                                            ? colors.dim
                                            : sub().status === "done"
                                              ? colors.done
                                              : colors.dim;
                                  const subIcon = (): IconName =>
                                    sub().status === "running"
                                      ? "spark"
                                      : sub().status === "waiting"
                                        ? "alertCircle"
                                        : sub().status === "failed"
                                          ? "xCircle"
                                          : sub().status === "cancelled"
                                            ? "stop"
                                            : sub().status === "done"
                                              ? "checkCircle"
                                              : "pause";
                                  const subWord = () =>
                                    sub().status === "running"
                                      ? "working"
                                      : sub().status === "waiting"
                                        ? "waits on you"
                                        : sub().status === "failed"
                                          ? "failed"
                                          : sub().status === "cancelled"
                                            ? "cancelled"
                                            : sub().status === "done"
                                              ? "done"
                                              : "idle";

                                  return (
                                    <View
                                      class={sub().depth > 0 ? "pl-2 border-l" : ""}
                                      style={{
                                        marginLeft: sub().depth * 10,
                                        borderColor: colors.border,
                                      }}
                                    >
                                      <Button
                                        variant="ghost"
                                        testID={`studio-subagent-row-${sub().id}`}
                                        class="w-full h-6 px-1.5 rounded-md flex-row items-center justify-between gap-1.5"
                                        style={{
                                          backgroundColor: isSubActive()
                                            ? colors.raised
                                            : "transparent",
                                        }}
                                        hoverStyle={{
                                          backgroundColor: isSubActive()
                                            ? colors.raised
                                            : colors.hover,
                                        }}
                                        onPress={() => {
                                          if (sub().conversationId) {
                                            void openSession(sub().conversationId!);
                                          } else {
                                            void openSession(item().id);
                                          }
                                        }}
                                      >
                                        <View
                                          class="flex-1 flex-row items-center gap-1.5"
                                          style={{ minWidth: 0 }}
                                        >
                                          <Icon name={subIcon()} size={11} color={subColor()} />
                                          <Text
                                            class="flex-1 font-mono"
                                            style={{
                                              fontSize: 10.5,
                                              color: isSubActive()
                                                ? colors.foreground
                                                : colors.muted,
                                              numberOfLines: 1,
                                            }}
                                          >
                                            {sub().label}
                                          </Text>
                                        </View>
                                        <Text
                                          class="font-mono"
                                          style={{ fontSize: 10, color: subColor() }}
                                        >
                                          {subWord()}
                                        </Text>
                                      </Button>
                                    </View>
                                  );
                                }}
                              </Each>
                            </View>
                          </If>
                        </View>
                      );
                    }}
                  </Each>
                </View>
              </If>
            </If>
          </View>
        </View>
      </Scroll>

      {/* ⑤ Selected Session Summary (max 4 lines; hidden for @ewe or concluded) */}
      <If when={Boolean(summarySnippet())}>
        <View
          testID="studio-sidebar-summary"
          class="px-3 py-2 border-t"
          style={{ borderColor: colors.border }}
        >
          <Text
            style={{
              fontSize: 11,
              lineHeight: 16,
              color: colors.dim,
              numberOfLines: 4,
            }}
          >
            {summarySnippet()}
          </Text>
        </View>
      </If>

      {/* ⑥ Collapsible Concluded Footer */}
      <View class="border-t flex-col" style={{ borderColor: colors.border }}>
        <Button
          variant="ghost"
          testID="studio-sidebar-concluded-toggle"
          class="w-full h-8 px-3 rounded-none flex-row items-center justify-between"
          onPress={() => concludedOpen.update((v) => !v)}
        >
          <View class="flex-row items-center gap-1.5">
            <Icon
              name={concludedOpen() ? "chevronDown" : "chevronRight"}
              size={11}
              color={colors.dim}
            />
            <Text
              class="font-mono"
              style={{
                fontSize: 10.5,
                fontWeight: "600",
                letterSpacing: 0.4,
                color: colors.dim,
              }}
            >
              {`Concluded · ${concludedSessions().length}`}
            </Text>
          </View>
        </Button>

        <If when={concludedOpen() && concludedSessions().length > 0}>
          <Scroll style={{ maxHeight: 160 }}>
            <View class="flex-col px-2 pb-1.5 gap-0.5">
              <Each of={concludedSessions()} key={(s) => `conc-${s.id}`}>
                {(item) => {
                  const isActive = () =>
                    activeSurface() !== "surface-review" &&
                    activeConversationId() === item().id;
                  return (
                    <View
                      class="w-full rounded-md flex-row items-center"
                      style={{
                        backgroundColor: isActive() ? colors.raised : "transparent",
                      }}
                    >
                      <Button
                        variant="ghost"
                        class="flex-1 h-6 px-2 rounded-md flex-row items-center justify-between gap-2"
                        style={{ backgroundColor: "transparent" }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        onPress={() => openSession(item().id)}
                      >
                        <Text
                          class="flex-1 text-xs"
                          style={{
                            color: isActive() ? colors.foreground : colors.dim,
                            numberOfLines: 1,
                          }}
                        >
                          {sessionDisplayTitle(item())}
                        </Text>
                        <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                          {formatStudioAgo(item().updated_at)}
                        </Text>
                      </Button>
                      <If when={item().concluded === true}>
                        <Button
                          variant="ghost"
                          class="h-6 px-1.5 rounded-md flex-row items-center justify-center"
                          hoverStyle={{ backgroundColor: colors.hover }}
                          onPress={() => toggleConclude(item(), false)}
                        >
                          <Text class="font-mono" style={{ fontSize: 9.5, color: colors.dim }}>
                            Resume
                          </Text>
                        </Button>
                      </If>
                    </View>
                  );
                }}
              </Each>
            </View>
          </Scroll>
        </If>
      </View>

      {/* Main | Studio layout mode switcher */}
      <View
        testID="navigator-layout-switcher"
        class="px-2 py-1.5 border-t"
        style={{ borderColor: colors.border }}
      >
        <View
          class="flex-row items-center rounded-lg p-0.5 border gap-0.5"
          style={{
            backgroundColor: colors.surface,
            borderColor: colors.border,
          }}
        >
          <Button
            variant="ghost"
            testID="navigator-layout-main"
            class="flex-1 h-6 rounded-md flex-row items-center justify-center"
            style={{ backgroundColor: "transparent" }}
            onPress={() => run("layout.switch", { name: "main" })}
          >
            <Text class="font-mono text-xs" style={{ color: colors.muted }}>
              Main
            </Text>
          </Button>
          <Button
            variant="ghost"
            testID="navigator-layout-studio"
            class="flex-1 h-6 rounded-md flex-row items-center justify-center"
            style={{ backgroundColor: colors.raised }}
            onPress={() => run("layout.switch", { name: "studio" })}
          >
            <Text class="font-mono text-xs font-medium" style={{ color: colors.foreground }}>
              Studio
            </Text>
          </Button>
        </View>
      </View>
    </View>
  );
}
