import { host, mount, Scroll, signal, Text } from "nsh";
import {
  agent,
  filterSessionsByScope,
  theme,
  themeMeta,
  type AgentState,
  type Conversation,
  type SessionScope,
} from "ewe";
import { Button, Icon, type IconName, View } from "ewe/ui";

type ActivityFilter = "all" | "landed" | "branches" | "problems";
type ActivityRange = "24h" | "7d" | "all";

interface ActivityEntry {
  id: string;
  kind: "landed" | "branches" | "problems";
  tag: string;
  summary: string;
  timestampMs: number;
  conversationId?: string;
}

const RIGHT_STACK_TABS: ReadonlyArray<{ id: string; label: string; icon: IconName }> = [
  { id: "studio-activity", label: "Activity", icon: "activity" },
  { id: "studio-memory", label: "Memory", icon: "brain" },
  { id: "studio-toolbox", label: "Toolbox", icon: "plugins" },
  { id: "studio-context", label: "Context", icon: "info" },
];

const FILTER_OPTIONS: readonly ActivityFilter[] = ["all", "landed", "branches", "problems"];
const RANGE_OPTIONS: readonly ActivityRange[] = ["24h", "7d", "all"];

const RANGE_MS: Record<ActivityRange, number | null> = {
  "24h": 86_400_000,
  "7d": 7 * 86_400_000,
  all: null,
};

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

function formatAgo(tsMs: number, nowMs: number): string {
  if (!tsMs || tsMs < 1_000_000_000_000) return "now";
  const diff = Math.max(0, nowMs - tsMs);
  if (diff < 60_000) return "now";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)}m`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)}h`;
  return `${Math.floor(diff / 86_400_000)}d`;
}

function shortConvId(id: string): string {
  const m = id.match(/(\d+)$/);
  if (m) return `#${m[1]}`;
  const stripped = id.replace(/^session[-_]?/i, "");
  return `#${(stripped || id).slice(0, 10)}`;
}

function deriveSessionTag(
  s: Conversation,
  projectNames: Record<string, string>,
): string {
  if (s.project_id && projectNames[s.project_id]) return projectNames[s.project_id];
  if (s.active_bot_tag) return `@${s.active_bot_tag}`;
  if (s.branch && s.branch !== "main" && s.branch !== "master") return s.branch;
  const cwd = s.cwd?.trim().replace(/[\\/]+$/, "");
  if (cwd) {
    const parts = cwd.split(/[\\/]/).filter(Boolean);
    if (parts.length > 0) return parts[parts.length - 1];
  }
  return "Session";
}

