import { ErrorBoundary, Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import {
  __component,
  __PanelContext as PanelContext,
  agent,
  call,
  filterSessionsByScope,
  theme,
  workspace,
  type Conversation,
  type UiContextSnapshot,
} from "ewe";
import { Icon, type IconName } from "ewe/ui";
import type { CompanionHostBridge } from "./bubble";

type RightTab = "activity" | "memory" | "subagents" | "system";
type ActivityFilter = "all" | "landed" | "branches" | "problems";
type ActivityRange = "24h" | "7d" | "all";

interface ActivityItem {
  id: string;
  kind: string;
  title: string;
  tag: string;
  added?: number;
  removed?: number;
  updated_at?: number;
}

interface MemoryIndexInfo {
  total: number;
  limit: number;
  byCategory: Record<string, number>;
  hasCandidate: boolean;
}

function relativeTime(ts?: number | null): string {
  if (!ts || ts <= 0) return "";
  const now = Date.now();
  const diff = Math.max(0, Math.floor((now - ts) / 1000));
  if (diff < 60) return "just now";
  if (diff < 3600) return `${Math.floor(diff / 60)}m`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h`;
  return `${Math.floor(diff / 86400)}d`;
}

function createEphemeralPanelClient(propsObj: Record<string, any>) {
  const mem = new Map<string, unknown>();
  return {
    props: propsObj,
    storage: {
      get: async (k: string) => (mem.has(k) ? mem.get(k) : null),
      set: async (k: string, v: unknown) => {
        mem.set(k, v);
        return { ok: true };
      },
      remove: async (k: string) => ({ ok: true, removed: mem.delete(k) }),
    },
  };
}

export function EweConsole(props: {
  bridge: CompanionHostBridge;
  initialConversationId?: string | null;
  standaloneWindow?: boolean;
}) {
  const colors = theme();
  const selectedId = signal<string | null>(
    props.initialConversationId || agent.activeConversationIdForScope("ewe") || null,
  );
  const rightTab = signal<RightTab>("activity");
  const fullSystemView = signal(false);
  const landedCollapsed = signal(false);
  const inFlightCollapsed = signal(false);
  const concludedCollapsed = signal(true);
  const actFilter = signal<ActivityFilter>("all");
  const actRange = signal<ActivityRange>("7d");
  const activities = signal<ActivityItem[]>([]);
  const memoryInfo = signal<MemoryIndexInfo>({
    total: 0,
    limit: 150,
    byCategory: {},
    hasCandidate: false,
  });
  const devPanelSnap = signal<any>(null);
  const draft = signal("");
  const includeUiCtx = signal(true);
  const sending = signal(false);
  const sendError = signal<string | null>(null);

  const eweSessions = () => filterSessionsByScope(agent.sessions(), "ewe");
  const mainEweThread = () =>
    eweSessions().find(
      (s) => s.thread_type === "ewe" || s.active_bot_tag?.toLowerCase() === "ewe",
    ) ?? null;

  const coordinatorThreads = () => {
    const mainId = mainEweThread()?.id;
    return eweSessions().filter((s) => s.id !== mainId);
  };

  const landedThreads = () =>
    coordinatorThreads().filter(
      (s) =>
        s.turn_state === "completed" &&
        ((s.diff_added ?? 0) > 0 || (s.diff_removed ?? 0) > 0),
    );

  const inFlightThreads = () =>
    coordinatorThreads().filter((s) => !s.concluded);

  const concludedThreads = () =>
    coordinatorThreads().filter((s) => Boolean(s.concluded));

  const currentThread = (): Conversation | null => {
    const id = selectedId() || agent.activeConversationIdForScope("ewe");
    if (id) {
      const hit = eweSessions().find((s) => s.id === id);
      if (hit) return hit;
    }
    return mainEweThread() ?? eweSessions()[0] ?? null;
  };

  const latestReplySnippet = () => {
    const msgs = currentThread()?.messages ?? [];
    for (let i = msgs.length - 1; i >= 0; i--) {
      if (msgs[i].role === "assistant" && msgs[i].content.trim()) {
        return msgs[i].content.trim();
      }
    }
    return "暂无回复";
  };

  const activeEweRunningCount = () =>
    eweSessions().filter(
      (s) => s.turn_state === "running" || s.turn_state === "waiting_permission",
    ).length;

  const refreshMeta = async () => {
    try {
      const rangeMs =
        actRange() === "24h"
          ? Date.now() - 86_400_000
          : actRange() === "7d"
            ? Date.now() - 7 * 86_400_000
            : null;
      const [actRes, memRes, candRes, devRes] = await Promise.all([
        call<any>("v1.activity.list", {
          scope: "ewe",
          filter: actFilter(),
          sinceMs: rangeMs,
          limit: 50,
        }).catch(() => ({ items: [] })),
        call<any>("v1.memory.index", { scope: "ewe" }).catch(() => null),
        call<any>("v1.memory.candidate.get", { scope: "ewe" }).catch(() => null),
        call<any>("v1.devtools.panel.get", {}).catch(() => null),
      ]);
      if (Array.isArray(actRes?.items)) {
        activities.set(actRes.items);
      }
      if (memRes) {
        const entries = Array.isArray(memRes.entries) ? memRes.entries : [];
        const byCat: Record<string, number> = {};
        for (const e of entries) {
          const cat = String(e.category || "fact");
          byCat[cat] = (byCat[cat] || 0) + 1;
        }
        memoryInfo.set({
          total: entries.length,
          limit: Number(memRes.limit) || 150,
          byCategory: byCat,
          hasCandidate: Boolean(candRes?.candidate),
        });
      }
      if (devRes) devPanelSnap.set(devRes);
    } catch {}
  };

  void refreshMeta();

  const selectThread = async (id: string) => {
    fullSystemView.set(false);
    selectedId.set(id);
    await agent.setActive({ conversationId: id, scope: "ewe" }).catch(() => {});
  };

  const selectMainEwe = async () => {
    fullSystemView.set(false);
    const existing = mainEweThread();
    if (existing) {
      await selectThread(existing.id);
      return;
    }
    const created = await agent.setActive({
      conversationId: null,
      scope: "ewe",
      threadType: "ewe",
      botTag: "ewe",
    });
    selectedId.set(created.activeByScope?.ewe ?? null);
  };

  const stopAllEwe = async () => {
    for (const s of eweSessions()) {
      if (s.turn_state === "running" || s.turn_state === "waiting_permission") {
        await agent.cancel({ conversationId: s.id }).catch(() => {});
      }
    }
  };

  const handleSend = async () => {
    const text = draft().trim();
    if (!text || sending()) return;
    sending.set(true);
    sendError.set(null);
    try {
      let uiContext: UiContextSnapshot | undefined;
      if (includeUiCtx()) {
        const hostCtx = props.bridge.getUiContext
          ? await props.bridge.getUiContext().catch(() => null)
          : await call<any>("v1.companion.ui_context.get", {}).catch(() => null);
        const chrome = workspace.chrome();
        uiContext = {
          workspaceMode: (hostCtx?.workspaceMode || chrome?.mode || "chat") as "chat" | "code",
          activeSurface: hostCtx?.activeSurface || chrome?.activeSurface || "pane-chat",
          activePanelId: hostCtx?.activePanelId ?? chrome?.activePanelId ?? null,
          layoutSlots: Array.isArray(hostCtx?.layoutSlots) ? hostCtx.layoutSlots : undefined,
          recentErrors: (props.bridge.getRecentErrors?.() ?? []).slice(0, 5),
        };
      }
      let target = currentThread();
      let convId = target?.id;
      const botTag = target?.active_bot_tag || "ewe";
      const threadType = target?.thread_type || "ewe";
      if (!convId) {
        const created = await agent.setActive({
          conversationId: null,
          scope: "ewe",
          threadType: "ewe",
          botTag: "ewe",
        });
        convId = created.activeByScope?.ewe;
        selectedId.set(convId ?? null);
      }
      await agent.send({
        conversationId: convId,
        text,
        scope: "ewe",
        threadType,
        botTag,
        uiContext,
      });
      draft.set("");
      void refreshMeta();
    } catch (err: any) {
      sendError.set(String(err?.message || err));
    } finally {
      sending.set(false);
    }
  };

  const renderEmbeddedExtension = (extKey: string, panelProps: Record<string, any>) => {
    const Panel = __component(extKey);
    if (!Panel) {
      return (
        <View class="p-4">
          <Text class="text-xs" style={{ color: colors.muted }}>
            {`正在加载 ${extKey}…`}
          </Text>
        </View>
      );
    }
    const client = createEphemeralPanelClient(panelProps);
    return (
      <ErrorBoundary
        fallback={(err) => (
          <View class="p-4">
            <Text class="text-xs" style={{ color: colors.blocked }}>
              {String(err?.message || err)}
            </Text>
          </View>
        )}
      >
        <PanelContext.Provider value={client}>
          <Panel />
        </PanelContext.Provider>
      </ErrorBoundary>
    );
  };

  const RIGHT_TABS: Array<{ id: RightTab; label: string; icon: IconName }> = [
    { id: "activity", label: "Activity", icon: "activity" },
    { id: "memory", label: "Memory", icon: "brain" },
    { id: "subagents", label: "Subagents", icon: "layers" },
    { id: "system", label: "System & Preview", icon: "cpu" },
  ];

  return (
    <View
      testID="pixel-ewe-l2"
      class="flex-1 flex-col min-w-0 min-h-0"
      style={{ backgroundColor: colors.background }}
    >
      {/* Top Bar */}
      <View
        class="flex-row items-center justify-between px-3 border-b"
        style={{
          height: 38,
          backgroundColor: colors.chrome,
          borderColor: colors.border,
        }}
      >
        <View class="flex-row items-center gap-2">
          <View class="px-1.5 py-0.5 rounded" style={{ backgroundColor: colors.accent }}>
            <Text
              class="font-mono"
              style={{ fontSize: 10, fontWeight: "700", color: colors.accent_foreground }}
            >
              E
            </Text>
          </View>
          <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
            @ewe Ultimate Console
          </Text>
          <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
            {fullSystemView()
              ? "System / DevTools"
              : currentThread()?.title || "@ewe"}
          </Text>
        </View>
        <View class="flex-row items-center gap-1.5">
          <Button
            testID="pixel-ewe-l2-system-toggle"
            class="px-2 py-1 rounded flex-row items-center gap-1"
            style={
              fullSystemView()
                ? { backgroundColor: colors.accent, color: colors.accent_foreground }
                : { backgroundColor: "transparent", color: colors.muted }
            }
            hoverStyle={
              fullSystemView() ? { opacity: 0.9 } : { backgroundColor: colors.hover }
            }
            onPress={() => fullSystemView.set(!fullSystemView())}
          >
            <Icon
              name="cpu"
              size={12}
              color={fullSystemView() ? colors.accent_foreground : colors.muted}
            />
            <Text
              class="text-xs"
              style={{
                color: fullSystemView() ? colors.accent_foreground : colors.muted,
              }}
            >
              {fullSystemView() ? "返回对话" : "System ↗"}
            </Text>
          </Button>
          <If when={!props.standaloneWindow}>
            <Button
              testID="pixel-ewe-l2-close"
              class="w-7 h-7"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              accessibilityLabel="关闭控制面"
              onPress={() => props.bridge.onCloseConsole?.()}
            >
              <Icon name="close" size={14} color={colors.muted} />
            </Button>
          </If>
        </View>
      </View>

      {/* Body: Full-width System/DevTools OR 3-column Ultimate layout */}
      <If
        when={fullSystemView()}
        else={
          <View class="flex-1 flex-row min-w-0 min-h-0">
            {/* Left Sidebar (280px, Ultimate high-density) */}
            <View
              testID="pixel-ewe-l2-sidebar"
              class="flex-col border-r min-h-0"
              style={{
                width: 280,
                backgroundColor: colors.chrome,
                borderColor: colors.border,
              }}
            >
              <Scroll class="flex-1">
                <View class="flex-col p-2 gap-2">
                  {/* 1. Permanent EWE @ewe row */}
                  <Button
                    testID="pixel-ewe-l2-main-row"
                    class="w-full px-2.5 py-2 rounded-lg border flex-row items-center justify-between"
                    style={{
                      backgroundColor:
                        currentThread()?.id === mainEweThread()?.id
                          ? colors.selected
                          : colors.surface,
                      borderColor: colors.border,
                      color: colors.muted,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => void selectMainEwe()}
                  >
                    <View class="flex-row items-center gap-2 min-w-0 flex-1">
                      <View
                        class="px-1.5 py-0.5 rounded"
                        style={{ backgroundColor: colors.accent }}
                      >
                        <Text
                          class="font-mono"
                          style={{
                            fontSize: 10,
                            fontWeight: "700",
                            color: colors.accent_foreground,
                          }}
                        >
                          [E]
                        </Text>
                      </View>
                      <View class="flex-col min-w-0 flex-1">
                        <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                          EWE @ewe
                        </Text>
                        <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                          {mainEweThread()?.turn_state || "ready"}
                        </Text>
                      </View>
                    </View>
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                      {relativeTime(mainEweThread()?.updated_at)}
                    </Text>
                  </Button>

                  {/* 2. LANDED collapsible group (auto-hidden when empty) */}
                  <If when={landedThreads().length > 0}>
                    <View class="flex-col gap-1">
                      <Button
                        class="w-full flex-row items-center justify-between px-1.5 py-1"
                        style={{ backgroundColor: "transparent", color: colors.muted }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        onPress={() => landedCollapsed.set(!landedCollapsed())}
                      >
                        <Text class="font-mono" style={{ fontSize: 10, color: colors.done }}>
                          {`${landedCollapsed() ? "▸" : "▾"} LANDED ${landedThreads().length}`}
                        </Text>
                      </Button>
                      <If when={!landedCollapsed()}>
                        <Each of={landedThreads()} key={(t) => t.id}>
                          {(item) => (
                            <Button
                              class="w-full px-2 py-1.5 rounded-md flex-row items-center justify-between gap-1"
                              style={{
                                backgroundColor:
                                  currentThread()?.id === item().id
                                    ? colors.selected
                                    : "transparent",
                                color: colors.muted,
                              }}
                              hoverStyle={{ backgroundColor: colors.hover }}
                              onPress={() => void selectThread(item().id)}
                            >
                              <Text
                                class="text-xs flex-1"
                                numberOfLines={1}
                                style={{ color: colors.foreground }}
                              >
                                {item().title || item().id}
                              </Text>
                              <Text class="font-mono" style={{ fontSize: 10, color: colors.done }}>
                                {`+${item().diff_added ?? 0} -${item().diff_removed ?? 0}`}
                              </Text>
                            </Button>
                          )}
                        </Each>
                      </If>
                    </View>
                  </If>

                  {/* 3. Memory summary card */}
                  <Button
                    testID="pixel-ewe-l2-memory-card"
                    class="w-full p-2.5 rounded-lg border flex-col gap-1"
                    style={{
                      backgroundColor: colors.surface,
                      borderColor: colors.border,
                      color: colors.muted,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => rightTab.set("memory")}
                  >
                    <View class="flex-row items-center justify-between w-full">
                      <View class="flex-row items-center gap-1.5">
                        <Icon name="brain" size={13} color={colors.accent} />
                        <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                          Memory
                        </Text>
                        <If when={memoryInfo().hasCandidate}>
                          <View
                            class="rounded-full"
                            style={{
                              width: 7,
                              height: 7,
                              backgroundColor: colors.working,
                            }}
                          />
                        </If>
                      </View>
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                        {`${memoryInfo().total}/${memoryInfo().limit}`}
                      </Text>
                    </View>
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.muted }}>
                      {`decisions ${memoryInfo().byCategory.decision || 0} · facts ${memoryInfo().byCategory.fact || 0} · lessons ${memoryInfo().byCategory.lesson || 0}`}
                    </Text>
                  </Button>

                  {/* 4. IN FLIGHT @coordinator threads */}
                  <View class="flex-col gap-1">
                    <Button
                      class="w-full flex-row items-center justify-between px-1.5 py-1"
                      style={{ backgroundColor: "transparent", color: colors.muted }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => inFlightCollapsed.set(!inFlightCollapsed())}
                    >
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                        {`${inFlightCollapsed() ? "▸" : "▾"} IN FLIGHT ${inFlightThreads().length}`}
                      </Text>
                    </Button>
                    <If when={!inFlightCollapsed()}>
                      <If
                        when={inFlightThreads().length > 0}
                        else={
                          <Text class="px-2 py-1 text-xs" style={{ color: colors.dim }}>
                            暂无进行中的后台演进任务
                          </Text>
                        }
                      >
                        <Each of={inFlightThreads()} key={(t) => t.id}>
                          {(item) => {
                            const waiting = () =>
                              (item().pending_permissions?.length ?? 0) > 0 ||
                              item().turn_state === "waiting_permission";
                            const subCount = () => item().subagent_runs?.length ?? 0;
                            return (
                              <Button
                                class="w-full px-2 py-1.5 rounded-md flex-col gap-1"
                                style={{
                                  backgroundColor:
                                    currentThread()?.id === item().id
                                      ? colors.selected
                                      : "transparent",
                                  color: colors.muted,
                                }}
                                hoverStyle={{ backgroundColor: colors.hover }}
                                onPress={() => void selectThread(item().id)}
                              >
                                <View class="flex-row items-center justify-between gap-1 w-full">
                                  <View class="flex-row items-center gap-1.5 min-w-0 flex-1">
                                    <View
                                      class="rounded-full"
                                      style={{
                                        width: 6,
                                        height: 6,
                                        backgroundColor: waiting()
                                          ? colors.blocked
                                          : item().turn_state === "running"
                                            ? colors.working
                                            : colors.idle,
                                      }}
                                    />
                                    <Text
                                      class="text-xs flex-1"
                                      numberOfLines={1}
                                      style={{ color: colors.foreground }}
                                    >
                                      {item().title || item().id}
                                    </Text>
                                  </View>
                                  <Text class="font-mono" style={{ fontSize: 9.5, color: colors.dim }}>
                                    {relativeTime(item().updated_at)}
                                  </Text>
                                </View>
                                <View class="flex-row items-center gap-1.5 flex-wrap">
                                  <If when={Boolean(item().active_bot_tag)}>
                                    <Text
                                      class="font-mono"
                                      style={{ fontSize: 9.5, color: colors.accent }}
                                    >
                                      {`@${item().active_bot_tag}`}
                                    </Text>
                                  </If>
                                  <If
                                    when={
                                      item().execution_mode === "lonewolf" &&
                                      Boolean(item().lone_wolf_state)
                                    }
                                  >
                                    <Text
                                      class="font-mono"
                                      style={{
                                        fontSize: 9.5,
                                        color:
                                          item().lone_wolf_state?.phase === "paused_for_user"
                                            ? colors.working
                                            : colors.dim,
                                      }}
                                    >
                                      {`E${item().lone_wolf_state?.epoch ?? 1} · ${item().lone_wolf_state?.stepsInEpoch ?? 0}/${item().lone_wolf_policy?.maxTurnsPerEpoch ?? 50}`}
                                    </Text>
                                  </If>
                                  <If when={waiting()}>
                                    <Text
                                      class="font-mono"
                                      style={{ fontSize: 9.5, color: colors.blocked }}
                                    >
                                      waits on you
                                    </Text>
                                  </If>
                                  <If when={subCount() > 0}>
                                    <Text
                                      class="font-mono"
                                      style={{ fontSize: 9.5, color: colors.accent }}
                                    >
                                      {`● ${subCount()} agents`}
                                    </Text>
                                  </If>
                                  <If when={(item().diff_added ?? 0) > 0 || (item().diff_removed ?? 0) > 0}>
                                    <Text class="font-mono" style={{ fontSize: 9.5, color: colors.done }}>
                                      {`+${item().diff_added ?? 0} -${item().diff_removed ?? 0}`}
                                    </Text>
                                  </If>
                                </View>
                              </Button>
                            );
                          }}
                        </Each>
                      </If>
                    </If>
                  </View>
                </View>
              </Scroll>

              {/* 5. Sticky Bottom: 3-line latest reply + CONCLUDED + Telemetry strip */}
              <View
                class="flex-col border-t p-2 gap-1.5"
                style={{ borderColor: colors.border, backgroundColor: colors.surface }}
              >
                <Text
                  class="text-xs"
                  numberOfLines={3}
                  style={{ color: colors.muted }}
                >
                  {latestReplySnippet()}
                </Text>

                <If when={concludedThreads().length > 0}>
                  <Button
                    class="w-full flex-row items-center justify-between px-1 py-0.5"
                    style={{ backgroundColor: "transparent", color: colors.muted }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => concludedCollapsed.set(!concludedCollapsed())}
                  >
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                      {`${concludedCollapsed() ? "▸" : "▾"} CONCLUDED · ${concludedThreads().length}`}
                    </Text>
                  </Button>
                  <If when={!concludedCollapsed()}>
                    <Each of={concludedThreads()} key={(t) => t.id}>
                      {(item) => (
                        <Button
                          class="w-full px-2 py-1 rounded flex-row items-center justify-between"
                          style={{ backgroundColor: "transparent", color: colors.muted }}
                          hoverStyle={{ backgroundColor: colors.hover }}
                          onPress={() => void selectThread(item().id)}
                        >
                          <Text class="text-xs" numberOfLines={1} style={{ color: colors.muted }}>
                            {item().title || item().id}
                          </Text>
                        </Button>
                      )}
                    </Each>
                  </If>
                </If>

                <View class="flex-row items-center justify-between pt-1 border-t" style={{ borderColor: colors.border }}>
                  <Text class="font-mono" style={{ fontSize: 10, color: colors.done }}>
                    {`● live · ${eweSessions().length} threads`}
                  </Text>
                  <If when={activeEweRunningCount() > 0}>
                    <Button
                      class="px-1.5 py-0.5 rounded flex-row items-center gap-1"
                      style={{ backgroundColor: "transparent", color: colors.muted }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => void stopAllEwe()}
                    >
                      <Icon name="stop" size={10} color={colors.blocked} />
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.blocked }}>
                        Stop
                      </Text>
                    </Button>
                  </If>
                </View>
              </View>
            </View>

            {/* Center Conversation Pane (bound strictly to scope="ewe") */}
            <View
              testID="pixel-ewe-l2-main"
              class="flex-1 flex-col min-w-0 min-h-0"
              style={{ backgroundColor: colors.background }}
            >
              <Scroll class="flex-1">
                <View class="flex-col gap-3 p-4">
                  <If
                    when={(currentThread()?.messages?.length ?? 0) > 0}
                    else={
                      <View class="flex-col gap-1.5 py-6 items-center">
                        <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                          @ewe 个人壳层管家与自进化总控
                        </Text>
                        <Text class="text-xs" style={{ color: colors.muted }}>
                          向 @ewe 提需求、诊断界面、派发后台 @coordinator 或审阅 Memory Diff。
                        </Text>
                      </View>
                    }
                  >
                    <Each of={currentThread()?.messages ?? []} key={(m) => m.id}>
                      {(msg) => (
                        <View
                          class="flex-col gap-1 p-3 rounded-xl border"
                          style={{
                            backgroundColor:
                              msg().role === "user" ? colors.surface : colors.chrome,
                            borderColor: colors.border,
                          }}
                        >
                          <View class="flex-row items-center justify-between">
                            <Text
                              class="font-mono"
                              style={{
                                fontSize: 10.5,
                                fontWeight: "600",
                                color: msg().role === "user" ? colors.muted : colors.accent,
                              }}
                            >
                              {msg().role === "user"
                                ? "You"
                                : `@${msg().bot_tag || currentThread()?.active_bot_tag || "ewe"}`}
                            </Text>
                          </View>
                          <Text class="text-xs" style={{ color: colors.foreground }}>
                            {msg().content || "…"}
                          </Text>
                        </View>
                      )}
                    </Each>
                  </If>
                </View>
              </Scroll>

              {/* L2 Composer (ewe-console variant) */}
              <View
                class="flex-col gap-2 p-3 border-t"
                style={{ borderColor: colors.border, backgroundColor: colors.chrome }}
              >
                <If when={Boolean(sendError())}>
                  <Text class="text-xs" style={{ color: colors.blocked }}>
                    {sendError() || ""}
                  </Text>
                </If>
                <View class="flex-row items-center justify-between gap-2">
                  <View class="flex-row items-center gap-2">
                    <View
                      class="px-2 py-0.5 rounded border"
                      style={{ borderColor: colors.border, backgroundColor: colors.surface }}
                    >
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.muted }}>
                        read-only
                      </Text>
                    </View>
                    <Button
                      class="px-2 py-0.5 rounded-full border flex-row items-center gap-1"
                      style={{
                        borderColor: includeUiCtx() ? colors.accent : colors.border,
                        backgroundColor: includeUiCtx() ? colors.surface : "transparent",
                        color: colors.muted,
                      }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => includeUiCtx.set(!includeUiCtx())}
                    >
                      <Icon
                        name="layers"
                        size={11}
                        color={includeUiCtx() ? colors.accent : colors.muted}
                      />
                      <Text class="text-xs" style={{ color: colors.foreground }}>
                        {includeUiCtx() ? "附带当前 UI 现场快照" : "不附带 UI 现场"}
                      </Text>
                    </Button>
                  </View>
                  <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                    {`scope: ewe · ${currentThread()?.id || "new"}`}
                  </Text>
                </View>
                <View class="flex-row items-end gap-2">
                  <Input
                    testID="pixel-ewe-l2-input"
                    multiline
                    submitBehavior="submit"
                    value={draft()}
                    placeholder="向 @ewe 提需求、查状态或整理记忆…"
                    class="flex-1 text-xs px-3 py-2 rounded-xl border"
                    style={{
                      minHeight: 40,
                      maxHeight: 120,
                      backgroundColor: colors.input,
                      borderColor: colors.border,
                      color: colors.foreground,
                      placeholderColor: colors.dim,
                    }}
                    onChange={(e) => draft.set(e.value)}
                    onSubmit={() => void handleSend()}
                  />
                  <Button
                    testID="pixel-ewe-l2-send"
                    disabled={sending() || !draft().trim()}
                    class="h-10 px-3 rounded-xl items-center justify-center"
                    style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                    hoverStyle={{ opacity: 0.9 }}
                    onPress={() => void handleSend()}
                  >
                    <Icon name="arrowUp" size={15} color={colors.accent_foreground} />
                  </Button>
                </View>
              </View>
            </View>

            {/* Right Sidebar (360px, 4 adaptive tabs: active icon+label, inactive icon only) */}
            <View
              testID="pixel-ewe-l2-right"
              class="flex-col border-l min-h-0"
              style={{
                width: 360,
                backgroundColor: colors.chrome,
                borderColor: colors.border,
              }}
            >
              {/* Adaptive Tab Header */}
              <View
                class="flex-row items-center justify-between px-2 border-b gap-1"
                style={{ height: 36, borderColor: colors.border }}
              >
                <View class="flex-row items-center gap-1">
                  {RIGHT_TABS.map((t) => {
                    const active = () => rightTab() === t.id;
                    return (
                      <Button
                        testID={`pixel-ewe-l2-tab-${t.id}`}
                        class="h-7 px-2 rounded-md flex-row items-center gap-1"
                        style={{
                          backgroundColor: active() ? colors.surface : "transparent",
                          color: colors.muted,
                        }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        accessibilityLabel={t.label}
                        onPress={() => {
                          rightTab.set(t.id);
                          void refreshMeta();
                        }}
                      >
                        <Icon
                          name={t.icon}
                          size={13}
                          color={active() ? colors.foreground : colors.muted}
                        />
                        <If when={active()}>
                          <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                            {t.label}
                          </Text>
                        </If>
                      </Button>
                    );
                  })}
                </View>
                <Button
                  class="px-1.5 py-0.5 rounded"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => fullSystemView.set(true)}
                >
                  <Text class="font-mono" style={{ fontSize: 10, color: colors.accent }}>
                    System ↗
                  </Text>
                </Button>
              </View>

              {/* Tab Content */}
              <View class="flex-1 flex-col min-w-0 min-h-0">
                <If when={rightTab() === "activity"}>
                  <View class="flex-col flex-1 min-h-0">
                    <View
                      class="flex-row items-center justify-between px-2.5 py-1.5 border-b gap-1"
                      style={{ borderColor: colors.border }}
                    >
                      <View class="flex-row items-center gap-1">
                        {(["all", "landed", "branches", "problems"] as ActivityFilter[]).map((f) => (
                          <Button
                            class="px-1.5 py-0.5 rounded"
                            style={{
                              backgroundColor: actFilter() === f ? colors.selected : "transparent",
                              color: colors.muted,
                            }}
                            hoverStyle={{ backgroundColor: colors.hover }}
                            onPress={() => {
                              actFilter.set(f);
                              void refreshMeta();
                            }}
                          >
                            <Text
                              class="font-mono"
                              style={{
                                fontSize: 10,
                                color: actFilter() === f ? colors.foreground : colors.muted,
                              }}
                            >
                              {f}
                            </Text>
                          </Button>
                        ))}
                      </View>
                      <View class="flex-row items-center gap-0.5">
                        {(["24h", "7d", "all"] as ActivityRange[]).map((r) => (
                          <Button
                            class="px-1 py-0.5 rounded"
                            style={{
                              backgroundColor: actRange() === r ? colors.surface : "transparent",
                              color: colors.muted,
                            }}
                            hoverStyle={{ backgroundColor: colors.hover }}
                            onPress={() => {
                              actRange.set(r);
                              void refreshMeta();
                            }}
                          >
                            <Text
                              class="font-mono"
                              style={{
                                fontSize: 9.5,
                                color: actRange() === r ? colors.foreground : colors.dim,
                              }}
                            >
                              {r}
                            </Text>
                          </Button>
                        ))}
                      </View>
                    </View>
                    <Scroll class="flex-1">
                      <View class="flex-col p-2.5 gap-1.5">
                        <If
                          when={activities().length > 0}
                          else={
                            <Text class="text-xs p-2" style={{ color: colors.muted }}>
                              暂无自进化活动事件。
                            </Text>
                          }
                        >
                          <Each of={activities()} key={(a) => a.id}>
                            {(item) => (
                              <View
                                class="flex-col gap-0.5 p-2 rounded-lg border"
                                style={{
                                  backgroundColor: colors.surface,
                                  borderColor: colors.border,
                                }}
                              >
                                <View class="flex-row items-center justify-between gap-1">
                                  <Text
                                    class="font-mono"
                                    style={{
                                      fontSize: 10,
                                      color:
                                        item().kind === "problems"
                                          ? colors.blocked
                                          : item().kind === "landed"
                                            ? colors.done
                                            : colors.accent,
                                    }}
                                  >
                                    {item().tag || item().kind}
                                  </Text>
                                  <Text class="font-mono" style={{ fontSize: 9.5, color: colors.dim }}>
                                    {relativeTime(item().updated_at)}
                                  </Text>
                                </View>
                                <Text class="text-xs" style={{ color: colors.foreground }}>
                                  {item().title}
                                </Text>
                              </View>
                            )}
                          </Each>
                        </If>
                      </View>
                    </Scroll>
                  </View>
                </If>

                <If when={rightTab() === "memory"}>
                  <View class="flex-1 flex-col min-h-0">
                    {renderEmbeddedExtension("memory", { scope: "ewe" })}
                  </View>
                </If>

                <If when={rightTab() === "subagents"}>
                  <Scroll class="flex-1">
                    <View class="flex-col p-3 gap-2">
                      <If
                        when={(currentThread()?.subagent_runs?.length ?? 0) > 0}
                        else={
                          <Text class="text-xs" style={{ color: colors.muted }}>
                            当前选中线程暂无派发的 Subagent。
                          </Text>
                        }
                      >
                        <Each of={currentThread()?.subagent_runs ?? []} key={(r) => r.id}>
                          {(run) => (
                            <View
                              class="flex-col gap-1 p-2.5 rounded-lg border"
                              style={{
                                backgroundColor: colors.surface,
                                borderColor: colors.border,
                              }}
                            >
                              <View class="flex-row items-center justify-between">
                                <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                                  {run().role_label ? `${run().role_label} · ${run().title}` : run().title}
                                </Text>
                                <Text
                                  class="font-mono"
                                  style={{
                                    fontSize: 10,
                                    color:
                                      run().state === "waiting_permission"
                                        ? colors.blocked
                                        : run().state === "running"
                                          ? colors.working
                                          : colors.done,
                                  }}
                                >
                                  {run().state}
                                </Text>
                              </View>
                              <If when={Boolean(run().summary)}>
                                <Text class="text-xs" style={{ color: colors.muted }}>
                                  {run().summary || ""}
                                </Text>
                              </If>
                            </View>
                          )}
                        </Each>
                      </If>
                    </View>
                  </Scroll>
                </If>

                <If when={rightTab() === "system"}>
                  <Scroll class="flex-1">
                    <View class="flex-col p-3 gap-2.5">
                      <View
                        class="flex-col gap-1 p-2.5 rounded-lg border"
                        style={{ backgroundColor: colors.surface, borderColor: colors.border }}
                      >
                        <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                          DevTools & 草稿预览
                        </Text>
                        <Text class="text-xs" style={{ color: colors.muted }}>
                          {devPanelSnap()
                            ? `活跃草稿 ${devPanelSnap()?.drafts?.length ?? 0} · 诊断 ${devPanelSnap()?.diagnostics?.length ?? 0}`
                            : "点击下方展开全宽 System / DevTools 面板查看五层宿主证据与隔离预览。"}
                        </Text>
                        <Button
                          class="mt-1 px-3 py-1.5 rounded-lg"
                          style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                          hoverStyle={{ opacity: 0.9 }}
                          onPress={() => fullSystemView.set(true)}
                        >
                          <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                            展开全宽 System / DevTools ↗
                          </Text>
                        </Button>
                      </View>
                    </View>
                  </Scroll>
                </If>
              </View>
            </View>
          </View>
        }
      >
        {/* Full-width embedded devtools view inside L2 (does not touch main workbench) */}
        <View testID="pixel-ewe-l2-system-view" class="flex-1 flex-col min-w-0 min-h-0">
          {renderEmbeddedExtension("devtools", {
            embedded: true,
            surface: true,
          })}
        </View>
      </If>
    </View>
  );
}
