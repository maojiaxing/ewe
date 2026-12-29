import { Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import {
  agent,
  call,
  filterSessionsByScope,
  theme,
  workspace,
  type Conversation,
  type UiContextSnapshot,
} from "ewe";
import { Icon } from "ewe/ui";

export interface CompanionHostBridge {
  getUiContext?: () => Promise<UiContextSnapshot>;
  getRecentErrors?: () => string[];
  getExtensionRevisions?: () => Record<string, string>;
  onOpenConsole?: (conversationId?: string | null) => void;
  onCloseBubble?: () => void;
  onCloseConsole?: () => void;
  onFocusMain?: () => void;
  onHidePet?: () => void;
  onResetPosition?: () => void;
}

export function EweBubble(props: { bridge: CompanionHostBridge }) {
  const colors = theme();
  const draft = signal("");
  const includeUiCtx = signal(true);
  const sending = signal(false);
  const sendError = signal<string | null>(null);

  const eweSessions = () => filterSessionsByScope(agent.sessions(), "ewe");
  const activeEweConv = (): Conversation | null => {
    const byScope = agent.conversationForScope("ewe");
    if (byScope && byScope.scope === "ewe") return byScope;
    const list = eweSessions();
    const main = list.find(
      (c) => c.thread_type === "ewe" || c.active_bot_tag?.toLowerCase() === "ewe",
    );
    return main ?? list[0] ?? null;
  };

  const recentMessages = () => {
    const msgs = activeEweConv()?.messages ?? [];
    return msgs.slice(-4);
  };

  const runningCoordinators = () =>
    eweSessions().filter((s) => {
      const tag = s.active_bot_tag?.toLowerCase();
      const tt = s.thread_type?.toLowerCase();
      const isTaskBot =
        tag === "coordinator" ||
        tt === "coordinator" ||
        tag === "lonewolf" ||
        tt === "lonewolf";
      return isTaskBot && (s.turn_state === "running" || s.turn_state === "waiting_permission");
    });

  const pendingApprovalsCount = () => {
    let count = 0;
    for (const s of agent.sessions()) {
      count += s.pending_permissions?.length ?? 0;
      for (const r of s.subagent_runs ?? []) {
        count += r.pending_permissions?.length ?? 0;
      }
    }
    return count;
  };

  const isRunning = () => {
    const st = activeEweConv()?.turn_state;
    return st === "running" || st === "waiting_permission";
  };

  const buildSanitizedUiContext = async (): Promise<UiContextSnapshot | undefined> => {
    if (!includeUiCtx()) return undefined;
    try {
      const hostCtx = props.bridge.getUiContext
        ? await props.bridge.getUiContext()
        : await call<any>("v1.companion.ui_context.get", {}).catch(() => null);
      const chrome = workspace.chrome();
      const recentErrors = (props.bridge.getRecentErrors?.() ?? []).slice(0, 5);
      const extensionRevisions = props.bridge.getExtensionRevisions?.();
      return {
        workspaceMode: (hostCtx?.workspaceMode || chrome?.mode || "chat") as "chat" | "code" | "ewe",
        activeSurface: hostCtx?.activeSurface || chrome?.activeSurface || "pane-chat",
        activePanelId: hostCtx?.activePanelId ?? chrome?.activePanelId ?? null,
        layoutSlots: Array.isArray(hostCtx?.layoutSlots) ? hostCtx.layoutSlots : undefined,
        recentErrors: recentErrors.length > 0 ? recentErrors : undefined,
        extensionRevisions:
          extensionRevisions && Object.keys(extensionRevisions).length > 0
            ? extensionRevisions
            : undefined,
      };
    } catch {
      const chrome = workspace.chrome();
      return {
        workspaceMode: chrome?.mode || "chat",
        activeSurface: chrome?.activeSurface || "pane-chat",
        activePanelId: chrome?.activePanelId ?? null,
      };
    }
  };

  const handleSend = async () => {
    const text = draft().trim();
    if (!text || sending()) return;
    sending.set(true);
    sendError.set(null);
    try {
      const uiContext = await buildSanitizedUiContext();
      let convId = activeEweConv()?.id;
      if (!convId) {
        const created = await agent.setActive({
          conversationId: null,
          scope: "ewe",
          threadType: "ewe",
          botTag: "ewe",
        });
        convId = created.activeByScope?.ewe;
      }
      await agent.send({
        conversationId: convId,
        text,
        scope: "ewe",
        threadType: "ewe",
        botTag: "ewe",
        uiContext,
      });
      draft.set("");
    } catch (err: any) {
      sendError.set(String(err?.message || err));
    } finally {
      sending.set(false);
    }
  };

  const handleCancel = async () => {
    const convId = activeEweConv()?.id;
    if (!convId) return;
    await agent.cancel({ conversationId: convId }).catch(() => {});
  };

  return (
    <View
      testID="pixel-ewe-l1"
      class="flex-col rounded-xl border overflow-hidden"
      style={{
        width: 348,
        maxHeight: 420,
        backgroundColor: colors.popover,
        borderColor: colors.border,
        boxShadow: "0 14px 36px rgba(0, 0, 0, 0.34)",
      }}
    >
      {/* Header */}
      <View
        class="flex-row items-center justify-between px-3 py-2 border-b"
        style={{ backgroundColor: colors.chrome, borderColor: colors.border }}
      >
        <View class="flex-row items-center gap-1.5">
          <View
            class="px-1.5 py-0.5 rounded"
            style={{ backgroundColor: colors.accent }}
          >
            <Text
              class="font-mono"
              style={{ fontSize: 10, fontWeight: "700", color: colors.accent_foreground }}
            >
              @ewe
            </Text>
          </View>
          <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
            ewe 伴随体
          </Text>
          <View
            class="px-1.5 py-0.5 rounded border"
            style={{ borderColor: colors.border, backgroundColor: colors.surface }}
          >
            <Text class="font-mono" style={{ fontSize: 9.5, color: colors.muted }}>
              read-only
            </Text>
          </View>
        </View>
        <View class="flex-row items-center gap-1">
          <Button
            testID="pixel-ewe-l1-open-l2"
            class="px-2 py-1 rounded flex-row items-center gap-1"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => props.bridge.onOpenConsole?.(activeEweConv()?.id ?? null)}
          >
            <Text class="text-xs" style={{ color: colors.accent }}>
              Studio
            </Text>
            <Icon name="externalLink" size={12} color={colors.accent} />
          </Button>
          <Button
            testID="pixel-ewe-l1-close"
            class="w-6 h-6"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            accessibilityLabel="收起气泡"
            onPress={() => props.bridge.onCloseBubble?.()}
          >
            <Icon name="close" size={13} color={colors.muted} />
          </Button>
        </View>
      </View>

      {/* Pending approvals notice */}
      <If when={pendingApprovalsCount() > 0}>
        <View
          testID="pixel-ewe-l1-approvals"
          class="flex-row items-center justify-between px-3 py-1.5 border-b"
          style={{ backgroundColor: colors.surface, borderColor: colors.border }}
        >
          <Text class="text-xs" style={{ color: colors.blocked }}>
            {`有 ${pendingApprovalsCount()} 项待审批操作`}
          </Text>
          <Button
            class="px-2 py-0.5 rounded"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => {
              props.bridge.onCloseBubble?.();
              props.bridge.onFocusMain?.();
              void call("v1.command.run", {
                name: "stack.select",
                args: { stackId: "workspace-primary", blockId: "pane-review" },
              }).catch(() => {});
            }}
          >
            <Text class="text-xs" style={{ color: colors.accent }}>
              查看 Inbox
            </Text>
          </Button>
        </View>
      </If>

      {/* In-flight @coordinator capsules */}
      <If when={runningCoordinators().length > 0}>
        <View
          class="flex-row flex-wrap gap-1 px-3 py-1.5 border-b"
          style={{ borderColor: colors.border, backgroundColor: colors.chrome }}
        >
          <Each of={runningCoordinators()} key={(c) => c.id}>
            {(coord) => (
              <Button
                class="px-2 py-0.5 rounded-full border flex-row items-center gap-1"
                style={{
                  backgroundColor: colors.surface,
                  borderColor: colors.border,
                  color: colors.foreground,
                }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => props.bridge.onOpenConsole?.(coord().id)}
              >
                <View
                  class="rounded-full"
                  style={{
                    width: 6,
                    height: 6,
                    backgroundColor:
                      coord().turn_state === "waiting_permission"
                        ? colors.blocked
                        : colors.working,
                  }}
                />
                <Text class="text-xs" numberOfLines={1} style={{ color: colors.foreground }}>
                  {coord().title || (coord().active_bot_tag?.toLowerCase() === "lonewolf" ? "@lonewolf" : "@coordinator")}
                </Text>
              </Button>
            )}
          </Each>
        </View>
      </If>

      {/* Recent messages */}
      <Scroll class="flex-1" style={{ maxHeight: 200 }}>
        <View class="flex-col gap-2 px-3 py-2">
          <If
            when={recentMessages().length > 0}
            else={
              <Text class="text-xs" style={{ color: colors.muted }}>
                随时告诉我你想调整界面、检查诊断、派发后台改进任务或整理记忆。
              </Text>
            }
          >
            <Each of={recentMessages()} key={(m) => m.id}>
              {(msg) => (
                <View
                  class="flex-col gap-0.5 px-2.5 py-1.5 rounded-lg"
                  style={{
                    backgroundColor:
                      msg().role === "user" ? colors.surface : colors.background,
                    borderWidth: 1,
                    borderColor: colors.border,
                  }}
                >
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 9.5,
                      color: msg().role === "user" ? colors.dim : colors.accent,
                    }}
                  >
                    {msg().role === "user" ? "You" : "@ewe"}
                  </Text>
                  <Text
                    class="text-xs"
                    numberOfLines={4}
                    style={{ color: colors.foreground }}
                  >
                    {msg().content || "…"}
                  </Text>
                </View>
              )}
            </Each>
          </If>
        </View>
      </Scroll>

      {/* Composer */}
      <View
        class="flex-col gap-1.5 px-3 py-2 border-t"
        style={{ borderColor: colors.border, backgroundColor: colors.background }}
      >
        <If when={Boolean(sendError())}>
          <Text class="text-xs" style={{ color: colors.blocked }}>
            {sendError() || ""}
          </Text>
        </If>

        <View class="flex-row items-center justify-between gap-2">
          <Button
            testID="pixel-ewe-l1-ui-ctx-toggle"
            class="px-2 py-0.5 rounded-full border flex-row items-center gap-1"
            style={{
              backgroundColor: includeUiCtx() ? colors.surface : "transparent",
              borderColor: includeUiCtx() ? colors.accent : colors.border,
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
            <Text
              class="text-xs"
              style={{ color: includeUiCtx() ? colors.foreground : colors.muted }}
            >
              {includeUiCtx() ? "附带当前 UI 现场快照" : "不附带 UI 现场"}
            </Text>
          </Button>
          <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
            {workspace.mode().toUpperCase()}
          </Text>
        </View>

        <View class="flex-row items-end gap-1.5">
          <Input
            testID="pixel-ewe-l1-input"
            multiline
            autoFocus
            submitBehavior="submit"
            value={draft()}
            placeholder="让 ewe 帮你改点什么？"
            class="flex-1 text-xs px-2.5 py-1.5 rounded-lg border"
            style={{
              minHeight: 34,
              maxHeight: 96,
              backgroundColor: colors.input,
              borderColor: colors.border,
              color: colors.foreground,
              placeholderColor: colors.dim,
            }}
            onChange={(e) => draft.set(e.value)}
            onSubmit={() => void handleSend()}
          />
          <If
            when={isRunning()}
            else={
              <Button
                testID="pixel-ewe-l1-send"
                disabled={sending() || !draft().trim()}
                class="w-8 h-8 rounded-lg items-center justify-center"
                style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                hoverStyle={{ opacity: 0.9 }}
                onPress={() => void handleSend()}
              >
                <Icon name="arrowUp" size={14} color={colors.accent_foreground} />
              </Button>
            }
          >
            <Button
              testID="pixel-ewe-l1-stop"
              class="w-8 h-8 rounded-lg border items-center justify-center"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
                color: colors.foreground,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => void handleCancel()}
            >
              <Icon name="stop" size={12} color={colors.foreground} />
            </Button>
          </If>
        </View>
      </View>
    </View>
  );
}
