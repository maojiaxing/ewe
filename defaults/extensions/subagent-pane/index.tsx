import { effect, Scroll, signal, Text, View } from "nsh";
import { Button, TextView } from "nsh/base";
import {
  agent,
  onCleanup,
  theme,
  useWorkspacePanel,
  type AgentTurnState,
  type ChatMessage,
  type SubagentRun,
  type SubagentRunSummary,
} from "ewe";
import { Icon } from "ewe/ui";

function statusLabel(state: AgentTurnState): string {
  switch (state) {
    case "running":
      return "Running";
    case "waiting_permission":
      return "Waits on you";
    case "completed":
      return "Completed";
    case "cancelled":
      return "Cancelled";
    case "interrupted":
      return "Interrupted";
    case "failed":
      return "Failed";
    default:
      return "Idle";
  }
}

function statusColor(state: AgentTurnState): string {
  const c = theme();
  switch (state) {
    case "running":
      return c.accent;
    case "waiting_permission":
      return c.working;
    case "completed":
      return c.done;
    case "failed":
    case "interrupted":
      return c.blocked;
    default:
      return c.muted;
  }
}

function canCancelRun(run: SubagentRunSummary): boolean {
  if (run.carrier.kind === "embedded") {
    return Boolean(run.carrier.can_cancel);
  }
  return true;
}

function textViewStyles() {
  const colors = theme();
  return {
    root: { color: colors.foreground, fontSize: 14, lineHeight: 23 },
    paragraph: { color: colors.foreground },
    heading1: { color: colors.foreground, fontSize: 17, fontWeight: "600" },
    heading2: { color: colors.foreground, fontSize: 15.5, fontWeight: "600" },
    heading3: { color: colors.foreground, fontSize: 14.5, fontWeight: "600" },
    strong: { color: colors.foreground, fontWeight: "600" },
    blockquote: { borderColor: colors.input, color: colors.muted },
    listMarker: { color: colors.dim },
    link: { color: colors.accent },
    code: {
      backgroundColor: colors.raised,
      color: colors.foreground,
      borderRadius: 5,
      paddingHorizontal: 5,
      fontSize: 12.5,
    },
    codeBlock: {
      backgroundColor: colors.surface,
      borderColor: colors.border,
      borderWidth: 1,
      borderRadius: 10,
      padding: 12,
    },
    codeBlockCode: {
      color: colors.foreground,
      fontSize: 12.5,
      lineHeight: 20,
    },
  };
}

