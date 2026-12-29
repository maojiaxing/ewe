import { Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import { theme, usePanelProps, useStorage, workspace } from "ewe";
import { Icon } from "ewe/ui";
import { Spinner } from "./activity";
import { Composer } from "./composer";
import { MessageColumn, MessageRow } from "./message-row";
import { createConversationStore, type ConversationStore } from "./store";
import { formatElapsedDuration, groupMessagesIntoTurns } from "./types";

function ProjectInstructions({ store }: { store: ConversationStore }) {
  const colors = theme();
  const editor = signal<{ sessionId: string; projectId: string | null } | null>(null);
  const draft = signal("");
  const saving = signal(false);
  const error = signal("");
  const project = () => store.projects().find((p) => p.id === store.selectedProjectId());
  const isOpen = () =>
    editor()?.sessionId === store.conversationId() &&
    editor()?.projectId === (project()?.id ?? null);

  const save = async () => {
    const target = editor();
    if (!isOpen() || !target?.projectId || saving()) return;
    saving.set(true);
    error.set("");
    try {
      await store.saveProjectInstructions(target.projectId, draft());
      if (editor() === target) editor.set(null);
    } catch {
      if (editor() === target) error.set("Couldn’t save instructions. Try again.");
    } finally {
      saving.set(false);
    }
  };

  return (
    <If
      when={isOpen()}
      else={
        <View class="w-full flex-row">
          <Button
            testID="conversation-project-instructions-open"
            class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => {
              draft.set(project()?.instructions ?? "");
              error.set("");
              editor.set({ sessionId: store.conversationId(), projectId: project()?.id ?? null });
            }}
          >
            <Icon name="fileText" size={15} color={colors.muted} />
            <Text class="text-sm" style={{ color: colors.muted }}>
              {project()?.instructions?.trim() ? "Edit instructions" : "Add instructions"}
            </Text>
          </Button>
        </View>
      }
    >
      <View
        testID="conversation-project-instructions-editor"
        class="w-full flex-col gap-2 rounded-xl border p-3"
        style={{ backgroundColor: colors.surface, borderColor: colors.border }}
      >
        <Text class="text-sm" style={{ color: colors.muted }}>
          {project() ? `Instructions for ${project()?.name}` : "Choose a project from the folder menu to add instructions."}
        </Text>
        <If when={Boolean(project())}>
          <Input
            testID="conversation-project-instructions-input"
            accessibilityLabel="Project instructions"
            multiline
            autoFocus
            value={draft()}
            disabled={saving()}
            placeholder="What should the agent know about this project?"
            class="w-full min-h-20 px-2.5 py-1.5 rounded-md border text-sm"
            style={{
              backgroundColor: colors.input,
              color: colors.foreground,
              borderColor: colors.border,
              placeholderColor: colors.dim,
            }}
            onChange={(e) => draft.set(e.value)}
          />
        </If>
        <If when={Boolean(error())}>
          <Text class="text-xs" style={{ color: colors.blocked }}>{error()}</Text>
        </If>
        <View class="flex-row items-center justify-end gap-2">
          <Button
            class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            disabled={saving()}
            onPress={() => editor.set(null)}
          >
            <Text class="text-xs font-medium" style={{ color: colors.muted }}>
              Cancel
            </Text>
          </Button>
          <If when={Boolean(project())}>
            <Button
              testID="conversation-project-instructions-save"
              class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
              style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
              hoverStyle={{ opacity: 0.9 }}
              disabled={saving()}
              onPress={() => void save()}
            >
              <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                {saving() ? "Saving…" : "Save instructions"}
              </Text>
            </Button>
          </If>
        </View>
      </View>
    </If>
  );
}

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

  const mode = () => workspace.mode();
  const isEweStudio = () => mode() === "ewe";
  const isStudio = () => mode() === "code" || mode() === "ewe";
  const composerVariant = (): "chat" | "code" | "ewe-console" =>
    mode() === "ewe" ? "ewe-console" : mode() === "code" ? "code" : "chat";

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
    <View testID="conversation" class="flex-1 flex-col" style={{ backgroundColor: colors.background }}>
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
              class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
              style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
              hoverStyle={{ opacity: 0.9 }}
              disabled={store.workerUpdating() || store.isRunning()}
              onPress={() => void store.updateWorker()}
            >
              <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                {store.workerUpdating() ? "Updating…" : "Update Worker"}
              </Text>
            </Button>
          </View>
          <If when={Boolean(store.workerUpdateError())}>
            <Text class="text-xs" style={{ color: colors.blocked }}>
              {store.workerUpdateError() || ""}
            </Text>
          </If>
        </View>
      </If>

      <If when={store.executionMode() === "lonewolf"}>
        {(() => {
          const lw = () => store.loneWolfState();
          const pol = () => store.loneWolfPolicy();
          const maxTokens = () => pol()?.maxContextTokens ?? 200_000;
          const maxTurns = () => pol()?.maxTurnsPerEpoch ?? 50;
          const usedTokens = () => {
            const sum =
              (store.inputTokens() ?? 0) +
              (store.cacheReadTokens() ?? 0) +
              (store.cacheWriteTokens() ?? 0);
            return Math.max(store.contextTokens() ?? 0, sum);
          };
          const steps = () => lw()?.stepsInEpoch ?? 0;
          const tokenK = () => `${Math.round(usedTokens() / 1000)}k`;
          const maxTokenK = () => `${Math.round(maxTokens() / 1000)}k`;
          const phase = () => lw()?.phase ?? "working";
          const phaseLabel = () => {
            switch (phase()) {
              case "handoff_requested":
                return "引导收尾中…";
              case "handoff_writing":
                return "正在编写 handoff.md…";
              case "rotating":
                return "正在清空上下文换底…";
              case "resuming":
                return "正在加载 handoff.md 续跑…";
              case "paused_for_user":
                return "已暂停待确认";
              default:
                return null;
            }
          };
          const metricColor = (cur: number, lim: number) =>
            cur >= lim
              ? colors.blocked
              : cur >= lim * 0.8
                ? colors.working
                : colors.muted;
          return (
            <View class="flex-col">
              <View
                testID="conversation-lonewolf-bar"
                class="flex-row items-center justify-between px-4 py-1.5 border-b gap-2"
                style={{ backgroundColor: colors.surface, borderColor: colors.border }}
              >
                <View class="flex-row items-center gap-2.5 flex-wrap">
                  <View class="flex-row items-center gap-1">
                    <Icon name="spark" size={12} color={colors.accent} />
                    <Text class="font-mono font-medium" style={{ fontSize: 11, color: colors.accent }}>
                      {`@lonewolf · Epoch #${lw()?.epoch ?? 1}`}
                    </Text>
                  </View>
                  <Text
                    testID="lonewolf-context-metric"
                    class="font-mono"
                    style={{ fontSize: 11, color: metricColor(usedTokens(), maxTokens()) }}
                  >
                    {`Context ${tokenK()}/${maxTokenK()}`}
                  </Text>
                  <Text
                    testID="lonewolf-turns-metric"
                    class="font-mono"
                    style={{ fontSize: 11, color: metricColor(steps(), maxTurns()) }}
                  >
                    {`Turns ${steps()}/${maxTurns()}`}
                  </Text>
                  <If when={Boolean(phaseLabel())}>
                    <Text class="font-mono" style={{ fontSize: 11, color: colors.working }}>
                      {phaseLabel() || ""}
                    </Text>
                  </If>
                </View>
                <View class="flex-row items-center gap-1.5">
                  <If when={Boolean(store.handoffError())}>
                    <Text class="text-xs" style={{ color: colors.blocked }}>
                      {store.handoffError() || ""}
                    </Text>
                  </If>
                  <Button
                    testID="lonewolf-rotate-btn"
                    class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    style={{
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    disabled={
                      store.handoffBusy() ||
                      phase() === "rotating" ||
                      phase() === "resuming" ||
                      phase() === "handoff_writing"
                    }
                    onPress={() => void store.rotateHandoff()}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      {store.handoffBusy() ? "交接中…" : "立即交接"}
                    </Text>
                  </Button>
                </View>
              </View>
              <If when={phase() === "paused_for_user"}>
                <View
                  testID="conversation-lonewolf-paused-banner"
                  class="flex-row items-center justify-between px-4 py-2 border-b gap-2"
                  style={{ backgroundColor: colors.surface, borderColor: colors.working }}
                >
                  <View class="flex-row items-center gap-2 flex-1">
                    <Icon name="alertTriangle" size={14} color={colors.working} />
                    <Text class="text-xs flex-1" style={{ color: colors.foreground }}>
                      {lw()?.pauseReason || "独狼交接已暂停，等待确认后继续下一周期。"}
                    </Text>
                  </View>
                  <Button
                    testID="lonewolf-resume-btn"
                    class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
                    style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                    hoverStyle={{ opacity: 0.9 }}
                    disabled={store.handoffBusy() || store.isRunning()}
                    onPress={() => void store.resumeHandoff()}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                      {store.handoffBusy() ? "恢复中…" : "继续下一周期"}
                    </Text>
                  </Button>
                </View>
              </If>
            </View>
          );
        })()}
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
            testID="conversation-try-again"
            class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
            style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
            hoverStyle={{ opacity: 0.9 }}
            disabled={store.isRunning()}
            onPress={() => {
              void store.sendDirectMessage("请检查上次中断前的状态并继续完成任务。");
            }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
              Try again
            </Text>
          </Button>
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
                          class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
                          style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                          hoverStyle={{ opacity: 0.9 }}
                          disabled={busy()}
                          onPress={() => void store.resumeTaskCheckpoint(cp().taskId)}
                        >
                          <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                            {store.resumingTaskId() === cp().taskId
                              ? "Resuming…"
                              : needsConfirm()
                                ? "已核对，新 Turn 续接"
                                : "开启新 Turn 续接"}
                          </Text>
                        </Button>
                      </If>
                      <Button
                        testID={`task-checkpoint-dismiss-${cp().taskId}`}
                        class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                        style={{ backgroundColor: "transparent", color: colors.muted }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        disabled={store.resumingTaskId() === cp().taskId}
                        onPress={() => void store.dismissTaskCheckpoint(cp().taskId)}
                      >
                        <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                          忽略
                        </Text>
                      </Button>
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
        when={store.hasMessages() || store.isRunning()}
        else={
          <Scroll class="flex-1 w-full" contentStyle={{ minHeight: "100%", justifyContent: "flex-end" }}>
            <View class="flex-col items-center px-5 pt-6 pb-10">
              <View
                testID="conversation-empty-state"
                class="flex-col items-center w-full"
                style={{ maxWidth: 658 }}
              >
                <Text
                  testID="conversation-empty-title"
                  class="mb-6 text-3xl"
                  style={{ color: colors.foreground, fontFamily: "Georgia, serif", textAlign: "center" }}
                >
                  {isEweStudio() ? "@ewe Studio" : "What’s up next?"}
                </Text>
                <Composer store={store} docked={false} variant={composerVariant()} />
                <If when={!isEweStudio()}>
                  <View class="w-full pt-7 px-1">
                    <ProjectInstructions store={store} />
                  </View>
                </If>
              </View>
            </View>
          </Scroll>
        }
      >
        <View class="flex-1 flex-col items-center">
          <Scroll
            testID="conversation-messages"
            ref={store.attachThreadScroll}
            onScroll={store.handleThreadScroll}
            class="flex-1 w-full"
          >
            <View class="w-full flex-col pt-4 pb-8">
              <View selectable class="flex-col w-full gap-4">
                <Each
                  of={groupMessagesIntoTurns(store.messages())}
                  key={(t) => `${store.conversationId()}:${t.id}`}
                >
                  {(turn) => (
                    <View class="w-full flex-col gap-4">
                      <If when={Boolean(turn().user)}>
                        <MessageRow
                          msg={() => turn().user!}
                          conversationId={store.conversationId}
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
                        <MessageColumn class="flex-col gap-3">
                          <Each
                            of={turn().responses}
                            key={(m) => `${store.conversationId()}:${m.id}`}
                          >
                            {(msg) => (
                              <MessageRow
                                msg={msg}
                                conversationId={store.conversationId}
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
                        </MessageColumn>
                      </If>
                    </View>
                  )}
                </Each>

                <If when={showFallbackSpinner()}>
                  <MessageColumn class="flex-row items-center gap-1.5 py-1">
                    <Spinner size={14} color={colors.accent} />
                    <Text class="text-sm" style={{ color: colors.accent }}>
                      Thinking…
                    </Text>
                    <If when={Boolean(liveElapsedText())}>
                      <Text class="text-xs" style={{ color: colors.accent }}>
                        {`· ${liveElapsedText()}`}
                      </Text>
                    </If>
                  </MessageColumn>
                </If>

                <Each of={store.pendingPermissions()} key={(p) => p.request_id}>
                  {(perm) => (
                    <MessageColumn>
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
                            class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
                            style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                            hoverStyle={{ opacity: 0.9 }}
                            onPress={() => void store.approve(perm().request_id, true)}
                          >
                            <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                              Allow
                            </Text>
                          </Button>
                          <Button
                            class="px-2.5 py-1.5 rounded-md border flex-row items-center justify-center gap-1.5"
                            style={{
                              backgroundColor: colors.surface,
                              borderColor: colors.border,
                              color: colors.foreground,
                            }}
                            hoverStyle={{ backgroundColor: colors.hover }}
                            onPress={() => void store.approve(perm().request_id, false)}
                          >
                            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                              Deny
                            </Text>
                          </Button>
                        </View>
                      </View>
                    </MessageColumn>
                  )}
                </Each>
              </View>
            </View>
          </Scroll>

          <View class="w-full px-6 pt-1 pb-2.5 items-center">
            <View class="w-full" style={{ maxWidth: 760 }}>
              <Composer store={store} docked={true} variant={composerVariant()} />
              <If when={mode() === "code"}>{renderInlineEnvBar()}</If>
            </View>
          </View>
        </View>
      </If>
    </View>
  );
}
