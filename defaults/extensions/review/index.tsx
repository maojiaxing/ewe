import { Scroll, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  agent,
  call,
  onCleanup,
  theme,
  usePanelProps,
  workspace,
  type AgentState,
  type Conversation,
  type PendingPermission,
} from "ewe";
import { Icon } from "ewe/ui";

interface ApprovalItem {
  key: string;
  kind: "thread" | "subagent";
  conversationId: string;
  conversationTitle: string;
  runId?: string;
  subagentRole?: string;
  subagentTitle?: string;
  permission: PendingPermission;
}

export default function Review() {
  const colors = theme();
  const params = usePanelProps<{ primaryStackId?: string; sideSlotId?: string }>();
  const primaryStackId = () =>
    typeof params.primaryStackId === "string" ? params.primaryStackId : "workspace-primary";
  const sideSlotId = () =>
    typeof params.sideSlotId === "string" ? params.sideSlotId : "workspace-side";

  const approvals = signal<ApprovalItem[]>([]);
  const busyKey = signal<string | null>(null);
  const errorText = signal<string | null>(null);
  let disposed = false;

  const extractApprovals = (sessions: Conversation[]): ApprovalItem[] => {
    const out: ApprovalItem[] = [];
    for (const s of sessions) {
      const title = s.title?.trim() || s.id;
      for (const perm of s.pending_permissions ?? []) {
        out.push({
          key: `thread:${s.id}:${perm.request_id}`,
          kind: "thread",
          conversationId: s.id,
          conversationTitle: title,
          permission: perm,
        });
      }
      for (const run of s.subagent_runs ?? []) {
        for (const perm of run.pending_permissions ?? []) {
          out.push({
            key: `sub:${s.id}:${run.id}:${perm.request_id}`,
            kind: "subagent",
            conversationId: s.id,
            conversationTitle: title,
            runId: run.id,
            subagentRole: run.role_label ?? undefined,
            subagentTitle: run.title || run.role_label || run.id,
            permission: perm,
          });
        }
      }
    }
    return out;
  };

  const applyAgentState = (state: AgentState) => {
    if (!disposed && Array.isArray(state?.sessions)) {
      approvals.set(extractApprovals(state.sessions));
    }
  };

  const refresh = async () => {
    try {
      const agState = await agent.getActive();
      applyAgentState(agState);
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "Failed to load approval inbox"));
    }
  };

  const openTarget = async (item: ApprovalItem) => {
    await agent.setActive({ conversationId: item.conversationId });
    await call("v1.command.run", {
      name: "stack.select",
      args: { stackId: primaryStackId(), blockId: "pane-chat" },
    });
    if (item.kind === "subagent" && item.runId) {
      await workspace.openPanel({
        slot: sideSlotId(),
        panelId: "subagent-pane",
        payload: { runId: item.runId },
      });
    }
  };

  const handleDecision = async (item: ApprovalItem, allow: boolean) => {
    if (busyKey()) return;
    busyKey.set(item.key);
    errorText.set(null);
    try {
      if (item.kind === "subagent" && item.runId) {
        await agent.approveSubagent({
          conversationId: item.conversationId,
          runId: item.runId,
          requestId: item.permission.request_id,
          allow,
        });
      } else {
        await agent.approve({
          conversationId: item.conversationId,
          requestId: item.permission.request_id,
          allow,
        });
      }
      await refresh();
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "Approval action failed"));
    } finally {
      if (!disposed) busyKey.set(null);
    }
  };

  const offChange = agent.onChange(applyAgentState);
  onCleanup(() => {
    disposed = true;
    offChange();
  });
  applyAgentState(agent.state());
  void refresh();

  return (
    <View
      testID="review-surface"
      class="flex-1 flex-col"
      style={{ backgroundColor: colors.background }}
    >
      <If when={Boolean(errorText())}>
        <View
          class="px-4 py-2 border-b"
          style={{ backgroundColor: colors.surface, borderColor: colors.blocked }}
        >
          <Text class="text-xs" style={{ color: colors.blocked }}>
            {errorText() || ""}
          </Text>
        </View>
      </If>

      <Scroll class="flex-1">
        <View class="w-full flex-col items-center px-6 py-6">
          <View class="w-full flex-col gap-3" style={{ maxWidth: 760 }}>
            <View class="flex-row items-center justify-between">
              <View class="flex-row items-center gap-2">
                <Icon name="inbox" size={16} color={colors.accent} />
                <Text class="text-sm font-semibold" style={{ color: colors.foreground }}>
                  Pending Approvals
                </Text>
                <View class="px-2 py-0.5 rounded-full" style={{ backgroundColor: colors.surface }}>
                  <Text class="text-xs font-mono" style={{ color: colors.muted }}>
                    {String(approvals().length)}
                  </Text>
                </View>
              </View>
              <Button
                class="px-2 py-1 rounded-md"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={refresh}
              >
                <Text class="text-xs" style={{ color: colors.muted }}>
                  Refresh
                </Text>
              </Button>
            </View>

            <If
              when={approvals().length > 0}
              else={
                <View
                  testID="review-empty"
                  class="py-16 flex-col items-center justify-center gap-2 rounded-xl border"
                  style={{
                    backgroundColor: colors.surface,
                    borderColor: colors.border,
                  }}
                >
                  <Icon name="checkCircle" size={22} color={colors.done} />
                  <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                    All caught up
                  </Text>
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    暂无等待审批的 Thread 或 Subagent 权限请求
                  </Text>
                </View>
              }
            >
              <Each of={approvals()} key={(it) => it.key}>
                {(item) => {
                  const isBusy = () => busyKey() === item().key;
                  return (
                    <View
                      testID={`approval-card-${item().permission.request_id}`}
                      class="flex-col gap-2.5 p-3.5 rounded-xl border"
                      style={{
                        backgroundColor: colors.surface,
                        borderColor: colors.border,
                      }}
                    >
                      <View class="flex-row items-center justify-between gap-2">
                        <View class="flex-row items-center gap-2 flex-1">
                          <Icon name="alertTriangle" size={14} color={colors.working} />
                          <Text
                            class="text-xs font-semibold"
                            style={{ color: colors.foreground }}
                            numberOfLines={1}
                          >
                            {item().conversationTitle}
                          </Text>
                          <If when={item().kind === "subagent"}>
                            <View
                              class="px-1.5 py-0.5 rounded border"
                              style={{
                                backgroundColor: colors.chrome,
                                borderColor: colors.border,
                              }}
                            >
                              <Text class="text-xs font-mono" style={{ color: colors.accent }}>
                                {`Subagent · ${item().subagentTitle ?? item().subagentRole ?? "worker"}`}
                              </Text>
                            </View>
                          </If>
                        </View>
                        <Button
                          class="px-2 py-0.5 rounded"
                          style={{ backgroundColor: "transparent", color: colors.muted }}
                          hoverStyle={{ backgroundColor: colors.hover }}
                          onPress={() => openTarget(item())}
                        >
                          <Text class="text-xs" style={{ color: colors.muted }}>
                            Open ↗
                          </Text>
                        </Button>
                      </View>

                      <Text class="text-xs" style={{ color: colors.foreground }}>
                        {item().permission.summary}
                      </Text>

                      <View class="flex-row items-center justify-end gap-2">
                        <Button
                          testID={`approval-deny-${item().permission.request_id}`}
                          class="px-3 py-1 rounded-md border"
                          style={{
                            backgroundColor: "transparent",
                            color: colors.muted,
                            borderColor: colors.border,
                          }}
                          hoverStyle={{ backgroundColor: colors.hover }}
                          disabled={isBusy()}
                          onPress={() => handleDecision(item(), false)}
                        >
                          <Text class="text-xs" style={{ color: colors.muted }}>
                            Deny
                          </Text>
                        </Button>
                        <Button
                          testID={`approval-allow-${item().permission.request_id}`}
                          class="px-3 py-1 rounded-md"
                          style={{
                            backgroundColor: colors.accent,
                            color: colors.accent_foreground,
                          }}
                          hoverStyle={{ opacity: 0.9 }}
                          disabled={isBusy()}
                          onPress={() => handleDecision(item(), true)}
                        >
                          <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                            Allow
                          </Text>
                        </Button>
                      </View>
                    </View>
                  );
                }}
              </Each>
            </If>
          </View>
        </View>
      </Scroll>
    </View>
  );
}
