import { host, mount, Scroll, signal, Text } from "nsh";
import { agent, theme, type AgentState } from "ewe";
import { Button, Icon, View } from "ewe/ui";

type TaskCheckpointState =
  | "running"
  | "waiting_approval"
  | "waiting_upgrade"
  | "unknown_outcome"
  | "completed"
  | "failed";

type PendingSideEffect = {
  kind: string;
  target: string;
  idempotencyKey: string;
  expectedValue?: string | null;
};

type VerifiedStep = {
  name: string;
  evidenceDigest: string;
  verifiedAt: number;
};

type TaskCheckpoint = {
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

type RecoveryAudit = {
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

type TaskCheckpointEntry = {
  checkpoint: TaskCheckpoint;
  audit: RecoveryAudit;
};

const STUDIO_STACK_TABS = [
  { id: "studio-devtools", label: "DevTools" },
  { id: "studio-tasks", label: "Tasks" },
  { id: "studio-memory", label: "Memory" },
  { id: "studio-toolbox", label: "Toolbox" },
] as const;

function TasksMod() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const embedded = Boolean(params.embedded);
  const stackId = typeof params.stackId === "string" ? params.stackId : null;

  const entries = signal<TaskCheckpointEntry[]>([]);
  const activeConversationId = signal<string>("");
  const loading = signal(false);
  const busyTaskId = signal<string | null>(null);
  const errorText = signal<string | null>(null);

  const selectStackTab = (blockId: string) => {
    if (!stackId) return;
    host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId, blockId },
    });
  };

  const collapsePanel = () => {
    host.call("v1.command.run", {
      name: "layout.toggle",
      args: { id: stackId ?? "toolbox" },
    });
  };

  const applyAgentState = (state: AgentState) => {
    if (state && typeof state.activeConversationId === "string") {
      activeConversationId.set(state.activeConversationId);
    }
  };

  const refresh = async () => {
    loading.set(true);
    errorText.set(null);
    try {
      const [tasksRes, agentState] = await Promise.all([
        host.call<any>("v1.task.checkpoint.list", {}),
        agent.getActive().catch(() => null),
      ]);
      if (Array.isArray(tasksRes?.items)) {
        entries.set(tasksRes.items);
      }
      if (agentState) applyAgentState(agentState);
    } catch (err: any) {
      errorText.set(String(err?.message ?? err ?? "Failed to load task checkpoints"));
    } finally {
      loading.set(false);
    }
  };

  const auditTask = async (taskId: string) => {
    if (busyTaskId()) return;
    busyTaskId.set(taskId);
    errorText.set(null);
    try {
      await host.call("v1.task.checkpoint.audit", { taskId });
      await refresh();
    } catch (err: any) {
      errorText.set(String(err?.message ?? err ?? "Audit failed"));
    } finally {
      busyTaskId.set(null);
    }
  };

  const resumeTask = async (entry: TaskCheckpointEntry) => {
    const { taskId, conversationId } = entry.checkpoint;
    if (busyTaskId()) return;
    busyTaskId.set(taskId);
    errorText.set(null);
    try {
      const res = await host.call<any>("v1.task.checkpoint.audit", { taskId });
      const prompt = typeof res?.resumePrompt === "string" ? res.resumePrompt.trim() : "";
      if (!prompt || res?.audit?.suggestedState === "waiting_upgrade") {
        await refresh();
        return;
      }
      if (conversationId && conversationId !== activeConversationId()) {
        const nextState = await agent.setActive({ conversationId });
        applyAgentState(nextState);
      }
      await host.call("v1.task.checkpoint.dismiss", { taskId });
      entries.update((list) => list.filter((it) => it.checkpoint.taskId !== taskId));
      await agent.send({ conversationId, content: prompt });
    } catch (err: any) {
      errorText.set(String(err?.message ?? err ?? "Resume failed"));
    } finally {
      busyTaskId.set(null);
    }
  };

  const dismissTask = async (taskId: string) => {
    if (busyTaskId()) return;
    busyTaskId.set(taskId);
    errorText.set(null);
    try {
      await host.call("v1.task.checkpoint.dismiss", { taskId });
      entries.update((list) => list.filter((it) => it.checkpoint.taskId !== taskId));
    } catch (err: any) {
      errorText.set(String(err?.message ?? err ?? "Dismiss failed"));
    } finally {
      busyTaskId.set(null);
    }
  };

  host.on("v1.tasks.changed", (payload: any) => {
    if (Array.isArray(payload?.items)) {
      entries.set(payload.items);
    }
  });
  agent.onChange(applyAgentState);

  refresh();

  const statusBadge = (audit: RecoveryAudit, state: TaskCheckpointState) => {
    if (audit.suggestedState === "waiting_upgrade") {
      return { label: "Waiting Upgrade", color: colors.working };
    }
    if (audit.requiresHumanConfirmation || audit.suggestedState === "unknown_outcome") {
      return { label: "Needs Confirm", color: colors.blocked };
    }
    if (state === "completed") return { label: "Completed", color: colors.done };
    if (state === "failed") return { label: "Failed", color: colors.blocked };
    return { label: "Ready to Resume", color: colors.done };
  };

  return (
    <View
      testID="tasks-panel"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      <If when={embedded && stackId !== null}>
        <View
          testID="studio-stack-bar"
          class="flex-row items-center justify-between px-2 py-1.5 border-b gap-1"
          style={{ borderColor: colors.border }}
        >
          <View class="flex-row items-center gap-1">
            <Each of={STUDIO_STACK_TABS} key={(t) => t.id}>
              {(tab) => {
                const isActive = () => tab().id === "studio-tasks";
                return (
                  <Button
                    variant="ghost"
                    testID={`studio-tab-${tab().id}`}
                    class="px-2 py-1 rounded-md"
                    style={{
                      backgroundColor: isActive() ? colors.selected : "transparent",
                    }}
                    onPress={() => selectStackTab(tab().id)}
                  >
                    <Text
                      class="text-xs font-medium"
                      style={{ color: isActive() ? colors.foreground : colors.muted }}
                    >
                      {tab().label}
                    </Text>
                  </Button>
                );
              }}
            </Each>
          </View>
          <Button variant="icon" testID="studio-collapse-panel" onPress={collapsePanel}>
            <Icon name="panelRight" size={15} color={colors.muted} />
          </Button>
        </View>
      </If>

      {/* Header */}
      <View
        class="flex-row items-center justify-between px-3 py-2 border-b gap-2"
        style={{ borderColor: colors.border }}
      >
        <View class="flex-row items-center gap-2">
          <Icon name="scheduled" size={14} color={colors.muted} />
          <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
            {`Task Checkpoints (${entries().length})`}
          </Text>
        </View>
        <Button
          variant="ghost"
          testID="tasks-refresh"
          class="px-2 py-1 rounded-md"
          onPress={refresh}
        >
          <Text class="text-xs" style={{ color: colors.muted }}>
            {loading() ? "Refreshing..." : "Refresh"}
          </Text>
        </Button>
      </View>

      <If when={errorText() !== null}>
        <View
          class="px-3 py-2 border-b"
          style={{ backgroundColor: colors.surface, borderColor: colors.blocked }}
        >
          <Text class="text-xs" style={{ color: colors.blocked }}>
            {errorText() ?? ""}
          </Text>
        </View>
      </If>

      <Scroll class="flex-1">
        <View class="flex-col p-3 gap-2.5">
          <If
            when={entries().length > 0}
            else={
              <View
                testID="tasks-empty"
                class="px-3 py-8 flex-col items-center justify-center gap-1.5"
              >
                <Icon name="check" size={18} color={colors.dim} />
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  No active task checkpoints
                </Text>
                <Text class="text-xs text-center" style={{ color: colors.dim }}>
                  Interrupted or upgrade-paused tasks will appear here with workspace audit and recovery actions.
                </Text>
              </View>
            }
          >
            <Each of={entries()} key={(item) => item.checkpoint.taskId}>
              {(item) => {
                const cp = () => item().checkpoint;
                const audit = () => item().audit;
                const badge = () => statusBadge(audit(), cp().state);
                const isCurrentSession = () => cp().conversationId === activeConversationId();
                const isWaitingUpgrade = () => audit().suggestedState === "waiting_upgrade";
                const isBusy = () => busyTaskId() === cp().taskId;
                const gitLine = () => {
                  const head = audit().gitHead ? audit().gitHead!.slice(0, 8) : "—";
                  const dirty =
                    audit().gitDirty === true
                      ? "dirty"
                      : audit().gitDirty === false
                        ? "clean"
                        : "unknown";
                  return `HEAD ${head} · ${dirty}`;
                };

                return (
                  <View
                    testID={`tasks-card-${cp().taskId}`}
                    class="p-2.5 rounded-lg border flex-col gap-2"
                    style={{
                      backgroundColor: colors.surface,
                      borderColor: isCurrentSession() ? badge().color : colors.border,
                    }}
                  >
                    <View class="flex-row items-center justify-between gap-2">
                      <Text
                        class="text-xs font-semibold"
                        style={{ color: badge().color }}
                      >
                        {badge().label}
                      </Text>
                      <Text class="text-xs" style={{ color: colors.dim }}>
                        {isCurrentSession() ? "Active session" : cp().conversationId}
                      </Text>
                    </View>

                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      {cp().goal}
                    </Text>

                    <Text class="text-xs" style={{ color: colors.muted }}>
                      {audit().summary}
                    </Text>

                    <View class="flex-col gap-0.5">
                      <Text class="text-xs" style={{ color: colors.dim }}>
                        {`${gitLine()} · Verified ${cp().verifiedSteps.length} · Remaining ${cp().remainingAcceptance.length}`}
                      </Text>
                      <If when={audit().unresolvedSideEffects.length > 0}>
                        <Text class="text-xs" style={{ color: colors.blocked }}>
                          {`Unresolved: ${audit()
                            .unresolvedSideEffects.map((s) => `${s.kind}:${s.target}`)
                            .join(", ")}`}
                        </Text>
                      </If>
                    </View>

                    <View class="flex-row items-center gap-1.5 pt-0.5">
                      <If when={!isWaitingUpgrade()}>
                        <Button
                          variant="accent"
                          testID={`tasks-resume-${cp().taskId}`}
                          class="px-2.5 py-1 rounded-md"
                          label={isBusy() ? "Working..." : "Resume"}
                          disabled={busyTaskId() !== null}
                          onPress={() => resumeTask(item())}
                        />
                      </If>
                      <Button
                        variant="raised"
                        testID={`tasks-audit-${cp().taskId}`}
                        class="px-2 py-1 rounded-md border"
                        label="Audit"
                        disabled={busyTaskId() !== null}
                        onPress={() => auditTask(cp().taskId)}
                      />
                      <Button
                        variant="ghost"
                        testID={`tasks-dismiss-${cp().taskId}`}
                        class="px-2 py-1 rounded-md"
                        label="Dismiss"
                        disabled={busyTaskId() !== null}
                        onPress={() => dismissTask(cp().taskId)}
                      />
                    </View>
                  </View>
                );
              }}
            </Each>
          </If>
        </View>
      </Scroll>
    </View>
  );
}

mount(TasksMod);