function ActivityMod() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const embedded = Boolean(params.embedded);
  const stackId = typeof params.stackId === "string" ? params.stackId : "toolbox";
  const surfaceStackId =
    typeof params.surfaceStackId === "string" ? params.surfaceStackId : "studio-surface";

  const filter = signal<ActivityFilter>("all");
  const range = signal<ActivityRange>("7d");
  const visibleLimit = signal<number>(50);
  const serverEntries = signal<ActivityEntry[] | null>(null);
  const sessions = signal<Conversation[]>([]);
  const projects = signal<Record<string, string>>({});
  const checkpoints = signal<any[]>([]);
  const nowMs = signal<number>(Date.now());
  const activeLayout = signal<string>("main");

  // scope 隔离：studio 布局下只展示 studio 活动，其余（含未知布局）按 chat 处理
  const currentScope = (): SessionScope => (activeLayout() === "studio" ? "studio" : "chat");

  const selectStackTab = (blockId: string) => {
    void host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId, blockId },
    });
  };

  const openSystemSurface = () => {
    void host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId: surfaceStackId, blockId: "surface-system" },
    });
  };

  const openConversation = async (conversationId?: string) => {
    if (!conversationId) return;
    await agent.setActive({ conversationId });
    void host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId: surfaceStackId, blockId: "surface-agent" },
    });
  };

  const applyAgentState = (state: AgentState) => {
    if (Array.isArray(state?.sessions)) {
      sessions.set(state.sessions);
    }
  };

  // activity.list 请求代际：布局切换后丢弃旧 scope 的在途响应，防止旧请求返回覆盖新布局数据（跨 scope 暂时泄漏）
  let activityReqGen = 0;
  let layoutRevision = 0;

  const applyLayout = (layout: unknown) => {
    if (typeof layout !== "string" || layout === activeLayout()) return;
    layoutRevision++;
    activeLayout.set(layout);
    serverEntries.set(null);
  };

  const refresh = async () => {
    const reqGen = ++activityReqGen;
    const revisionAtRequest = layoutRevision;
    nowMs.set(Date.now());
    try {
      const shellState = await host.call<any>("v1.state.get", {});
      if (reqGen === activityReqGen && revisionAtRequest === layoutRevision) {
        applyLayout(shellState?.active_layout);
      }
    } catch {}
    if (reqGen !== activityReqGen) return;
    const scopeAtRequest = currentScope();
    try {
      const feed = await host.call<any>("v1.activity.list", {
        limit: 200,
        scope: scopeAtRequest,
      });
      if (reqGen !== activityReqGen || currentScope() !== scopeAtRequest) return;
      if (Array.isArray(feed?.items)) {
        serverEntries.set(
          feed.items.map((it: any) => ({
            id: String(it.id),
            kind:
              it.kind === "landed" || it.kind === "problems" ? it.kind : "branches",
            tag: String(it.tag || "Session"),
            summary: String(it.summary || ""),
            timestampMs: Number(it.timestampMs || it.timestamp_ms || Date.now()),
            conversationId:
              typeof it.conversationId === "string"
                ? it.conversationId
                : typeof it.conversation_id === "string"
                  ? it.conversation_id
                  : undefined,
          })),
        );
      }
    } catch {
      if (reqGen !== activityReqGen || currentScope() !== scopeAtRequest) return;
      serverEntries.set(null);
    }

    try {
      const st = await agent.getActive();
      if (reqGen === activityReqGen) applyAgentState(st);
    } catch {}

    try {
      const projList = await host.call<any>("v1.projects.list", {});
      if (Array.isArray(projList)) {
        const map: Record<string, string> = {};
        for (const p of projList) {
          if (typeof p?.id === "string") map[p.id] = String(p.name || p.id);
        }
        projects.set(map);
      }
    } catch {}

    try {
      const taskRes = await host.call<any>("v1.task.checkpoint.list", {});
      checkpoints.set(Array.isArray(taskRes?.items) ? taskRes.items : []);
    } catch {}
  };

  agent.onChange(applyAgentState);
  host.on("v1.activity.changed", () => {
    void refresh();
  });
  // 布局切换后重新拉取，刷新到新 scope 的数据
  host.on("v1.state.changed", (s: any) => {
    if (typeof s?.active_layout === "string" && s.active_layout !== activeLayout()) {
      applyLayout(s.active_layout);
      void refresh();
    }
  });
  host.on("v1.tasks.changed", (payload: any) => {
    if (Array.isArray(payload?.items)) checkpoints.set(payload.items);
  });
  host.on("v1.projects.changed", (payload: any) => {
    if (Array.isArray(payload)) {
      const map: Record<string, string> = {};
      for (const p of payload) {
        if (typeof p?.id === "string") map[p.id] = String(p.name || p.id);
      }
      projects.set(map);
    }
  });

  void refresh();

  const mergedEntries = (): ActivityEntry[] => {
    const srv = serverEntries();
    if (srv !== null && srv.length > 0) return srv;

    const projMap = projects();
    const out: ActivityEntry[] = [];
    const scopedSessions = filterSessionsByScope(sessions(), currentScope());
    const scopedIds = new Set(scopedSessions.map((s) => s.id));

    for (const s of scopedSessions) {
      const tag = deriveSessionTag(s, projMap);
      const ts = s.updated_at && s.updated_at > 1_000_000_000_000 ? s.updated_at : Date.now();
      const title = s.title?.trim() || shortConvId(s.id);
      const hasDiff = (s.diff_added ?? 0) > 0 || (s.diff_removed ?? 0) > 0;
      const isProblem =
        s.turn_state === "failed" ||
        s.turn_state === "waiting_permission" ||
        (s.pending_permissions?.length ?? 0) > 0;

      if (isProblem) {
        out.push({
          id: `prob-${s.id}`,
          kind: "problems",
          tag,
          summary:
            s.turn_state === "failed"
              ? `${shortConvId(s.id)} failed · ${title}`
              : `${shortConvId(s.id)} waiting approval · ${title}`,
          timestampMs: ts,
          conversationId: s.id,
        });
      } else if (s.turn_state === "completed" && hasDiff) {
        out.push({
          id: `land-${s.id}`,
          kind: "landed",
          tag,
          summary: `${shortConvId(s.id)} +${s.diff_added ?? 0} -${s.diff_removed ?? 0} · ${title}`,
          timestampMs: ts,
          conversationId: s.id,
        });
      } else {
        out.push({
          id: `br-${s.id}`,
          kind: "branches",
          tag,
          summary: `${shortConvId(s.id)} ${title}`,
          timestampMs: ts,
          conversationId: s.id,
        });
      }
    }

    for (const entry of checkpoints()) {
      const cp = entry?.checkpoint;
      const audit = entry?.audit;
      if (!cp?.taskId) continue;
      // 未知归属的 checkpoint 不跨工作台展示；历史会话同样使用 SDK 的派生归属。
      if (!scopedIds.has(cp.conversationId)) continue;
      const needsAttention =
        audit?.requiresHumanConfirmation ||
        audit?.suggestedState === "unknown_outcome" ||
        audit?.suggestedState === "waiting_upgrade";
      out.push({
        id: `cp-${cp.taskId}`,
        kind: needsAttention ? "problems" : cp.state === "completed" ? "landed" : "branches",
        tag: "Checkpoint",
        summary: cp.goal || cp.taskId,
        timestampMs: (cp.updatedAt || 0) > 1_000_000_000_000 ? cp.updatedAt : (cp.updatedAt || 0) * 1000,
        conversationId: cp.conversationId,
      });
    }

    out.sort((a, b) => b.timestampMs - a.timestampMs);
    return out;
  };

  const rangeFiltered = () => {
    const span = RANGE_MS[range()];
    const cutoff = span === null ? 0 : nowMs() - span;
    return mergedEntries().filter((e) => cutoff === 0 || e.timestampMs >= cutoff);
  };

  const problemCount = () =>
    rangeFiltered().filter((e) => e.kind === "problems").length;

  const filteredEntries = () => {
    const f = filter();
    const list = rangeFiltered();
    if (f === "all") return list;
    return list.filter((e) => e.kind === f);
  };

  const shownEntries = () => filteredEntries().slice(0, visibleLimit());

  const iconForKind = (kind: ActivityEntry["kind"]): { name: IconName; color: string } => {
    if (kind === "problems") return { name: "alertTriangle", color: colors.working };
    if (kind === "landed") return { name: "checkCircle", color: colors.done };
    return { name: "gitBranch", color: colors.done };
  };

  return (
    <View
      testID="activity-panel"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* Unified 40px adaptive right-panel tab bar */}
      <If when={embedded}>
        <View
          testID="studio-stack-bar"
          class="h-10 flex-row items-center justify-between px-2 border-b gap-1"
          style={{ borderColor: colors.border }}
        >
          <View class="flex-row items-center gap-0.5">
            <Each of={RIGHT_STACK_TABS} key={(t) => t.id}>
              {(tab) => {
                const isActive = () => tab().id === "studio-activity";
                return (
                  <Button
                    variant="ghost"
                    testID={`studio-tab-${tab().id}`}
                    class="h-6 rounded-md flex-row items-center justify-center gap-1.5"
                    style={{
                      paddingLeft: isActive() ? 8 : 6,
                      paddingRight: isActive() ? 8 : 6,
                      backgroundColor: isActive() ? colors.raised : "transparent",
                    }}
                    onPress={() => selectStackTab(tab().id)}
                  >
                    <Icon
                      name={tab().icon}
                      size={13}
                      color={isActive() ? colors.foreground : colors.muted}
                    />
                    <If when={isActive()}>
                      <Text
                        class="font-mono"
                        style={{
                          fontSize: 11.5,
                          fontWeight: "500",
                          color: colors.foreground,
                        }}
                      >
                        {tab().label}
                      </Text>
                    </If>
                  </Button>
                );
              }}
            </Each>
          </View>
          <Button
            variant="icon"
            testID="activity-refresh"
            class="w-6 h-6 rounded-md flex-row items-center justify-center"
            onPress={refresh}
          >
            <Icon name="activity" size={13} color={colors.dim} />
          </Button>
        </View>
      </If>

      {/* Section Header */}
      <View class="flex-row items-center justify-between px-3 pt-2.5 pb-1.5">
        <Text
          class="font-mono"
          style={{
            fontSize: 10.5,
            fontWeight: "600",
            letterSpacing: 1.1,
            color: colors.dim,
          }}
        >
          ACTIVITY
        </Text>
        <View class="flex-row items-center gap-2">
          <If when={problemCount() > 0 && filter() !== "problems"}>
            <Button
              variant="ghost"
              class="px-1 py-0.5 rounded"
              onPress={() => filter.set("problems")}
            >
              <Text class="font-mono" style={{ fontSize: 11, color: colors.working }}>
                {`${problemCount()} ${problemCount() === 1 ? "problem" : "problems"}`}
              </Text>
            </Button>
          </If>
          <Button
            variant="ghost"
            testID="activity-open-system"
            class="px-1 py-0.5 rounded flex-row items-center gap-1"
            onPress={openSystemSurface}
          >
            <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
              System ↗
            </Text>
          </Button>
        </View>
      </View>

      {/* Dual segmented filter bar */}
      <View class="flex-row items-center justify-between px-2.5 pb-2 gap-1.5 flex-wrap">
        <View class="flex-row items-center gap-0.5">
          <Each of={FILTER_OPTIONS} key={(opt) => opt}>
            {(opt) => {
              const active = () => filter() === opt();
              const isProb = () => opt() === "problems";
              return (
                <Button
                  variant="ghost"
                  testID={`activity-filter-${opt()}`}
                  class="h-5 px-1.5 rounded flex-row items-center justify-center"
                  style={{
                    backgroundColor: active()
                      ? isProb()
                        ? withAlpha(colors.working, 0.18)
                        : colors.raised
                      : "transparent",
                  }}
                  onPress={() => filter.set(opt())}
                >
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 10.5,
                      color: active()
                        ? isProb()
                          ? colors.working
                          : colors.foreground
                        : colors.dim,
                    }}
                  >
                    {opt()}
                  </Text>
                </Button>
              );
            }}
          </Each>
        </View>

        <View
          class="flex-row items-center rounded-md border p-0.5 gap-0.5"
          style={{
            backgroundColor: colors.surface,
            borderColor: colors.border,
          }}
        >
          <Each of={RANGE_OPTIONS} key={(opt) => opt}>
            {(opt) => {
              const active = () => range() === opt();
              return (
                <Button
                  variant="ghost"
                  testID={`activity-range-${opt()}`}
                  class="h-4 px-1.5 rounded flex-row items-center justify-center"
                  style={{
                    backgroundColor: active() ? colors.raised : "transparent",
                  }}
                  onPress={() => range.set(opt())}
                >
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 10,
                      color: active() ? colors.foreground : colors.dim,
                    }}
                  >
                    {opt()}
                  </Text>
                </Button>
              );
            }}
          </Each>
        </View>
      </View>

      {/* High-density single-line activity feed */}
      <Scroll class="flex-1">
        <View class="flex-col pb-2">
          <If
            when={shownEntries().length > 0}
            else={
              <View
                testID="activity-empty"
                class="px-3 py-8 flex-col items-center justify-center gap-1"
              >
                <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                  No activity in this range
                </Text>
              </View>
            }
          >
            <Each of={shownEntries()} key={(e) => e.id}>
              {(item) => {
                const glyph = () => iconForKind(item().kind);
                const tagColor = () => hashTagColor(item().tag);
                const isDark = () => themeMeta().is_dark;
                return (
                  <Button
                    variant="ghost"
                    testID={`activity-row-${item().id}`}
                    class="w-full px-2.5 rounded-none flex-row items-center gap-1.5"
                    style={{ height: 24 }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => openConversation(item().conversationId)}
                  >
                    <Icon name={glyph().name} size={11} color={glyph().color} />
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
                        {item().tag}
                      </Text>
                    </View>
                    <Text
                      class="flex-1 font-mono"
                      style={{
                        fontSize: 11,
                        color: colors.dim,
                        numberOfLines: 1,
                      }}
                    >
                      {item().summary}
                    </Text>
                    <Text
                      class="font-mono"
                      style={{ fontSize: 10.5, color: colors.dim }}
                    >
                      {formatAgo(item().timestampMs, nowMs())}
                    </Text>
                  </Button>
                );
              }}
            </Each>
          </If>
        </View>
      </Scroll>

      {/* Footer: Load older + count */}
      <View
        class="h-8 px-3 border-t flex-row items-center justify-between"
        style={{ borderColor: colors.border }}
      >
        <If
          when={filteredEntries().length > visibleLimit()}
          else={
            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
              All loaded
            </Text>
          }
        >
          <Button
            variant="ghost"
            testID="activity-load-older"
            class="px-1 py-0.5 rounded"
            onPress={() => visibleLimit.update((n) => n + 50)}
          >
            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.muted }}>
              Load older
            </Text>
          </Button>
        </If>
        <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
          {`${shownEntries().length} shown`}
        </Text>
      </View>
    </View>
  );
}

mount(ActivityMod);
