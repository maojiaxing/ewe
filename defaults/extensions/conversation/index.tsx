import { Scroll, Text } from "nsh";
import { theme, usePanelProps, useStorage, workspace } from "ewe";
import { Button, Icon, View } from "ewe/ui";
import { Spinner } from "./activity";
import { Composer } from "./composer";
import { MessageRow } from "./message-row";
import { createConversationStore } from "./store";
import { formatElapsedDuration, getGreeting, groupMessagesIntoTurns } from "./types";

export default function Conversation() {
  const colors = theme();
  const params = usePanelProps<{
    sideSlotId?: string;
    conversationId?: string;
    projectId?: string;
  }>();
  const storage = useStorage();
  const sideSlotId =
    typeof params.sideSlotId === "string" ? params.sideSlotId : "workspace-side";
  const store = createConversationStore({
    sideSlotId,
    conversationId: typeof params.conversationId === "string" ? params.conversationId : undefined,
    projectId: typeof params.projectId === "string" ? params.projectId : undefined,
    storage,
  });

  void store.refresh();

  const isStudio = () => workspace.mode() === "studio";

  const activeSegmentId = (): string | null => {
    if (!store.isRunning()) return null;
    const msgs = store.messages();
    const last = msgs[msgs.length - 1];
    const activeTurn = store.activeTurnId();
    if (last && last.role === "assistant" && (!activeTurn || last.turn_id === activeTurn)) {
      return last.id;
    }
    return null;
  };

  const showFallbackSpinner = (): boolean => {
    if (!store.isRunning()) return false;
    const msgs = store.messages();
    const last = msgs[msgs.length - 1];
    const activeTurn = store.activeTurnId();
    const hasActiveAssistant =
      Boolean(last) &&
      last.role === "assistant" &&
      (!activeTurn || last.turn_id === activeTurn);
    if (!hasActiveAssistant) return true;
    const hasThinking = Boolean(last.thinking && last.thinking.trim().length > 0);
    const hasSteps = (last.steps?.length ?? 0) > 0;
    const hasContent = Boolean(last.content && last.content.trim().length > 0);
    return !hasThinking && !hasSteps && !hasContent;
  };

  const liveElapsedText = () => formatElapsedDuration(store.turnElapsedMs());

  const folderLabel = () => {
    const proj = store.projects().find((p) => p.id === store.selectedProjectId());
    if (proj) return proj.name;
    const cwd = store.selectedCwd();
    if (cwd) {
      const segs = cwd.split(/[\\/]/).filter(Boolean);
      return segs[segs.length - 1] || cwd;
    }
    return "No folder";
  };

  const hostLabel = () => {
    const mid = store.selectedMachineId();
    if (!mid) return "Local";
    const m = store.machines().find((it) => it.machine_id === mid);
    return m?.name || mid;
  };

  const modelSummaryLabel = () => {
    const prov = store.lastModelProvenance();
    return (
      prov?.resolvedModelName ||
      store.selectedModel() ||
      store.selectedModelFamily() ||
      "Default"
    );
  };

  const renderInlineEnvBar = () => (
    <View
      testID="conversation-env-bar"
      class="w-full h-6 flex-row items-center justify-between px-1 pt-1"
    >
      <View class="flex-row items-center gap-2.5">
        <View class="flex-row items-center gap-1">
          <Icon name="folder" size={11} color={colors.dim} />
          <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
            {folderLabel()}
          </Text>
        </View>
        <View class="flex-row items-center gap-1">
          <Icon name="monitor" size={11} color={colors.dim} />
          <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
            {hostLabel()}
          </Text>
        </View>
        <If when={Boolean(store.branch())}>
          <View class="flex-row items-center gap-1">
            <Icon name="gitBranch" size={11} color={colors.dim} />
            <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
              {store.branch()}
            </Text>
          </View>
        </If>
      </View>

      <View class="flex-row items-center gap-2.5">
        <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
          {modelSummaryLabel()}
        </Text>
        <If when={Boolean(store.selectedEffort())}>
          <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
            {store.selectedEffort() || ""}
          </Text>
        </If>
        <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
          {store.permissionMode() === "auto" ? "auto" : "ask"}
        </Text>
      </View>
    </View>
  );

  return (
    <View testID="conversation" class="flex-1 flex-col" tone="background">
      <If when={store.workerUpdateAvailable()}>
        <View
          testID="conversation-worker-update-banner"
          class="flex-col gap-1 px-4 py-2 border-b"
          style={{ backgroundColor: colors.surface, borderColor: colors.border }}
        >
          <View class="flex-row items-center justify-between gap-2">
            <Text class="text-xs" style={{ color: colors.foreground }}>
              后台本地 Worker 版本与当前 ewe 不一致，可在无活跃任务时安全更新。
            </Text>
            <Button
              variant="accent"
              label={store.workerUpdating() ? "Updating…" : "Update Worker"}
              disabled={store.workerUpdating() || store.isRunning()}
              onPress={() => void store.updateWorker()}
            />
          </View>
          <If when={Boolean(store.workerUpdateError())}>
            <Text class="text-xs" style={{ color: colors.blocked }}>
              {store.workerUpdateError() || ""}
            </Text>
          </If>
        </View>
      </If>

      <If when={store.turnState() === "interrupted"}>
        <View
          testID="conversation-interrupted-banner"
          class="flex-row items-center justify-between px-4 py-2 border-b gap-2"
          style={{ backgroundColor: colors.surface, borderColor: colors.working }}
        >
          <View class="flex-row items-center gap-2 flex-1">
            <Icon name="alertTriangle" size={14} color={colors.working} />
            <Text class="text-xs" style={{ color: colors.foreground }}>
              Session was interrupted before finishing.
            </Text>
          </View>
          <Button
            variant="accent"
            testID="conversation-try-again"
            label="Try again"
            disabled={store.isRunning()}
            onPress={() => {
              void store.sendDirectMessage("请检查上次中断前的状态并继续完成任务。");
            }}
          />
        </View>
      </If>

      <If when={store.turnState() === "unknown"}>
        <View
          testID="conversation-turn-unknown-banner"
          class="flex-row items-center justify-between px-4 py-2 border-b"
          style={{ backgroundColor: colors.surface, borderColor: colors.blocked }}
        >
          <Text class="text-xs" style={{ color: colors.foreground }}>
            上次回合因后台中断状态未明（未自动重发），请核对工作区文件后再决定继续。
          </Text>
        </View>
      </If>

      <If when={store.activeTaskCheckpoints().length > 0}>
        <View testID="conversation-task-checkpoint-banner" class="flex-col">
          <Each of={store.activeTaskCheckpoints()} key={(it) => it.checkpoint.taskId}>
            {(entry) => {
              const cp = () => entry().checkpoint;
              const audit = () => entry().audit;
              const isWaitingUpgrade = () => audit().suggestedState === "waiting_upgrade";
              const needsConfirm = () => audit().requiresHumanConfirmation;
              const accentColor = () =>
                isWaitingUpgrade()
                  ? colors.working
                  : needsConfirm()
                    ? colors.blocked
                    : colors.done;
              const badgeText = () =>
                isWaitingUpgrade()
                  ? "等待 Worker 升级"
                  : needsConfirm()
                    ? "待人工确认"
                    : "可续接任务";
              const unresolvedSummary = () =>
                audit()
                  .unresolvedSideEffects.map((se) => `${se.kind}: ${se.target}`)
                  .join(" · ");
              const busy = () => store.resumingTaskId() === cp().taskId || store.isRunning();

              return (
                <View
                  testID={`task-checkpoint-${cp().taskId}`}
                  class="flex-col gap-1.5 px-4 py-2.5 border-b"
                  style={{
                    backgroundColor: colors.surface,
                    borderColor: accentColor(),
                  }}
                >
                  <View class="flex-row items-center justify-between gap-2">
                    <View class="flex-row items-center gap-2 flex-1">
                      <Text class="text-xs font-semibold" style={{ color: accentColor() }}>
                        {`[${badgeText()}]`}
                      </Text>
                      <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                        {cp().goal}
                      </Text>
                    </View>
                    <View class="flex-row items-center gap-1.5">
                      <If when={!isWaitingUpgrade()}>
                        <Button
                          testID={`task-checkpoint-resume-${cp().taskId}`}
                          variant="accent"
                          label={
                            store.resumingTaskId() === cp().taskId
                              ? "Resuming…"
                              : needsConfirm()
                                ? "已核对，新 Turn 续接"
                                : "开启新 Turn 续接"
                          }
                          disabled={busy()}
                          onPress={() => void store.resumeTaskCheckpoint(cp().taskId)}
                        />
                      </If>
                      <Button
                        testID={`task-checkpoint-dismiss-${cp().taskId}`}
                        variant="ghost"
                        label="忽略"
                        disabled={store.resumingTaskId() === cp().taskId}
                        onPress={() => void store.dismissTaskCheckpoint(cp().taskId)}
                      />
                    </View>
                  </View>
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    {audit().summary}
                  </Text>
                  <If when={audit().unresolvedSideEffects.length > 0}>
                    <Text class="text-xs" style={{ color: colors.blocked }}>
                      {`未证实副作用：${unresolvedSummary()}`}
                    </Text>
                  </If>
                </View>
              );
            }}
          </Each>
        </View>
      </If>

      <If
        when={store.hasMessages()}
        else={
          <View class="flex-1 flex-col items-center justify-center px-6 pb-10">
            <View class="flex-col items-center w-full gap-5" style={{ maxWidth: 720 }}>
              <View class="flex-row items-center gap-3">
                <Icon name="spark" size={26} color={colors.accent} />
                <Text class="text-2xl font-medium" style={{ color: colors.foreground }}>
                  {isStudio() ? "Start a Studio thread" : getGreeting()}
                </Text>
              </View>
              <Composer store={store} docked={false} studio={isStudio()} />
              {renderInlineEnvBar()}
            </View>
          </View>
        }
      >
        <View class="flex-1 flex-col items-center">
          <Scroll
            testID="conversation-messages"
            ref={store.attachThreadScroll}
            onScroll={store.handleThreadScroll}
            class="flex-1 w-full"
          >
            <View class="w-full flex-col items-center px-6 pt-4 pb-8">
              <View selectable class="flex-col w-full gap-4" style={{ maxWidth: 760 }}>
                <Each
                  of={groupMessagesIntoTurns(store.messages())}
                  key={(t) => `${store.conversationId()}:${t.id}`}
                >
                  {(turn) => (
                    <View class="w-full flex-col gap-4">
                      <If when={Boolean(turn().user)}>
                        <MessageRow
                          msg={() => turn().user!}
                          isRunning={store.isRunning}
                          activeTurnId={store.activeTurnId}
                          studio={isStudio()}
                          resolveChildSession={store.sessionById}
                          resolveSubagentRun={store.subagentRunById}
                          onOpenSubagent={(rid) => {
                            void store.openSubagentPane(rid);
                          }}
                          onApproveSubagent={(rid, reqId, allow) => {
                            void store.approveSubagent(rid, reqId, allow);
                          }}
                        />
                      </If>
                      <If when={turn().responses.length > 0}>
                        <View class="w-full flex-col gap-3">
                          <Each
                            of={turn().responses}
                            key={(m) => `${store.conversationId()}:${m.id}`}
                          >
                            {(msg) => (
                              <MessageRow
                                msg={msg}
                                isRunning={store.isRunning}
                                activeTurnId={store.activeTurnId}
                                isLatestActiveSegment={() => msg().id === activeSegmentId()}
                                turnElapsedMs={store.turnElapsedMs}
                                studio={isStudio()}
                                resolveChildSession={store.sessionById}
                                resolveSubagentRun={store.subagentRunById}
                                onOpenSubagent={(rid) => {
                                  void store.openSubagentPane(rid);
                                }}
                                onApproveSubagent={(rid, reqId, allow) => {
                                  void store.approveSubagent(rid, reqId, allow);
                                }}
                                onConfirmDecision={(text) => {
                                  void store.sendDirectMessage(text);
                                }}
                                onFillDecisionDraft={(text) => {
                                  store.setDraftText(text, true);
                                }}
                              />
                            )}
                          </Each>
                        </View>
                      </If>
                    </View>
                  )}
                </Each>

                <If when={showFallbackSpinner()}>
                  <View class="flex-row items-center gap-1.5 px-0 py-1">
                    <Spinner size={14} color={colors.accent} />
                    <Text class="text-sm" style={{ color: colors.accent }}>
                      Thinking…
                    </Text>
                    <If when={Boolean(liveElapsedText())}>
                      <Text class="text-xs" style={{ color: colors.accent }}>
                        {`· ${liveElapsedText()}`}
                      </Text>
                    </If>
                  </View>
                </If>

                <Each of={store.pendingPermissions()} key={(p) => p.request_id}>
                  {(perm) => (
                    <View
                      class="p-3.5 rounded-xl border gap-2.5"
                      style={{
                        backgroundColor: colors.popover,
                        borderColor: colors.accent,
                      }}
                    >
                      <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                        {`Permission required: ${perm().summary}`}
                      </Text>
                      <View class="flex-row gap-2">
                        <Button
                          variant="accent"
                          label="Allow"
                          onPress={() => void store.approve(perm().request_id, true)}
                        />
                        <Button
                          variant="surface"
                          label="Deny"
                          onPress={() => void store.approve(perm().request_id, false)}
                        />
                      </View>
                    </View>
                  )}
                </Each>
              </View>
            </View>
          </Scroll>

          <View class="w-full px-6 pt-1 pb-2.5 items-center">
            <View class="w-full" style={{ maxWidth: 760 }}>
              <Composer store={store} docked={true} studio={isStudio()} />
              {renderInlineEnvBar()}
            </View>
          </View>
        </View>
      </If>
    </View>
  );
}