export default function SubagentPane() {
  const panelCtx = useWorkspacePanel("workspace-side", "subagent-pane");
  const selectedRunId = signal<string | null>(null);
  const fullRun = signal<SubagentRun | null>(null);
  const loadingTranscript = signal(false);
  const actionBusy = signal(false);
  let disposed = false;

  const conv = () => agent.conversation();
  const runs = (): SubagentRunSummary[] => conv()?.subagent_runs ?? [];

  const activeRunSummary = (): SubagentRunSummary | null => {
    const list = runs();
    if (list.length === 0) return null;
    const sel = selectedRunId();
    if (sel) {
      const hit = list.find((r) => r.id === sel);
      if (hit) return hit;
    }
    return list[list.length - 1] ?? null;
  };

  effect(() => {
    const payload = panelCtx().payload;
    if (payload && typeof payload.runId === "string" && payload.runId) {
      selectedRunId.set(payload.runId);
    }
  });

  effect(() => {
    const c = conv();
    const summary = activeRunSummary();
    if (!c || !summary) {
      fullRun.set(null);
      return;
    }
    const cid = c.id;
    const rid = summary.id;
    loadingTranscript.set(true);
    agent
      .getSubagent({ conversationId: cid, runId: rid })
      .then((res) => {
        if (!disposed && activeRunSummary()?.id === rid) {
          fullRun.set(res);
        }
      })
      .catch(() => {})
      .finally(() => {
        if (!disposed) loadingTranscript.set(false);
      });
  });

  const offSub = agent.onSubagentChange((ev) => {
    if (disposed) return;
    const c = conv();
    const summary = activeRunSummary();
    if (!c || !summary) return;
    if (ev.conversationId === c.id && ev.runId === summary.id) {
      if (ev.run) {
        fullRun.set(ev.run);
      } else {
        agent
          .getSubagent({ conversationId: c.id, runId: summary.id })
          .then((res) => {
            if (!disposed) fullRun.set(res);
          })
          .catch(() => {});
      }
    }
  });
  onCleanup(() => {
    disposed = true;
    offSub();
  });

  const handleCancel = async (run: SubagentRunSummary) => {
    const c = conv();
    if (!c || actionBusy()) return;
    actionBusy.set(true);
    try {
      await agent.cancelSubagent({ conversationId: c.id, runId: run.id });
    } finally {
      if (!disposed) actionBusy.set(false);
    }
  };

  const handleApprove = async (run: SubagentRunSummary, requestId: string, allow: boolean) => {
    const c = conv();
    if (!c || actionBusy()) return;
    actionBusy.set(true);
    try {
      await agent.approveSubagent({
        conversationId: c.id,
        runId: run.id,
        requestId,
        allow,
      });
    } finally {
      if (!disposed) actionBusy.set(false);
    }
  };

  const handlePromote = async (run: SubagentRunSummary) => {
    const c = conv();
    if (!c || actionBusy()) return;
    actionBusy.set(true);
    try {
      await agent.promoteSubagent({ conversationId: c.id, runId: run.id });
    } finally {
      if (!disposed) actionBusy.set(false);
    }
  };

  const jumpToPromoted = async (threadId: string) => {
    await agent.setActive({ conversationId: threadId });
  };

  const activeMessages = (): ChatMessage[] => {
    const r = activeRunSummary();
    const fr = fullRun();
    if (!r || !fr || fr.id !== r.id) return [];
    return fr.transcript ?? [];
  };

  return (
    <View
      testID="subagent-pane"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: theme().chrome,
        borderColor: theme().border,
      }}
    >
      <If
        when={runs().length > 0}
        else={
          <View class="flex-1 items-center justify-center p-6 gap-2">
            <Icon name="layers" size={20} color={theme().dim} />
            <Text class="text-xs font-medium" style={{ color: theme().muted }}>
              当前对话暂无 Subagent 运行记录
            </Text>
            <Text class="text-xs" style={{ color: theme().dim }}>
              Agent 派发一次性探索、调研或编码任务后会在此实时展示
            </Text>
          </View>
        }
      >
        <View
          class="flex-col gap-1 p-2 border-b"
          style={{ borderColor: theme().border, maxHeight: 168 }}
        >
          <Scroll class="flex-1">
            <View class="flex-col gap-1">
              <Each of={runs()} key={(r) => r.id}>
                {(run) => {
                  const isSel = () => activeRunSummary()?.id === run().id;
                  const isHosted = () => run().carrier.kind === "hosted";
                  return (
                    <Button
                      testID={`subagent-item-${run().id}`}
                      class="w-full px-2.5 py-1.5 rounded-md flex-row items-center justify-between gap-2 border"
                      style={{
                        backgroundColor: isSel() ? theme().surface : "transparent",
                        borderColor: isSel() ? theme().border : "transparent",
                        color: theme().muted,
                      }}
                      hoverStyle={{ backgroundColor: theme().hover }}
                      onPress={() => selectedRunId.set(run().id)}
                    >
                      <View class="flex-row items-center gap-2 flex-1">
                        <View
                          class="w-2 h-2 rounded-full"
                          style={{ backgroundColor: statusColor(run().state) }}
                        />
                        <Text
                          class="text-xs font-medium"
                          style={{ color: theme().foreground }}
                          numberOfLines={1}
                        >
                          {run().title || run().role_label || run().id}
                        </Text>
                      </View>
                      <View class="flex-row items-center gap-1.5">
                        <Text class="text-xs" style={{ color: theme().dim }}>
                          {isHosted() ? "Hosted" : "Embedded"}
                        </Text>
                        <Text class="text-xs" style={{ color: statusColor(run().state) }}>
                          {statusLabel(run().state)}
                        </Text>
                      </View>
                    </Button>
                  );
                }}
              </Each>
            </View>
          </Scroll>
        </View>

        <If when={activeRunSummary() !== null}>
          <View class="flex-1 flex-col">
            <View
              class="flex-col gap-2 px-3 py-2.5 border-b"
              style={{
                borderColor: theme().border,
                backgroundColor: theme().background,
              }}
            >
              <View class="flex-row items-center justify-between gap-2">
                <View class="flex-col flex-1 gap-0.5">
                  <Text class="text-xs font-semibold" style={{ color: theme().foreground }}>
                    {activeRunSummary()?.title || activeRunSummary()?.role_label || ""}
                  </Text>
                  <If when={Boolean(activeRunSummary()?.role_label)}>
                    <Text class="text-xs font-mono" style={{ color: theme().muted }}>
                      {activeRunSummary()?.role_label ?? ""}
                    </Text>
                  </If>
                </View>
                <View class="flex-row items-center gap-1.5">
                  <If
                    when={
                      (activeRunSummary()?.state === "running" ||
                        activeRunSummary()?.state === "waiting_permission") &&
                      Boolean(activeRunSummary() && canCancelRun(activeRunSummary()!))
                    }
                  >
                    <Button
                      testID="subagent-stop-btn"
                      class="px-2 py-1 rounded-md flex-row items-center gap-1 border"
                      style={{
                        borderColor: theme().border,
                        backgroundColor: theme().surface,
                        color: theme().foreground,
                      }}
                      hoverStyle={{ backgroundColor: theme().hover }}
                      disabled={actionBusy()}
                      onPress={() => {
                        const r = activeRunSummary();
                        if (r) void handleCancel(r);
                      }}
                    >
                      <Icon name="stop" size={10} color={theme().blocked} />
                      <Text class="text-xs" style={{ color: theme().blocked }}>
                        停止
                      </Text>
                    </Button>
                  </If>
                  <If
                    when={
                      activeRunSummary()?.carrier.kind === "hosted" &&
                      !activeRunSummary()?.promoted_thread_id
                    }
                  >
                    <Button
                      testID="subagent-promote-btn"
                      class="px-2.5 py-1 rounded-md flex-row items-center gap-1"
                      style={{
                        backgroundColor: theme().accent,
                        color: theme().accent_foreground,
                      }}
                      hoverStyle={{ opacity: 0.9 }}
                      disabled={actionBusy()}
                      onPress={() => {
                        const r = activeRunSummary();
                        if (r) void handlePromote(r);
                      }}
                    >
                      <Icon name="externalLink" size={11} color={theme().accent_foreground} />
                      <Text class="text-xs font-medium" style={{ color: theme().accent_foreground }}>
                        转为独立 Thread
                      </Text>
                    </Button>
                  </If>
                  <If when={Boolean(activeRunSummary()?.promoted_thread_id)}>
                    <Button
                      testID="subagent-open-promoted-btn"
                      class="px-2.5 py-1 rounded-md flex-row items-center gap-1 border"
                      style={{
                        borderColor: theme().accent,
                        backgroundColor: theme().surface,
                        color: theme().foreground,
                      }}
                      hoverStyle={{ backgroundColor: theme().hover }}
                      onPress={() => {
                        const tid = activeRunSummary()?.promoted_thread_id;
                        if (tid) void jumpToPromoted(tid);
                      }}
                    >
                      <Icon name="externalLink" size={11} color={theme().accent} />
                      <Text class="text-xs" style={{ color: theme().accent }}>
                        打开独立 Thread
                      </Text>
                    </Button>
                  </If>
                </View>
              </View>

              <View class="flex-row items-center gap-3 flex-wrap">
                <If when={Boolean(activeRunSummary()?.cwd)}>
                  <View class="flex-row items-center gap-1">
                    <Icon name="folder" size={11} color={theme().dim} />
                    <Text class="text-xs font-mono" style={{ color: theme().dim }}>
                      {activeRunSummary()?.cwd ?? ""}
                    </Text>
                  </View>
                </If>
                <If
                  when={
                    (activeRunSummary()?.usage?.diff_added ?? 0) > 0 ||
                    (activeRunSummary()?.usage?.diff_removed ?? 0) > 0
                  }
                >
                  <View class="flex-row items-center gap-1">
                    <Text class="text-xs font-mono" style={{ color: theme().done }}>
                      {`+${activeRunSummary()?.usage?.diff_added ?? 0}`}
                    </Text>
                    <Text class="text-xs font-mono" style={{ color: theme().blocked }}>
                      {`-${activeRunSummary()?.usage?.diff_removed ?? 0}`}
                    </Text>
                  </View>
                </If>
              </View>
            </View>

            <If when={(activeRunSummary()?.pending_permissions?.length ?? 0) > 0}>
              <View
                class="flex-col gap-1.5 px-3 py-2 border-b"
                style={{
                  backgroundColor: theme().surface,
                  borderColor: theme().working,
                }}
              >
                <Each of={activeRunSummary()?.pending_permissions ?? []} key={(p) => p.request_id}>
                  {(perm) => (
                    <View class="flex-row items-center justify-between gap-2">
                      <View class="flex-row items-center gap-1.5 flex-1">
                        <Icon name="alertTriangle" size={13} color={theme().working} />
                        <Text class="text-xs flex-1" style={{ color: theme().foreground }}>
                          {perm().summary}
                        </Text>
                      </View>
                      <View class="flex-row items-center gap-1">
                        <Button
                          testID={`subagent-approve-${perm().request_id}`}
                          class="px-2 py-0.5 rounded"
                          style={{
                            backgroundColor: theme().accent,
                            color: theme().accent_foreground,
                          }}
                          hoverStyle={{ opacity: 0.9 }}
                          disabled={actionBusy()}
                          onPress={() => {
                            const r = activeRunSummary();
                            if (r) void handleApprove(r, perm().request_id, true);
                          }}
                        >
                          <Text class="text-xs" style={{ color: theme().accent_foreground }}>
                            允许
                          </Text>
                        </Button>
                        <Button
                          class="px-2 py-0.5 rounded border"
                          style={{
                            backgroundColor: "transparent",
                            color: theme().muted,
                            borderColor: theme().border,
                          }}
                          hoverStyle={{ backgroundColor: theme().hover }}
                          disabled={actionBusy()}
                          onPress={() => {
                            const r = activeRunSummary();
                            if (r) void handleApprove(r, perm().request_id, false);
                          }}
                        >
                          <Text class="text-xs" style={{ color: theme().muted }}>
                            拒绝
                          </Text>
                        </Button>
                      </View>
                    </View>
                  )}
                </Each>
              </View>
            </If>

            <Scroll class="flex-1">
              <View class="flex-col gap-2.5 p-3">
                <If when={Boolean(activeRunSummary()?.error_message)}>
                  <View
                    class="p-2.5 rounded-lg border"
                    style={{
                      backgroundColor: theme().surface,
                      borderColor: theme().blocked,
                    }}
                  >
                    <Text class="text-xs" style={{ color: theme().blocked }}>
                      {activeRunSummary()?.error_message ?? ""}
                    </Text>
                  </View>
                </If>

                <If when={loadingTranscript() && activeMessages().length === 0}>
                  <Text class="text-xs" style={{ color: theme().dim }}>
                    加载执行过程…
                  </Text>
                </If>

                <If
                  when={activeMessages().length > 0}
                  else={
                    <If when={Boolean(activeRunSummary()?.summary)}>
                      <View
                        class="p-2.5 rounded-lg border"
                        style={{
                          backgroundColor: theme().background,
                          borderColor: theme().border,
                        }}
                      >
                        <TextView
                          markdown={activeRunSummary()?.summary ?? ""}
                          selectable
                          styles={textViewStyles()}
                        />
                      </View>
                    </If>
                  }
                >
                  <Each of={activeMessages()} key={(m) => m.id}>
                    {(msg) => (
                      <View
                        class="flex-col gap-1 p-2.5 rounded-lg border"
                        style={{
                          backgroundColor:
                            msg().role === "user" ? theme().surface : theme().background,
                          borderColor: theme().border,
                        }}
                      >
                        <Text class="text-xs font-medium" style={{ color: theme().dim }}>
                          {msg().role === "user" ? "Task" : "Assistant"}
                        </Text>
                        <If when={Boolean(msg().content)}>
                          <TextView
                            markdown={msg().content}
                            selectable
                            styles={textViewStyles()}
                          />
                        </If>
                        <If when={(msg().steps?.length ?? 0) > 0}>
                          <View class="flex-col gap-1 mt-1">
                            <Each
                              of={msg().steps ?? []}
                              key={(s, idx) => s.id ?? `${msg().id}-${idx}`}
                            >
                              {(step) => (
                                <View
                                  class="flex-row items-center justify-between px-2 py-1 rounded border"
                                  style={{
                                    backgroundColor: theme().chrome,
                                    borderColor: theme().border,
                                  }}
                                >
                                  <Text class="text-xs font-mono" style={{ color: theme().muted }}>
                                    {step().label}
                                  </Text>
                                  <If when={Boolean(step().status)}>
                                    <Text class="text-xs" style={{ color: theme().dim }}>
                                      {step().status ?? ""}
                                    </Text>
                                  </If>
                                </View>
                              )}
                            </Each>
                          </View>
                        </If>
                      </View>
                    )}
                  </Each>
                </If>
              </View>
            </Scroll>
          </View>
        </If>
      </If>
    </View>
  );
}
