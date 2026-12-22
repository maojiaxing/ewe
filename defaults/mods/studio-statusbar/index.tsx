import { host, mount, signal, Text } from "nsh";
import {
  agent,
  filterSessionsByScope,
  theme,
  type AgentState,
  type Conversation,
} from "ewe";
import { Button, Icon, View } from "ewe/ui";

interface ConnectionState {
  mode?: string;
  connection_mode?: string;
  worker_version?: string | null;
  worker_update_available?: boolean;
}

function formatCompactCount(n: number): string {
  if (!n || n <= 0) return "0";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(Math.round(n));
}

function StudioStatusBarMod() {
  const colors = theme();
  const sessions = signal<Conversation[]>([]);
  const studioSessions = () => filterSessionsByScope(sessions(), "studio");
  const activeConversation = signal<Conversation | null>(null);
  const connection = signal<ConnectionState | null>(null);
  const reloadGen = signal<number>(0);
  const stopping = signal(false);

  const applyAgentState = (state: AgentState) => {
    if (!state) return;
    if (Array.isArray(state.sessions)) sessions.set(state.sessions);
    activeConversation.set(state.conversation ?? null);
  };

  const refreshMeta = async () => {
    try {
      const conn = await host.call<ConnectionState>("v1.connection.get", {});
      if (conn) connection.set(conn);
    } catch {}
  };

  const refresh = async () => {
    try {
      const st = await agent.getActive();
      applyAgentState(st);
    } catch {}
    await refreshMeta();
  };

  agent.onChange(applyAgentState);
  host.on("v1.connection.changed", (payload: any) => {
    if (payload && typeof payload === "object") {
      connection.set(payload);
    }
  });
  host.on("v1.state.changed", () => {
    void refreshMeta();
  });
  host.on("v1.mod.reloaded", () => {
    reloadGen.update((n) => n + 1);
  });

  void refresh();

  const isEmbeddedSubagent = (s: Conversation): boolean =>
    s.subagent_origin?.kind === "embedded_readonly";

  const isSessionActive = (s: Conversation): boolean => {
    if (s.turn_state === "running" || s.turn_state === "waiting_permission") {
      return true;
    }
    return Boolean(
      s.subagent_origin?.kind === "embedded_readonly" && s.subagent_origin.background,
    );
  };

  const isSessionCancellable = (s: Conversation): boolean => {
    if (!isSessionActive(s)) return false;
    if (s.subagent_origin?.kind === "embedded_readonly") {
      return Boolean(s.subagent_origin.can_cancel);
    }
    return true;
  };

  const runningSessions = () => studioSessions().filter(isSessionActive);
  const cancellableSessions = () => runningSessions().filter(isSessionCancellable);

  const activeCount = () => runningSessions().length;
  const activeEmbeddedCount = () => runningSessions().filter(isEmbeddedSubagent).length;
  const totalSessions = () => studioSessions().length;

  const totalTokens = () => {
    let sum = 0;
    for (const s of studioSessions()) {
      if (isEmbeddedSubagent(s)) continue;
      sum += s.context_tokens ?? 0;
    }
    return sum;
  };

  const aggregateUsage = () => {
    let input = 0;
    let output = 0;
    let tps = 0;
    for (const s of studioSessions()) {
      if (isEmbeddedSubagent(s)) continue;
      const ext = s as any;
      if (typeof ext.input_tokens === "number") input += ext.input_tokens;
      if (typeof ext.output_tokens === "number") output += ext.output_tokens;
      if (typeof ext.tokens_per_sec === "number" && s.turn_state === "running") {
        tps += ext.tokens_per_sec;
      }
    }
    return { input, output, tps };
  };

  const activeDiff = () => {
    const conv = activeConversation();
    return {
      added: conv?.diff_added ?? 0,
      removed: conv?.diff_removed ?? 0,
    };
  };

  const connectionLabel = () => {
    const conn = connection();
    if (!conn) return "local";
    if (conn.connection_mode === "managed_external") return "external";
    if (conn.connection_mode === "embedded_local") return "local";
    if (conn.mode === "local_only") return "local";
    return (conn.mode || "local").replace(/_only$/i, "");
  };

  const workerUpdateAvailable = () => Boolean(connection()?.worker_update_available);

  const versionLabel = () => {
    const raw = connection()?.worker_version || "";
    if (!raw) return "";
    return raw.startsWith("v") ? raw : `v${raw}`;
  };

  const stopRunningTurn = async () => {
    const active = activeConversation();
    const target =
      active && isSessionCancellable(active)
        ? active
        : cancellableSessions()[0];
    if (!target || stopping()) return;
    stopping.set(true);
    try {
      await agent.cancel({ conversationId: target.id, reason: "user_stop_statusbar" });
    } catch {} finally {
      stopping.set(false);
    }
  };

  return (
    <View
      testID="studio-statusbar"
      class="flex-1 flex-row items-center justify-between px-3 border-t gap-4"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* Left: Telemetry (no cwd, no branch) */}
      <View class="flex-row items-center gap-3.5" style={{ minWidth: 0 }}>
        <If when={aggregateUsage().tps > 0}>
          <Text class="font-mono" style={{ fontSize: 11, color: colors.working }}>
            {`↓${Math.round(aggregateUsage().tps)} tok/s`}
          </Text>
        </If>

        <View class="flex-row items-center gap-1.5">
          <View
            class="rounded-full"
            style={{
              width: 6,
              height: 6,
              backgroundColor: activeCount() > 0 ? colors.working : colors.idle,
            }}
          />
          <Text
            class="font-mono"
            style={{
              fontSize: 11,
              color: activeCount() > 0 ? colors.foreground : colors.dim,
            }}
          >
            {activeCount() > 0
              ? activeEmbeddedCount() > 0 && activeEmbeddedCount() === activeCount()
                ? `${activeCount()} subagent${activeCount() === 1 ? "" : "s"} active`
                : `${activeCount()} active`
              : `${totalSessions()} ${totalSessions() === 1 ? "agent" : "agents"}`}
          </Text>
        </View>

        <If
          when={aggregateUsage().input > 0 || aggregateUsage().output > 0}
          else={
            <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
              {`~${formatCompactCount(totalTokens())} tok`}
            </Text>
          }
        >
          <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
            {`↑${formatCompactCount(aggregateUsage().input)} ↓${formatCompactCount(aggregateUsage().output)}`}
          </Text>
        </If>

        <If when={activeDiff().added > 0 || activeDiff().removed > 0}>
          <View class="flex-row items-center gap-1">
            <If when={activeDiff().added > 0}>
              <Text class="font-mono" style={{ fontSize: 11, color: colors.done }}>
                {`+${activeDiff().added}`}
              </Text>
            </If>
            <If when={activeDiff().removed > 0}>
              <Text class="font-mono" style={{ fontSize: 11, color: colors.blocked }}>
                {`-${activeDiff().removed}`}
              </Text>
            </If>
          </View>
        </If>
      </View>

      {/* Right: Control & runtime health */}
      <View class="flex-row items-center gap-3">
        <If when={cancellableSessions().length > 0}>
          <Button
            variant="ghost"
            testID="studio-statusbar-stop"
            class="h-5 px-1.5 rounded flex-row items-center gap-1"
            disabled={stopping()}
            onPress={stopRunningTurn}
          >
            <Icon name="stop" size={9} color={colors.working} />
            <Text class="font-mono" style={{ fontSize: 11, color: colors.working }}>
              {stopping() ? "Stopping..." : "Stop"}
            </Text>
          </Button>
        </If>

        <View class="flex-row items-center gap-1">
          <Icon
            name={workerUpdateAvailable() ? "alertTriangle" : "check"}
            size={11}
            color={workerUpdateAvailable() ? colors.working : colors.done}
          />
          <Text
            class="font-mono"
            style={{
              fontSize: 11,
              color: workerUpdateAvailable() ? colors.working : colors.dim,
            }}
          >
            {workerUpdateAvailable() ? "worker update" : "up to date"}
          </Text>
        </View>

        <View class="flex-row items-center gap-1.5">
          <View
            class="rounded-full"
            style={{
              width: 6,
              height: 6,
              backgroundColor: colors.done,
            }}
          />
          <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
            {reloadGen() > 0
              ? `live gen ${reloadGen()}`
              : `live · ${connectionLabel()}`}
          </Text>
        </View>

        <If when={Boolean(versionLabel())}>
          <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
            {versionLabel()}
          </Text>
        </If>
      </View>
    </View>
  );
}

mount(StudioStatusBarMod);
