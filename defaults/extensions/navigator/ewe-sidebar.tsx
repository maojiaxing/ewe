import { Scroll, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { call, onCleanup, onHostEvent, theme, type Conversation } from "ewe";
import { Icon } from "ewe/ui";

interface MemorySummary {
  total: number;
  limit: number;
  byCategory: Record<string, number>;
  hasCandidate: boolean;
}

function relativeTime(ts?: number | null): string {
  if (!ts || ts <= 0) return "";
  const diff = Math.max(0, Math.floor((Date.now() - ts) / 1000));
  if (diff < 60) return "just now";
  if (diff < 3600) return `${Math.floor(diff / 60)}m`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h`;
  return `${Math.floor(diff / 86400)}d`;
}

function countRunningSubagents(conv: Conversation): number {
  return (conv.subagent_runs ?? []).filter(
    (r) => r.state === "running" || r.state === "waiting_permission",
  ).length;
}

function hasPendingApproval(conv: Conversation): boolean {
  if ((conv.pending_permissions?.length ?? 0) > 0) return true;
  if (conv.turn_state === "waiting_permission") return true;
  return (conv.subagent_runs ?? []).some(
    (r) => r.state === "waiting_permission" || (r.pending_permissions?.length ?? 0) > 0,
  );
}

export interface EweSidebarProps {
  sessions: () => Conversation[];
  activeConversationId: () => string;
  activeSurface: () => string;
  returnMode: () => "chat" | "code";
  connLabel: () => string;
  onExitStudio: () => void;
  onOpenMainEwe: () => void;
  onOpenSession: (id: string) => void;
  onOpenSessionSubagents: (id: string) => void;
  onOpenMemoryPanel: () => void;
  onOpenSystem: () => void;
  onToggleConcluded: (conv: Conversation) => void;
  onStopAllActive: () => void;
}

export function EweSidebar(props: EweSidebarProps) {
  const colors = theme();
  const landedCollapsed = signal(false);
  const inFlightCollapsed = signal(false);
  const concludedCollapsed = signal(true);
  const memoryInfo = signal<MemorySummary>({
    total: 0,
    limit: 150,
    byCategory: {},
    hasCandidate: false,
  });
  let disposed = false;

  const refreshMemory = async () => {
    try {
      const mem = await call<any>("v1.memory.list", { scope: "ewe" }).catch(() => null);
      if (disposed || !mem) return;
      const items = Array.isArray(mem.items) ? mem.items : [];
      const byCategory: Record<string, number> = {};
      for (const it of items) {
        const k = String(it?.category || "fact");
        byCategory[k] = (byCategory[k] || 0) + 1;
      }
      memoryInfo.set({
        total: items.length,
        limit: typeof mem.limit === "number" ? mem.limit : 150,
        byCategory,
        hasCandidate: Boolean(mem.candidate || mem.hasCandidate),
      });
    } catch {}
  };

  onHostEvent("v1.memory.changed", () => {
    if (!disposed) void refreshMemory();
  });
  onCleanup(() => {
    disposed = true;
  });
  void refreshMemory();

  const mainEweThread = () =>
    props
      .sessions()
      .find((s) => s.thread_type === "ewe" || s.active_bot_tag?.toLowerCase() === "ewe") ?? null;

  const coordinatorThreads = () => {
    const mainId = mainEweThread()?.id;
    return props.sessions().filter((s) => s.id !== mainId);
  };

  const landedThreads = () =>
    coordinatorThreads().filter(
      (s) =>
        s.turn_state === "completed" &&
        ((s.diff_added ?? 0) > 0 || (s.diff_removed ?? 0) > 0),
    );

  const inFlightThreads = () => coordinatorThreads().filter((s) => !s.concluded);
  const concludedThreads = () => coordinatorThreads().filter((s) => Boolean(s.concluded));

  const runningCount = () =>
    props
      .sessions()
      .filter(
        (s) =>
          s.turn_state === "running" ||
          s.turn_state === "waiting_permission" ||
          countRunningSubagents(s) > 0,
      ).length;

  const returnLabel = () => (props.returnMode() === "code" ? "返回 Code" : "返回 Chat");

  return (
    <View
      testID="ewe-sidebar"
      class="flex-1 flex-col min-w-0 min-h-0"
      style={{ backgroundColor: colors.chrome }}
    >
      {/* Top Studio header + quick return to Chat/Code */}
      <View class="flex-col px-2.5 pt-2 pb-1.5 gap-1.5 border-b" style={{ borderColor: colors.border }}>
        <View class="flex-row items-center justify-between gap-1">
          <View class="flex-row items-center gap-1.5">
            <View class="px-1.5 py-0.5 rounded" style={{ backgroundColor: colors.accent }}>
              <Text
                class="font-mono"
                style={{ fontSize: 10, fontWeight: "700", color: colors.accent_foreground }}
              >
                EWE
              </Text>
            </View>
            <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
              Studio
            </Text>
          </View>
          <Button
            testID="ewe-sidebar-exit-studio"
            class="px-2 py-0.5 rounded flex-row items-center gap-1"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={props.onExitStudio}
          >
            <Icon
              name={props.returnMode() === "code" ? "codeMode" : "chatMode"}
              size={12}
              color={colors.muted}
            />
            <Text class="text-xs" style={{ color: colors.muted }}>
              {returnLabel()}
            </Text>
          </Button>
        </View>

        <View class="flex-row items-center gap-1">
          <Button
            testID="ewe-sidebar-system"
            class="flex-1 px-2 py-1 rounded-md flex-row items-center gap-1.5"
            style={{
              ...(props.activeSurface() === "pane-system"
                ? { borderColor: colors.border, color: colors.foreground }
                : { color: colors.muted }),
              backgroundColor:
                props.activeSurface() === "pane-system" ? colors.selected : "transparent",
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={props.onOpenSystem}
          >
            <Icon name="cpu" size={13} color={colors.muted} />
            <Text class="text-xs" style={{ color: colors.foreground }}>
              System / DevTools
            </Text>
          </Button>
        </View>
      </View>

      {/* Scrollable Ultimate high-density sections */}
      <Scroll class="flex-1">
        <View class="flex-col p-2 gap-2">
          {/* 1. Permanent EWE @ewe row */}
          <Button
            testID="ewe-sidebar-main-row"
            class="w-full px-2.5 py-2 rounded-lg border flex-row items-center justify-between"
            style={{
              backgroundColor:
                props.activeSurface() === "pane-chat" &&
                props.activeConversationId() === mainEweThread()?.id
                  ? colors.selected
                  : colors.surface,
              borderColor: colors.border,
              color: colors.muted,
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={props.onOpenMainEwe}
          >
            <View class="flex-row items-center gap-2 min-w-0 flex-1">
              <View class="px-1.5 py-0.5 rounded" style={{ backgroundColor: colors.accent }}>
                <Text
                  class="font-mono"
                  style={{ fontSize: 10, fontWeight: "700", color: colors.accent_foreground }}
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

          {/* 2. LANDED collapsible group */}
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
                          props.activeSurface() === "pane-chat" &&
                          props.activeConversationId() === item().id
                            ? colors.selected
                            : "transparent",
                        color: colors.muted,
                      }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => props.onOpenSession(item().id)}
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
            testID="ewe-sidebar-memory-card"
            class="w-full p-2.5 rounded-lg border flex-col gap-1"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
              color: colors.muted,
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={props.onOpenMemoryPanel}
          >
            <View class="flex-row items-center justify-between w-full">
              <View class="flex-row items-center gap-1.5">
                <Icon name="brain" size={12} color={colors.muted} />
                <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                  Memory
                </Text>
                <If when={memoryInfo().hasCandidate}>
                  <View
                    class="rounded-full"
                    style={{ width: 6, height: 6, backgroundColor: colors.working }}
                  />
                </If>
              </View>
              <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                {`${memoryInfo().total}/${memoryInfo().limit}`}
              </Text>
            </View>
            <Text class="font-mono text-left w-full" style={{ fontSize: 10, color: colors.dim }}>
              {`${memoryInfo().byCategory.decision ?? 0} decisions · ${memoryInfo().byCategory.fact ?? 0} facts · ${memoryInfo().byCategory.lesson ?? 0} lessons`}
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
                    const active = () =>
                      props.activeSurface() === "pane-chat" &&
                      props.activeConversationId() === item().id;
                    const waiting = () => hasPendingApproval(item());
                    const runningSubs = () => countRunningSubagents(item());
                    const isRunning = () =>
                      item().turn_state === "running" || runningSubs() > 0;
                    return (
                      <View
                        class="flex-col px-2 py-1.5 rounded-lg gap-1"
                        style={{
                          backgroundColor: active() ? colors.selected : "transparent",
                        }}
                      >
                        <Button
                          class="w-full p-0 flex-row items-center justify-between gap-1.5"
                          style={{ backgroundColor: "transparent", color: colors.muted }}
                          hoverStyle={{ backgroundColor: colors.hover }}
                          onPress={() => props.onOpenSession(item().id)}
                        >
                          <View class="flex-row items-center gap-1.5 min-w-0 flex-1">
                            <View
                              class="rounded-full"
                              style={{
                                width: 6,
                                height: 6,
                                backgroundColor: waiting()
                                  ? colors.blocked
                                  : isRunning()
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
                          <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                            {relativeTime(item().updated_at)}
                          </Text>
                        </Button>

                        <View class="flex-row items-center justify-between gap-1.5 pl-3">
                          <View class="flex-row items-center gap-1.5 flex-wrap">
                            <If when={Boolean(item().active_bot_tag)}>
                              <Text
                                class="font-mono"
                                style={{ fontSize: 10, color: colors.accent }}
                              >
                                {`@${item().active_bot_tag}`}
                              </Text>
                            </If>
                            <If when={item().execution_mode === "lonewolf" && Boolean(item().lone_wolf_state)}>
                              <Text
                                class="font-mono"
                                style={{
                                  fontSize: 10,
                                  color:
                                    item().lone_wolf_state?.phase === "paused_for_user"
                                      ? colors.working
                                      : colors.dim,
                                }}
                              >
                                {`E${item().lone_wolf_state?.epoch ?? 1} · ${item().lone_wolf_state?.stepsInEpoch ?? 0}/${item().lone_wolf_policy?.maxTurnsPerEpoch ?? 50}`}
                              </Text>
                            </If>
                            <If when={(item().diff_added ?? 0) > 0 || (item().diff_removed ?? 0) > 0}>
                              <Text class="font-mono" style={{ fontSize: 10, color: colors.done }}>
                                {`+${item().diff_added ?? 0} -${item().diff_removed ?? 0}`}
                              </Text>
                            </If>
                            <If when={waiting()}>
                              <Text class="font-mono" style={{ fontSize: 10, color: colors.blocked }}>
                                waits on you
                              </Text>
                            </If>
                            <If when={runningSubs() > 0}>
                              <Button
                                class="px-1 py-0 rounded"
                                style={{ backgroundColor: "transparent", color: colors.muted }}
                                hoverStyle={{ backgroundColor: colors.hover }}
                                onPress={() => props.onOpenSessionSubagents(item().id)}
                              >
                                <Text
                                  class="font-mono"
                                  style={{ fontSize: 10, color: colors.working }}
                                >
                                  {`● ${runningSubs()} agents`}
                                </Text>
                              </Button>
                            </If>
                          </View>
                          <Button
                            class="px-1 py-0 rounded"
                            style={{ backgroundColor: "transparent", color: colors.muted }}
                            hoverStyle={{ backgroundColor: colors.hover }}
                            accessibilityLabel="归档任务"
                            onPress={() => props.onToggleConcluded(item())}
                          >
                            <Icon name="check" size={11} color={colors.dim} />
                          </Button>
                        </View>
                      </View>
                    );
                  }}
                </Each>
              </If>
            </If>
          </View>

          {/* 5. CONCLUDED archived group */}
          <If when={concludedThreads().length > 0}>
            <View class="flex-col gap-1">
              <Button
                class="w-full flex-row items-center justify-between px-1.5 py-1"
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
                      class="w-full px-2 py-1 rounded-md flex-row items-center justify-between gap-1"
                      style={{
                        backgroundColor:
                          props.activeSurface() === "pane-chat" &&
                          props.activeConversationId() === item().id
                            ? colors.selected
                            : "transparent",
                        color: colors.muted,
                      }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => props.onOpenSession(item().id)}
                    >
                      <Text
                        class="text-xs flex-1"
                        numberOfLines={1}
                        style={{ color: colors.muted }}
                      >
                        {item().title || item().id}
                      </Text>
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                        {relativeTime(item().updated_at)}
                      </Text>
                    </Button>
                  )}
                </Each>
              </If>
            </View>
          </If>
        </View>
      </Scroll>

      {/* Bottom telemetry bar */}
      <View
        class="h-8 px-2.5 border-t flex-row items-center justify-between"
        style={{ borderColor: colors.border }}
      >
        <View class="flex-row items-center gap-1.5">
          <View
            class="rounded-full"
            style={{
              width: 6,
              height: 6,
              backgroundColor: runningCount() > 0 ? colors.working : colors.done,
            }}
          />
          <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
            {`ewe · ${props.connLabel()}`}
          </Text>
        </View>
        <If when={runningCount() > 0}>
          <Button
            testID="ewe-sidebar-stop-all"
            class="px-1.5 py-0.5 rounded flex-row items-center gap-1"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={props.onStopAllActive}
          >
            <Icon name="stop" size={10} color={colors.blocked} />
            <Text class="font-mono" style={{ fontSize: 10, color: colors.blocked }}>
              Stop
            </Text>
          </Button>
        </If>
      </View>
    </View>
  );
}
