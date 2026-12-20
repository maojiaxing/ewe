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
  const surfaceStackId =
    typeof params.surfaceStackId === "string" ? params.surfaceStackId : "studio-surface";

  const entries = signal<TaskCheckpointEntry[]>([]);
  const selectedTaskId = signal<string | null>(null);
  const activeConversationId = signal<string>("");
  const loading = signal(false);
  const busyTaskId = signal<string | null>(null);
  const errorText = signal<string | null>(null);

  const openSession = async (conversationId: string) => {
    if (!conversationId) return;
    await agent.setActive({ conversationId });
    void host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId: surfaceStackId, blockId: "surface-agent" },
    });
  };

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

  const selectedEntry = (): TaskCheckpointEntry | null => {
    const list = entries();
    if (list.length === 0) return null;
    const id = selectedTaskId();
    return list.find((it) => it.checkpoint.taskId === id) ?? list[0];
  };

  if (!embedded) {
    return (
      <View
        testID="tasks-surface"
        class="flex-1 flex-col"
        style={{ backgroundColor: colors.background }}
      >
        <View
          class="h-10 flex-row items-center justify-between px-4 border-b"
          style={{
            backgroundColor: colors.background,
            borderColor: colors.border,
          }}
        >
          <View class="flex-row items-center gap-2">
            <Icon name="scheduled" size={14} color={colors.muted} />
            <Text class="font-mono text-xs font-semibold" style={{ color: colors.foreground }}>
              Tasks & Checkpoints
            </Text>
            <View class="px-1.5 py-0.5 rounded-md" style={{ backgroundColor: colors.raised }}>
              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.muted }}>
                {`${entries().length} active`}
              </Text>
            </View>
          </View>
          <View class="flex-row items-center gap-1.5">
            <Button
              variant="ghost"
              testID="tasks-refresh"
              class="h-7 px-2 rounded-md"
              onPress={refresh}
            >
              <Text class="font-mono text-xs" style={{ color: colors.muted }}>
                {loading() ? "Refreshing..." : "Refresh"}
              </Text>
            </Button>
            <Button
              variant="ghost"
              testID="tasks-back-agent"
              class="h-7 px-2 rounded-md"
              onPress={() =>
                host.call("v1.command.run", {
                  name: "stack.select",
                  args: { stackId: surfaceStackId, blockId: "surface-agent" },
                })
              }
            >
              <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                Agent ↗
              </Text>
            </Button>
          </View>
        </View>

        <If when={errorText() !== null}>
          <View
            class="px-4 py-2 border-b"
            style={{ backgroundColor: colors.surface, borderColor: colors.blocked }}
          >
            <Text class="text-xs" style={{ color: colors.blocked }}>
              {errorText() ?? ""}
            </Text>
          </View>
        </If>

        <If
          when={entries().length > 0}
          else={
            <View
              testID="tasks-empty"
              class="flex-1 flex-col items-center justify-center px-6 gap-2"
            >
              <Icon name="checkCircle" size={22} color={colors.done} />
              <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                No active task checkpoints
              </Text>
              <Text class="text-xs text-center" style={{ color: colors.dim, maxWidth: 420 }}>
                Interrupted or upgrade-paused tasks across all sessions appear here with workspace Git audit and recovery controls.
              </Text>
            </View>
          }
        >
          <View class="flex-1 flex-row">
            <View
              class="flex-col border-r"
              style={{
                width: 340,
                backgroundColor: colors.chrome,
                borderColor: colors.border,
              }}
            >
              <Scroll class="flex-1">
                <View class="flex-col p-2.5 gap-1.5">
                  <Each of={entries()} key={(item) => item.checkpoint.taskId}>
                    {(item) => {
                      const cp = () => item().checkpoint;
                      const audit = () => item().audit;
                      const badge = () => statusBadge(audit(), cp().state);
                      const isSel = () =>
                        selectedEntry()?.checkpoint.taskId === cp().taskId;
                      return (
                        <Button
                          variant="ghost"
                          testID={`tasks-card-${cp().taskId}`}
                          class="w-full p-2.5 rounded-lg border flex-col items-stretch gap-1"
                          style={{
                            backgroundColor: isSel() ? colors.raised : colors.surface,
                            borderColor: isSel() ? colors.accent : colors.border,
                          }}
                          onPress={() => selectedTaskId.set(cp().taskId)}
                        >
                          <View class="w-full flex-row items-center justify-between gap-2">
                            <Text
                              class="font-mono text-xs font-semibold"
                              style={{ color: badge().color }}
                            >
                              {badge().label}
                            </Text>
                            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                              {cp().conversationId}
                            </Text>
                          </View>
                          <Text
                            class="text-xs font-medium"
                            style={{ color: colors.foreground, numberOfLines: 2 }}
                          >
                            {cp().goal}
                          </Text>
                          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                            {`Verified ${cp().verifiedSteps.length} · Remaining ${cp().remainingAcceptance.length}`}
                          </Text>
                        </Button>
                      );
                    }}
                  </Each>
                </View>
              </Scroll>
            </View>

            <Scroll class="flex-1">
              <If when={selectedEntry() !== null}>
                <View class="w-full flex-col items-center p-6">
                  <View class="w-full flex-col gap-4" style={{ maxWidth: 760 }}>
                    {(() => {
                      const sel = selectedEntry()!;
                      const cp = sel.checkpoint;
                      const audit = sel.audit;
                      const badge = statusBadge(audit, cp.state);
                      const isWaitingUpgrade = audit.suggestedState === "waiting_upgrade";
                      const isBusy = busyTaskId() === cp.taskId;
                      const head = audit.gitHead ? audit.gitHead.slice(0, 8) : "—";
                      const dirty =
                        audit.gitDirty === true
                          ? "dirty"
                          : audit.gitDirty === false
                            ? "clean"
                            : "unknown";
                      return (
                        <View class="flex-col gap-4">
                          <View class="flex-row items-start justify-between gap-3">
                            <View class="flex-1 flex-col gap-1">
                              <View class="flex-row items-center gap-2">
                                <Text
                                  class="font-mono text-xs font-semibold"
                                  style={{ color: badge.color }}
                                >
                                  {badge.label}
                                </Text>
                                <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                                  {`HEAD ${head} · ${dirty}`}
                                </Text>
                              </View>
                              <Text class="text-base font-medium" style={{ color: colors.foreground }}>
                                {cp.goal}
                              </Text>
                            </View>
                            <Button
                              variant="ghost"
                              class="px-2 py-1 rounded-md"
                              onPress={() => openSession(cp.conversationId)}
                            >
                              <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                                Open session ↗
                              </Text>
                            </Button>
                          </View>

                          <View
                            class="rounded-xl border p-3.5 flex-col gap-2"
                            style={{
                              backgroundColor: colors.surface,
                              borderColor: colors.border,
                            }}
                          >
                            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                              RECOVERY AUDIT
                            </Text>
                            <Text class="text-xs" style={{ color: colors.foreground }}>
                              {audit.summary}
                            </Text>
                            <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                              {`Workspace: ${cp.workspaceRoot}`}
                            </Text>
                          </View>

                          <If when={audit.unresolvedSideEffects.length > 0}>
                            <View
                              class="rounded-xl border p-3.5 flex-col gap-1.5"
                              style={{
                                backgroundColor: colors.surface,
                                borderColor: colors.blocked,
                              }}
                            >
                              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.blocked }}>
                                UNRESOLVED SIDE EFFECTS
                              </Text>
                              <Each of={audit.unresolvedSideEffects} key={(s) => s.idempotencyKey}>
                                {(se) => (
                                  <Text class="font-mono text-xs" style={{ color: colors.foreground }}>
                                    {`• ${se().kind}: ${se().target}`}
                                  </Text>
                                )}
                              </Each>
                            </View>
                          </If>

                          <If when={cp.verifiedSteps.length > 0}>
                            <View
                              class="rounded-xl border p-3.5 flex-col gap-1.5"
                              style={{
                                backgroundColor: colors.surface,
                                borderColor: colors.border,
                              }}
                            >
                              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                                {`VERIFIED STEPS (${cp.verifiedSteps.length})`}
                              </Text>
                              <Each of={cp.verifiedSteps} key={(s) => s.name}>
                                {(st) => (
                                  <View class="flex-row items-center gap-2">
                                    <Icon name="check" size={12} color={colors.done} />
                                    <Text class="font-mono text-xs" style={{ color: colors.muted }}>
                                      {st().name}
                                    </Text>
                                  </View>
                                )}
                              </Each>
                            </View>
                          </If>

                          <If when={cp.remainingAcceptance.length > 0}>
                            <View
                              class="rounded-xl border p-3.5 flex-col gap-1.5"
                              style={{
                                backgroundColor: colors.surface,
                                borderColor: colors.border,
                              }}
                            >
                              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                                {`REMAINING ACCEPTANCE (${cp.remainingAcceptance.length})`}
                              </Text>
                              <Each of={cp.remainingAcceptance} key={(s) => s}>
                                {(acc) => (
                                  <Text class="text-xs" style={{ color: colors.muted }}>
                                    {`• ${acc()}`}
                                  </Text>
                                )}
                              </Each>
                            </View>
                          </If>

                          <View class="flex-row items-center gap-2">
                            <If when={!isWaitingUpgrade}>
                              <Button
                                variant="accent"
                                testID={`tasks-resume-${cp.taskId}`}
                                label={isBusy ? "Working..." : "Resume in new turn"}
                                disabled={busyTaskId() !== null}
                                onPress={() => resumeTask(sel)}
                              />
                            </If>
                            <Button
                              variant="raised"
                              testID={`tasks-audit-${cp.taskId}`}
                              label="Re-audit Workspace"
                              disabled={busyTaskId() !== null}
                              onPress={() => auditTask(cp.taskId)}
                            />
                            <Button
                              variant="ghost"
                              testID={`tasks-dismiss-${cp.taskId}`}
                              label="Dismiss"
                              disabled={busyTaskId() !== null}
                              onPress={() => dismissTask(cp.taskId)}
                            />
                          </View>
                        </View>
                      );
                    })()}
                  </View>
                </View>
              </If>
            </Scroll>
          </View>
        </If>
      </View>
    );
  }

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
