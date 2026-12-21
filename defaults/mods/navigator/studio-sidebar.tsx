import { host, Scroll, signal, Text } from "nsh";
import { agent, theme, themeMeta, type AgentState, type Conversation } from "ewe";
import { Button, Icon, Input, View } from "ewe/ui";
import {
  formatRelativeTime,
  sessionDisplayTitle,
  sessionStatus,
  workspaceLabel,
  type NavigatorProjectItem,
} from "./session-rail";

interface SubagentRowItem {
  id: string;
  label: string;
  status: "running" | "done" | "failed";
  conversationId?: string;
}

interface MemorySummary {
  scope: string;
  total: number;
  limit: number;
  decisions: number;
  facts: number;
  lessons: number;
  hasCandidate: boolean;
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
  const m = id.match(/(\d+)$/);
  if (m) return `#${m[1]}`;
  const stripped = id.replace(/^session[-_]?/i, "");
  return `#${(stripped || id).slice(0, 10)}`;
}

function formatStudioAgo(updatedAt?: number): string {
  const raw = formatRelativeTime(updatedAt);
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

function extractSubagentRows(
  item: Conversation,
  childrenByParent: Record<string, Conversation[]>,
): SubagentRowItem[] {
  const childConvs = childrenByParent[item.id] ?? [];
  if (childConvs.length > 0) {
    return childConvs.map((child) => {
      const st = sessionStatus(child);
      const ext = child as any;
      const role = typeof ext.role_label === "string" && ext.role_label.trim()
        ? ext.role_label.trim()
        : sessionDisplayTitle(child);
      return {
        id: child.id,
        label: `${role} ${shortId(child.id)}`,
        status: st === "running" ? "running" : st === "failed" ? "failed" : "done",
        conversationId: child.id,
      };
    });
  }

  const out: SubagentRowItem[] = [];
  const msgs = item.messages ?? [];
  for (let i = msgs.length - 1; i >= 0 && out.length < 5; i--) {
    const steps = msgs[i].steps ?? [];
    for (let j = steps.length - 1; j >= 0 && out.length < 5; j--) {
      const st = steps[j];
      if ((st.kind || "").toLowerCase() !== "subagent") continue;
      const statusLower = (st.status || "done").toLowerCase();
      out.push({
        id: st.id || `${msgs[i].id}-${j}`,
        label: st.target ? `${st.label} ${st.target}` : st.label,
        status:
          statusLower === "running"
            ? "running"
            : statusLower === "failed" || statusLower === "error" || statusLower === "blocked"
              ? "failed"
              : "done",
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

export function StudioSidebar() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const rightStackId =
    typeof params.rightStackId === "string" ? params.rightStackId : "toolbox";
  const surfaceStackId =
    typeof params.surfaceStackId === "string" ? params.surfaceStackId : "studio-surface";

  const sessions = signal<Conversation[]>([]);
  const activeConversationId = signal<string>("");
  const activeConversation = signal<Conversation | null>(null);
  const projects = signal<NavigatorProjectItem[]>([]);
  const checkpointsCount = signal<number>(0);
  const memorySummary = signal<MemorySummary>({
    scope: "global",
    total: 0,
    limit: 150,
    decisions: 0,
    facts: 0,
    lessons: 0,
    hasCandidate: false,
  });

  const landedOpen = signal(true);
  const landedAll = signal(false);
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

  const deriveMemoryScope = (conv: Conversation | null): string => {
    if (conv?.project_id?.trim()) return conv.project_id.trim();
    if (isEweTag(conv?.active_bot_tag)) return "ewe";
    const pid = (conv as any)?.parent_conversation_id;
    const standingId = standingSession()?.id;
    if (typeof pid === "string" && pid && standingId && pid === standingId) {
      return "ewe";
    }
    return "global";
  };

  const refreshMemory = async (scope: string) => {
    try {
      const [memRes, candRes] = await Promise.all([
        host.call<any>("v1.memory.get", { scope }),
        host.call<any>("v1.memory.candidate.get", { scope }).catch(() => null),
      ]);
      const list = Array.isArray(memRes?.entries) ? memRes.entries : [];
      let decisions = 0;
      let facts = 0;
      let lessons = 0;
      for (const e of list) {
        if (e?.kind === "decision") decisions += 1;
        else if (e?.kind === "fact") facts += 1;
        else if (e?.kind === "lesson") lessons += 1;
      }
      memorySummary.set({
        scope,
        total: list.length,
        limit: typeof memRes?.limit === "number" ? memRes.limit : 150,
        decisions,
        facts,
        lessons,
        hasCandidate: Boolean(candRes?.hasCandidate),
      });
    } catch {}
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
    const scope = deriveMemoryScope(nextConv);
    if (scope !== memorySummary().scope) {
      void refreshMemory(scope);
    }
  };

  const refresh = async () => {
    try {
      const st = await agent.getActive();
      applyAgentState(st);
      await refreshMemory(deriveMemoryScope(st?.conversation ?? null));
    } catch {}
    try {
      const list = await host.call<NavigatorProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(list)) projects.set(list);
    } catch {}
    try {
      const tasksRes = await host.call<any>("v1.task.checkpoint.list", {});
      checkpointsCount.set(Array.isArray(tasksRes?.items) ? tasksRes.items.length : 0);
    } catch {}
  };

  agent.onChange(applyAgentState);
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) projects.set(list);
  });
  host.on("v1.memory.changed", () => {
    void refreshMemory(memorySummary().scope);
  });
  host.on("v1.tasks.changed", (payload: any) => {
    if (Array.isArray(payload?.items)) checkpointsCount.set(payload.items.length);
  });

  void refresh();

  const projectMap = () => {
    const map: Record<string, string> = {};
    for (const p of projects()) map[p.id] = p.name;
    return map;
  };

  const standingSession = (): Conversation | null =>
    sessions().find((s) => isEweTag(s.active_bot_tag)) ?? null;

  const childrenByParent = () => {
    const map: Record<string, Conversation[]> = {};
    for (const s of sessions()) {
      const pid = (s as any).parent_conversation_id;
      if (typeof pid === "string" && pid) {
        if (!map[pid]) map[pid] = [];
        map[pid].push(s);
      }
    }
    return map;
  };

  const topLevelSessions = () => {
    const standingId = standingSession()?.id;
    return sessions().filter((s) => {
      if (s.id === standingId) return false;
      const pid = (s as any).parent_conversation_id;
      if (!pid) return true;
      // 常驻 `@ewe` 直接派发的任务会话（如 `@coordinator`）提升为 `IN FLIGHT` 一级卡片，
      // 其下再派发的设计/开发/审查子 Agent 通过 `childrenByParent` 缩进挂在该卡片下方。
      return Boolean(standingId && pid === standingId);
    });
  };

  const landedSessions = () =>
    topLevelSessions().filter((s) => {
      const hasDiff = (s.diff_added ?? 0) > 0 || (s.diff_removed ?? 0) > 0;
      return s.turn_state === "completed" && hasDiff;
    });

  const concludedSessions = () => {
    const now = Date.now();
    const cutoff = now - 3 * 86_400_000;
    return topLevelSessions().filter((s) => {
      const ext = s as any;
      if (ext.concluded === true) return true;
      const st = sessionStatus(s);
      if (st !== "idle") return false;
      return Boolean(s.updated_at && s.updated_at >= 1_000_000_000_000 && s.updated_at < cutoff);
    });
  };

  const inFlightSessions = () => {
    const concludedSet = new Set(concludedSessions().map((s) => s.id));
    return topLevelSessions().filter((s) => !concludedSet.has(s.id));
  };

  const openSession = async (id: string) => {
    menuSessionId.set(null);
    confirmDeleteId.set(null);
    const st = await agent.setActive({ conversationId: id });
    applyAgentState(st);
  };

  const startNewSession = async () => {
    menuSessionId.set(null);
    confirmDeleteId.set(null);
    const st = await agent.setActive({ conversationId: null });
    applyAgentState(st);
  };

  const openStandingEwe = async () => {
    const existing = standingSession();
    if (existing) {
      await openSession(existing.id);
      return;
    }
    const st = await agent.setActive({ conversationId: null });
    applyAgentState(st);
    if (st?.activeConversationId) {
      try {
        const upd = await agent.update({
          conversationId: st.activeConversationId,
          botTag: "ewe",
          title: "EWE Coordinator",
        });
        if (upd?.sessions) sessions.set(upd.sessions);
      } catch {}
    }
  };

  const openMemoryPanel = async () => {
    await run("stack.select", { stackId: rightStackId, blockId: "studio-memory" });
  };

  const openTasksSurface = async () => {
    await run("stack.select", { stackId: surfaceStackId, blockId: "surface-tasks" });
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

  const standingStatus = () => {
    const s = standingSession();
    if (!s) return { text: "idle", color: colors.dim, ago: "now" };
    const st = sessionStatus(s);
    const ago = formatStudioAgo(s.updated_at) || "now";
    if (st === "running") return { text: "working", color: colors.working, ago };
    if (st === "waiting_permission") return { text: "waiting", color: colors.blocked, ago };
    if (st === "failed") return { text: "failed", color: colors.blocked, ago };
    return { text: "idle", color: colors.dim, ago };
  };

  const summarySnippet = () => extractSummarySnippet(activeConversation());

  const renderStatusDot = (status: ReturnType<typeof sessionStatus>) => {
    const dotColor =
      status === "running"
        ? colors.working
        : status === "waiting_permission" || status === "failed"
          ? colors.blocked
          : colors.done;
    return (
      <View
        class="rounded-full"
        style={{
          width: 6,
          height: 6,
          backgroundColor: status === "idle" ? colors.idle : dotColor,
        }}
      />
    );
  };

  const statusTextInfo = (item: Conversation) => {
    const st = sessionStatus(item);
    if (st === "running") return { label: "working", color: colors.working };
    if (st === "waiting_permission") return { label: "waiting", color: colors.blocked };
    if (st === "failed") return { label: "failed", color: colors.blocked };
    if (item.turn_state === "completed") return { label: "done", color: colors.done };
    return { label: "idle", color: colors.dim };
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
        <View class="flex-col">
          {/* Standing Agent Row: EWE @ewe */}
          <View class="px-2 py-1.5 border-b" style={{ borderColor: colors.border }}>
            <Button
              variant="ghost"
              testID="studio-standing-ewe"
              class="w-full px-2 py-1.5 rounded-lg flex-row items-center gap-2.5"
              style={{
                backgroundColor:
                  standingSession()?.id && standingSession()?.id === activeConversationId()
                    ? colors.raised
                    : "transparent",
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={openStandingEwe}
            >
              <View
                class="w-6 h-6 rounded-md border items-center justify-center"
                style={{
                  backgroundColor: colors.surface,
                  borderColor: colors.border,
                }}
              >
                <Text
                  class="font-mono"
                  style={{ fontSize: 11, fontWeight: "700", color: colors.accent }}
                >
                  E
                </Text>
              </View>
              <View class="flex-1 flex-col gap-0.5" style={{ minWidth: 0 }}>
                <View class="flex-row items-center gap-1.5">
                  <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                    EWE
                  </Text>
                  <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                    @ewe
                  </Text>
                </View>
                <View class="flex-row items-center justify-between">
                  <Text
                    class="font-mono"
                    style={{ fontSize: 10.5, color: standingStatus().color }}
                  >
                    {standingStatus().text}
                  </Text>
                  <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                    {standingStatus().ago}
                  </Text>
                </View>
              </View>
            </Button>
          </View>

          {/* Tasks / Checkpoints + LANDED section */}
          <If when={checkpointsCount() > 0 || landedSessions().length > 0}>
            <View class="px-2 py-1.5 border-b flex-col gap-1" style={{ borderColor: colors.border }}>
              <If when={checkpointsCount() > 0}>
                <Button
                  variant="ghost"
                  testID="studio-sidebar-tasks-row"
                  class="w-full px-2 py-1 rounded-md flex-row items-center justify-between"
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={openTasksSurface}
                >
                  <View class="flex-row items-center gap-2">
                    <Icon name="scheduled" size={13} color={colors.working} />
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      Tasks
                    </Text>
                  </View>
                  <Text class="font-mono" style={{ fontSize: 10.5, color: colors.working }}>
                    {`${checkpointsCount()} active`}
                  </Text>
                </Button>
              </If>

              <If when={landedSessions().length > 0}>
                <View class="flex-col gap-0.5">
                  <Button
                    variant="ghost"
                    class="w-full px-1.5 py-0.5 rounded flex-row items-center gap-1"
                    onPress={() => landedOpen.update((v) => !v)}
                  >
                    <Icon
                      name={landedOpen() ? "chevronDown" : "chevronRight"}
                      size={11}
                      color={colors.dim}
                    />
                    <Text
                      class="font-mono"
                      style={{
                        fontSize: 10,
                        fontWeight: "600",
                        letterSpacing: 0.9,
                        color: colors.dim,
                      }}
                    >
                      {`LANDED  ${landedSessions().length}`}
                    </Text>
                  </Button>

                  <If when={landedOpen()}>
                    <View class="flex-col gap-0.5">
                      <Each
                        of={landedAll() ? landedSessions() : landedSessions().slice(0, 5)}
                        key={(s) => `landed-${s.id}`}
                      >
                        {(item) => {
                          const tag = () => deriveFeatureTag(item(), projectMap());
                          const tagColor = () => hashTagColor(tag());
                          const isDark = () => themeMeta().is_dark;
                          return (
                            <Button
                              variant="ghost"
                              class="w-full px-2 rounded-md flex-row items-center justify-between gap-1.5"
                              style={{ height: 24 }}
                              hoverStyle={{ backgroundColor: colors.hover }}
                              onPress={() => openSession(item().id)}
                            >
                              <View
                                class="px-1.5 rounded flex-row items-center"
                                style={{
                                  height: 17,
                                  backgroundColor: withAlpha(tagColor(), isDark() ? 0.16 : 0.12),
                                }}
                              >
                                <Text
                                  class="font-mono"
                                  style={{
                                    fontSize: 10,
                                    fontWeight: "500",
                                    color: tagColor(),
                                    numberOfLines: 1,
                                  }}
                                >
                                  {tag()}
                                </Text>
                              </View>
                              <View class="flex-row items-center gap-1.5">
                                <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                                  {`+${item().diff_added ?? 0} -${item().diff_removed ?? 0}`}
                                </Text>
                                <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                                  {formatStudioAgo(item().updated_at)}
                                </Text>
                              </View>
                            </Button>
                          );
                        }}
                      </Each>

                      <If when={landedSessions().length > 5}>
                        <Button
                          variant="ghost"
                          class="px-2 py-0.5 rounded self-start"
                          onPress={() => landedAll.update((v) => !v)}
                        >
                          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                            {landedAll()
                              ? "Show fewer"
                              : `+${landedSessions().length - 5} more`}
                          </Text>
                        </Button>
                      </If>
                    </View>
                  </If>
                </View>
              </If>
            </View>
          </If>

          {/* Memory Summary Card */}
          <View class="px-2 py-2 border-b" style={{ borderColor: colors.border }}>
            <Button
              variant="ghost"
              testID="studio-sidebar-memory-card"
              class="w-full px-2 py-1.5 rounded-lg flex-col items-stretch gap-1"
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={openMemoryPanel}
            >
              <View class="w-full flex-row items-center justify-between gap-2">
                <View class="flex-row items-center gap-2">
                  <Icon name="brain" size={14} color={colors.muted} />
                  <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                    Memory
                  </Text>
                  <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                    {`${memorySummary().total}/${memorySummary().limit}`}
                  </Text>
                </View>
                <If when={memorySummary().hasCandidate}>
                  <View
                    class="rounded-full"
                    style={{ width: 6, height: 6, backgroundColor: colors.working }}
                  />
                </If>
              </View>
              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                {`${memorySummary().decisions} decisions · ${memorySummary().facts} facts · ${memorySummary().lessons} lessons`}
              </Text>
              <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                {memorySummary().hasCandidate
                  ? `scope: ${memorySummary().scope} · candidate diff ready`
                  : `scope: ${memorySummary().scope}`}
              </Text>
            </Button>
          </View>

          {/* IN FLIGHT Branch & Subagent Tree */}
          <View class="px-1.5 py-2 flex-col gap-1">
            <Button
              variant="ghost"
              class="w-full px-1.5 py-0.5 rounded flex-row items-center gap-1"
              onPress={() => inFlightOpen.update((v) => !v)}
            >
              <Icon
                name={inFlightOpen() ? "chevronDown" : "chevronRight"}
                size={11}
                color={colors.dim}
              />
              <Text
                class="font-mono"
                style={{
                  fontSize: 10,
                  fontWeight: "600",
                  letterSpacing: 0.9,
                  color: colors.dim,
                }}
              >
                {`IN FLIGHT  ${inFlightSessions().length}`}
              </Text>
            </Button>

            <If when={inFlightOpen()}>
              <If
                when={inFlightSessions().length > 0}
                else={
                  <View class="px-2.5 py-3">
                    <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                      No active conversations
                    </Text>
                  </View>
                }
              >
                <View class="flex-col gap-1">
                  <Each of={inFlightSessions()} key={(s) => s.id}>
                    {(item) => {
                      const isActive = () => activeConversationId() === item().id;
                      const isEditing = () => editingId() === item().id;
                      const isMenuOpen = () => menuSessionId() === item().id;
                      const isConfirmDelete = () => confirmDeleteId() === item().id;
                      const status = () => sessionStatus(item());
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
                                class="w-full rounded-lg flex-col py-1"
                                style={{
                                  backgroundColor: isActive() ? colors.raised : "transparent",
                                }}
                              >
                                <View class="w-full flex-row items-start pr-1">
                                  <Button
                                    variant="ghost"
                                    testID={`studio-session-${item().id}`}
                                    class="flex-1 px-2 py-0.5 rounded-lg flex-col items-stretch gap-1"
                                    style={{ backgroundColor: "transparent" }}
                                    onPress={() => openSession(item().id)}
                                  >
                                    {/* Line 1: dot + title */}
                                    <View class="w-full flex-row items-center gap-1.5">
                                      {renderStatusDot(status())}
                                      <Text
                                        class={isActive() ? "flex-1 text-xs font-medium" : "flex-1 text-xs"}
                                        style={{
                                          color: isActive() ? colors.foreground : colors.muted,
                                          numberOfLines: 1,
                                        }}
                                      >
                                        {sessionDisplayTitle(item())}
                                      </Text>
                                    </View>

                                    {/* Line 2: tag + status + time */}
                                    <View class="w-full flex-row items-center justify-between gap-1.5 pl-3">
                                      <View class="flex-1 flex-row items-center gap-1.5" style={{ minWidth: 0 }}>
                                        <View
                                          class="px-1.5 rounded flex-row items-center"
                                          style={{
                                            height: 16,
                                            backgroundColor: withAlpha(tagColor(), isDark() ? 0.16 : 0.12),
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
                                          style={{ fontSize: 10.5, color: stInfo().color }}
                                        >
                                          {stInfo().label}
                                        </Text>
                                      </View>
                                      <If when={Boolean(relTime())}>
                                        <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                                          {relTime()}
                                        </Text>
                                      </If>
                                    </View>

                                    {/* Optional Line 3: diff summary */}
                                    <If when={hasDiff()}>
                                      <View class="w-full flex-row items-center gap-1.5 pl-3">
                                        <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                                          {`+${item().diff_added ?? 0} -${item().diff_removed ?? 0} edits`}
                                        </Text>
                                      </View>
                                    </If>
                                  </Button>

                                  <Button
                                    variant="icon"
                                    class="w-5 h-5 mt-0.5 rounded flex-row items-center justify-center"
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

                                {/* Nested Subagent tree rows */}
                                <If when={subagents().length > 0}>
                                  <View class="flex-col pl-4 pr-2 pt-0.5 gap-0.5">
                                    <Each of={subagents()} key={(sub) => sub.id}>
                                      {(sub) => {
                                        const subColor = () =>
                                          sub().status === "running"
                                            ? colors.working
                                            : sub().status === "failed"
                                              ? colors.blocked
                                              : colors.done;
                                        return (
                                          <Button
                                            variant="ghost"
                                            class="w-full px-1 py-0.5 rounded flex-row items-center justify-between gap-1.5"
                                            style={{ height: 20 }}
                                            onPress={() => {
                                              if (sub().conversationId) {
                                                void openSession(sub().conversationId!);
                                              } else {
                                                void openSession(item().id);
                                              }
                                            }}
                                          >
                                            <View class="flex-1 flex-row items-center gap-1" style={{ minWidth: 0 }}>
                                              <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                                                └
                                              </Text>
                                              <Icon
                                                name={
                                                  sub().status === "running"
                                                    ? "spark"
                                                    : sub().status === "failed"
                                                      ? "xCircle"
                                                      : "checkCircle"
                                                }
                                                size={10}
                                                color={subColor()}
                                              />
                                              <Text
                                                class="flex-1 font-mono"
                                                style={{
                                                  fontSize: 10.5,
                                                  color: colors.dim,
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
                                              {sub().status === "running"
                                                ? "working"
                                                : sub().status === "failed"
                                                  ? "failed"
                                                  : "done"}
                                            </Text>
                                          </Button>
                                        );
                                      }}
                                    </Each>
                                  </View>
                                </If>
                              </View>
                            }
                          >
                            {/* Inline rename */}
                            <View
                              class="mx-1 px-1.5 py-1 rounded-lg border flex-row items-center gap-1"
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

                          {/* Action menu */}
                          <If when={isMenuOpen() && !isEditing()}>
                            <View
                              class="mx-1 mb-1 p-1 rounded-lg border flex-col gap-0.5"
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

      {/* Bottom fixed summary snippet (max 4 lines) */}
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

      {/* Collapsible CONCLUDED footer */}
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
                fontSize: 10,
                fontWeight: "600",
                letterSpacing: 0.9,
                color: colors.dim,
              }}
            >
              {`CONCLUDED · ${concludedSessions().length}`}
            </Text>
          </View>
        </Button>

        <If when={concludedOpen() && concludedSessions().length > 0}>
          <Scroll style={{ maxHeight: 160 }}>
            <View class="flex-col px-2 pb-1.5 gap-0.5">
              <Each of={concludedSessions()} key={(s) => `conc-${s.id}`}>
                {(item) => (
                  <Button
                    variant="ghost"
                    class="w-full h-6 px-2 rounded flex-row items-center justify-between gap-2"
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => openSession(item().id)}
                  >
                    <Text
                      class="flex-1 text-xs"
                      style={{ color: colors.dim, numberOfLines: 1 }}
                    >
                      {sessionDisplayTitle(item())}
                    </Text>
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                      {formatStudioAgo(item().updated_at)}
                    </Text>
                  </Button>
                )}
              </Each>
            </View>
          </Scroll>
        </If>
      </View>

      {/* Standard / Studio layout mode switcher (no theme/settings buttons per spec) */}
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
