import { host, mount, Scroll, Text } from "nsh";
import { theme } from "ewe";
import { Button, Icon, View } from "ewe/ui";
import { Spinner } from "./activity";
import { Composer } from "./composer";
import { Inspector } from "./inspector";
import { MessageRow } from "./message-row";
import { createConversationStore } from "./store";
import {
  formatElapsedDuration,
  getGreeting,
  groupMessagesIntoTurns,
} from "./types";

function formatCompactTokens(n: number): string {
  if (!n || n <= 0) return "0";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(Math.round(n));
}

function shortConversationNum(id: string): string {
  const m = id.match(/(\d+)$/);
  if (m) return `#${m[1]}`;
  const stripped = id.replace(/^session[-_]?/i, "");
  return `#${(stripped || id).slice(0, 10)}`;
}

function ConversationMod() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const isStudio = params.variant === "studio";
  const rightStackId =
    typeof params.rightStackId === "string" ? params.rightStackId : "toolbox";
  const store = createConversationStore({ studio: isStudio });

  store.refresh();

  const activeSegmentId = (): string | null => {
    if (!store.isRunning()) return null;
    const msgs = store.messages();
    const last = msgs[msgs.length - 1];
    const activeTurn = store.activeTurnId();
    if (
      last &&
      last.role === "assistant" &&
      (!activeTurn || last.turn_id === activeTurn)
    ) {
      return last.id;
    }
    return null;
  };

  /** Show a standalone fallback spinner only before the active assistant segment has thinking/steps/content. */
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

  const studioRoleCrumb = () => {
    const role = store.roleLabel();
    if (role) return `branch · ${role}`;
    const bot = store.selectedBotTag();
    const br = store.branch();
    if (bot) return `branch · @${bot}`;
    if (br && br !== "main") return `branch · ${br}`;
    return "branch · coordinator";
  };

  const isSubagentActive = () =>
    store.isRunning() ||
    store.turnState() === "waiting_permission" ||
    store.subagentBackground();

  const subagentStatusLabel = () => {
    if (store.turnState() === "waiting_permission") return "等待权限审批";
    if (store.subagentBackground()) return "后台运行中";
    if (store.isRunning()) return "运行中";
    if (store.turnState() === "completed") return "已完成";
    if (store.turnState() === "cancelled") return "已停止";
    if (store.turnState() === "failed") return "已失败";
    return "空闲";
  };

  const subagentStatusColor = () => {
    if (store.turnState() === "waiting_permission") return colors.ansi3;
    if (store.isRunning() || store.subagentBackground()) return colors.working;
    if (store.turnState() === "completed") return colors.done;
    if (store.turnState() === "failed") return colors.blocked;
    return colors.dim;
  };

  const cwdLooksLikeWorktree = () => {
    const cwd = store.subagentCwd() || "";
    return /worktree/i.test(cwd);
  };

  const renderSubagentContextBar = () => (
    <If
      when={Boolean(
        store.parentConversationId() &&
          (store.subagentDescription() ||
            store.subagentCwd() ||
            store.subagentError() ||
            store.subagentBackground()),
      )}
    >
      <View
        testID="conversation-subagent-context-bar"
        class="px-3.5 py-1.5 border-b flex-col gap-1"
        style={{
          backgroundColor: colors.surface,
          borderColor: store.subagentError() ? colors.blocked : colors.border,
        }}
      >
        <View class="flex-row items-center justify-between gap-2 flex-wrap">
          <If when={Boolean(store.subagentDescription())}>
            <Text
              class="text-xs"
              style={{ color: colors.muted, flexShrink: 1, numberOfLines: 2 }}
            >
              {store.subagentDescription() || ""}
            </Text>
          </If>
          <View class="flex-row items-center gap-2">
            <If when={Boolean(store.subagentCwd())}>
              <View class="flex-row items-center gap-1">
                <Icon
                  name={cwdLooksLikeWorktree() ? "gitBranch" : "folder"}
                  size={11}
                  color={cwdLooksLikeWorktree() ? colors.accent : colors.dim}
                />
                <Text
                  class="font-mono"
                  style={{ fontSize: 10.5, color: colors.dim, numberOfLines: 1 }}
                >
                  {cwdLooksLikeWorktree()
                    ? `worktree · ${store.subagentCwd()}`
                    : store.subagentCwd() || ""}
                </Text>
              </View>
            </If>
            <If when={store.subagentBackground()}>
              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.working }}>
                background
              </Text>
            </If>
          </View>
        </View>
        <If when={Boolean(store.subagentError())}>
          <Text class="text-xs" style={{ color: colors.blocked }}>
            {`错误：${store.subagentError()}`}
          </Text>
        </If>
      </View>
    </If>
  );

  const renderSubagentReadonlyBar = () => (
    <View
      testID="conversation-subagent-readonly-bar"
      class="w-full px-3.5 py-2.5 rounded-xl border flex-col gap-1.5"
      style={{
        backgroundColor: colors.surface,
        borderColor: colors.border,
      }}
    >
      <View class="flex-row items-center justify-between gap-2 flex-wrap">
        <View class="flex-row items-center gap-2" style={{ minWidth: 0 }}>
          <View
            class="rounded-full"
            style={{ width: 6, height: 6, backgroundColor: subagentStatusColor() }}
          />
          <Text class="text-xs" style={{ color: colors.muted }}>
            由父会话托管（只读观测）
          </Text>
          <Text class="font-mono" style={{ fontSize: 11, color: subagentStatusColor() }}>
            {`· ${subagentStatusLabel()}`}
          </Text>
        </View>

        <View class="flex-row items-center gap-2">
          <If when={isSubagentActive() && store.canCancel()}>
            <Button
              variant="surface"
              testID="conversation-subagent-stop"
              class="h-7 px-2.5 rounded-md flex-row items-center gap-1.5"
              onPress={() => {
                void store.cancelTurn();
              }}
            >
              <Icon name="stop" size={11} color={colors.blocked} />
              <Text class="text-xs font-medium" style={{ color: colors.blocked }}>
                停止此子代理
              </Text>
            </Button>
          </If>
          <If when={Boolean(store.parentConversationId())}>
            <Button
              variant="ghost"
              testID="conversation-subagent-back-parent"
              class="h-7 px-2.5 rounded-md flex-row items-center gap-1"
              onPress={() => {
                const pid = store.parentConversationId();
                if (pid) void store.openConversation(pid);
              }}
            >
              <Icon name="back" size={12} color={colors.foreground} />
              <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                返回父会话
              </Text>
            </Button>
          </If>
        </View>
      </View>
      <If when={Boolean(store.cancelNotice())}>
        <Text class="text-xs" style={{ color: colors.working }}>
          {store.cancelNotice() || ""}
        </Text>
      </If>
    </View>
  );

  const studioMetrics = () => {
    const tokens = store.contextTokens();
    const input = store.inputTokens();
    const output = store.outputTokens();
    const cacheRead = store.cacheReadTokens();
    const cacheWrite = store.cacheWriteTokens();
    const windowSize = store.contextWindow() || 200_000;
    const pct = Math.min(100, (tokens / windowSize) * 100);
    const hasDetailedUsage = input > 0 || output > 0 || cacheRead > 0 || cacheWrite > 0;
    const cacheDenom = input + cacheRead + cacheWrite;
    const cacheHitPct = cacheDenom > 0 ? ((cacheRead / cacheDenom) * 100).toFixed(1) : null;
    const usageParts: string[] = [];
    if (input > 0) usageParts.push(`↑${formatCompactTokens(input)}`);
    if (output > 0) usageParts.push(`↓${formatCompactTokens(output)}`);
    if (cacheRead > 0) usageParts.push(`R${formatCompactTokens(cacheRead)}`);
    if (cacheWrite > 0) usageParts.push(`W${formatCompactTokens(cacheWrite)}`);
    if (cacheHitPct && cacheRead > 0) usageParts.push(`CH${cacheHitPct}%`);
    return {
      tokens,
      usageText: hasDetailedUsage
        ? usageParts.join(" ")
        : `~${formatCompactTokens(tokens)} tok · ${store.messageCount()} msgs`,
      windowLabel: formatCompactTokens(windowSize),
      pct,
      pctText: `${pct.toFixed(1)}%`,
      added: store.diffAdded(),
      removed: store.diffRemoved(),
    };
  };

  const renderStudioHeader = () => (
    <View
      testID="conversation-studio-header"
      class="h-10 flex-row items-center justify-between px-2.5 border-b gap-2"
      style={{
        backgroundColor: colors.background,
        borderColor: colors.border,
      }}
    >
      <View class="flex-1 flex-row items-center gap-2" style={{ minWidth: 0 }}>
        <Button
          variant="icon"
          testID="conversation-toggle-navigator"
          class="w-7 h-7 rounded-md flex-row items-center justify-center"
          onPress={() =>
            host.call("v1.command.run", {
              name: "layout.toggle",
              args: { id: "navigator" },
            })
          }
        >
          <Icon
            name="sidebar"
            size={15}
            color={store.navigatorHidden() ? colors.muted : colors.foreground}
          />
        </Button>

        <If
          when={Boolean(store.parentConversationId())}
          else={
            <Text class="font-mono" style={{ fontSize: 11.5, color: colors.dim }}>
              {studioRoleCrumb()}
            </Text>
          }
        >
          <View
            testID="conversation-parent-breadcrumb"
            class="flex-row items-center gap-1"
            style={{ minWidth: 0 }}
          >
            <Button
              variant="ghost"
              testID="conversation-header-back-parent"
              class="h-6 px-1.5 rounded flex-row items-center gap-1"
              onPress={() => {
                const pid = store.parentConversationId();
                if (pid) void store.openConversation(pid);
              }}
            >
              <Icon name="back" size={12} color={colors.accent} />
              <Text class="font-mono" style={{ fontSize: 11, color: colors.accent }}>
                返回父会话
              </Text>
            </Button>
            <Each of={store.parentChain()} key={(anc) => anc.id}>
              {(anc) => (
                <View class="flex-row items-center gap-1">
                  <Button
                    variant="ghost"
                    class="h-6 px-1 rounded"
                    onPress={() => {
                      void store.openConversation(anc().id);
                    }}
                  >
                    <Text
                      class="font-mono"
                      style={{ fontSize: 11, color: colors.dim, numberOfLines: 1 }}
                    >
                      {anc().title}
                    </Text>
                  </Button>
                  <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                    ›
                  </Text>
                </View>
              )}
            </Each>
          </View>
        </If>

        <If when={store.isRunning() || store.subagentBackground()}>
          <View
            class="rounded-full"
            style={{ width: 6, height: 6, backgroundColor: colors.working }}
          />
        </If>

        <Text
          class="text-xs font-medium"
          style={{
            color: colors.foreground,
            numberOfLines: 1,
            flexShrink: 1,
          }}
        >
          {store.title() || "Untitled conversation"}
        </Text>

        <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
          {shortConversationNum(store.conversationId())}
        </Text>
      </View>

      <Button
        variant="icon"
        testID="conversation-toggle-toolbox"
        class="w-7 h-7 rounded-md flex-row items-center justify-center"
        onPress={() =>
          host.call("v1.command.run", {
            name: "layout.toggle",
            args: { id: rightStackId },
          })
        }
      >
        <Icon
          name="panelRight"
          size={15}
          color={store.toolboxHidden() ? colors.muted : colors.foreground}
        />
      </Button>
    </View>
  );

  const renderStudioMicroBar = () => {
    const m = () => studioMetrics();
    const fillColor = () =>
      m().pct > 85
        ? colors.blocked
        : m().pct > 65
          ? colors.working
          : colors.dim;
    return (
      <View
        testID="conversation-studio-microbar"
        class="w-full h-5 flex-row items-center justify-between pt-1.5 px-1"
      >
        <View class="flex-row items-center gap-2.5">
          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
            {shortConversationNum(store.conversationId())}
          </Text>
          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
            {m().usageText}
          </Text>
          <If when={m().added > 0 || m().removed > 0}>
            <View class="flex-row items-center gap-1">
              <If when={m().added > 0}>
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.done }}>
                  {`+${m().added}`}
                </Text>
              </If>
              <If when={m().removed > 0}>
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.blocked }}>
                  {`-${m().removed}`}
                </Text>
              </If>
            </View>
          </If>
        </View>

        <View class="flex-row items-center gap-2">
          <View
            class="rounded-full overflow-hidden"
            style={{
              width: 64,
              height: 3,
              backgroundColor: colors.raised,
            }}
          >
            <View
              class="rounded-full"
              style={{
                height: 3,
                width: `${Math.max(3, Math.round(m().pct))}%`,
                backgroundColor: fillColor(),
              }}
            />
          </View>
          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
            {`${m().pctText}/${m().windowLabel}`}
          </Text>
        </View>
      </View>
    );
  };

  return (
    <View class="flex-1 flex-col" tone="background">
      <If
        when={isStudio}
        else={
          <If when={store.navigatorHidden() || store.hasMessages() || Boolean(store.parentConversationId())}>
            <View
              class="h-11 flex-row items-center justify-between px-4 border-b"
              style={{ borderColor: colors.border }}
            >
              <View class="flex-row items-center gap-2">
                <If when={store.navigatorHidden()}>
                  <Button
                    variant="icon"
                    onPress={() =>
                      host.call("v1.command.run", {
                        name: "layout.toggle",
                        args: { id: "navigator" },
                      })
                    }
                  >
                    <Icon name="sidebar" size={16} color={colors.muted} />
                  </Button>
                </If>
                <If when={Boolean(store.parentConversationId())}>
                  <Button
                    variant="ghost"
                    class="h-7 px-1.5 rounded flex-row items-center gap-1"
                    onPress={() => {
                      const pid = store.parentConversationId();
                      if (pid) void store.openConversation(pid);
                    }}
                  >
                    <Icon name="back" size={13} color={colors.accent} />
                    <Text class="text-xs" style={{ color: colors.accent }}>
                      返回父会话
                    </Text>
                  </Button>
                </If>
                <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                  {store.title()}
                </Text>
              </View>
              <If when={store.hasMessages()}>
                <View class="flex-row items-center gap-1">
                  <Button
                    variant="icon"
                    selected={store.inspectorOpen()}
                    style={{
                      backgroundColor: store.inspectorOpen() ? colors.hover : "transparent",
                    }}
                    onPress={() => store.inspectorOpen.update((v) => !v)}
                  >
                    <Icon
                      name="list"
                      size={16}
                      color={store.inspectorOpen() ? colors.foreground : colors.muted}
                    />
                  </Button>
                  <If when={store.toolboxHidden()}>
                    <Button
                      variant="icon"
                      testID="conversation-open-toolbox"
                      onPress={() =>
                        host.call("v1.command.run", {
                          name: "layout.toggle",
                          args: { id: "toolbox" },
                        })
                      }
                    >
                      <Icon name="panelRight" size={16} color={colors.muted} />
                    </Button>
                  </If>
                </View>
              </If>
            </View>
          </If>
        }
      >
        {renderStudioHeader()}
      </If>

      {renderSubagentContextBar()}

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
              onPress={() => store.updateWorker()}
            />
          </View>
          <If when={Boolean(store.workerUpdateError())}>
            <Text class="text-xs" style={{ color: colors.blocked }}>
              {store.workerUpdateError() || ""}
            </Text>
          </If>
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
                          onPress={() => store.resumeTaskCheckpoint(cp().taskId)}
                        />
                      </If>
                      <Button
                        testID={`task-checkpoint-dismiss-${cp().taskId}`}
                        variant="ghost"
                        label="忽略"
                        disabled={store.resumingTaskId() === cp().taskId}
                        onPress={() => store.dismissTaskCheckpoint(cp().taskId)}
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
            <View
              class="flex-col items-center w-full gap-5"
              style={{ maxWidth: isStudio ? 736 : 680 }}
            >
              <View class="flex-row items-center gap-3">
                <Icon name="spark" size={isStudio ? 24 : 30} color={colors.accent} />
                <Text
                  class={isStudio ? "text-xl font-medium" : "text-3xl"}
                  style={{ color: colors.foreground }}
                >
                  {store.isEmbeddedReadOnly()
                    ? store.title() || "Subagent session"
                    : isStudio
                      ? "Start a conversation"
                      : getGreeting()}
                </Text>
              </View>
              <If
                when={store.isEmbeddedReadOnly()}
                else={<Composer store={store} docked={isStudio} studio={isStudio} />}
              >
                {renderSubagentReadonlyBar()}
              </If>
              <If when={isStudio}>{renderStudioMicroBar()}</If>
            </View>
          </View>
        }
      >
        <View class="flex-1 flex-row">
          <View class="flex-1 flex-col items-center">
            <Scroll
              ref={store.attachThreadScroll}
              onScroll={store.handleThreadScroll}
              class="flex-1 w-full"
            >
              <View class="w-full flex-col items-center px-6 pt-4 pb-8">
                <View
                  selectable
                  class="flex-col w-full gap-4"
                  style={{ maxWidth: isStudio ? 736 : 760 }}
                >
                  <If when={isStudio}>
                    <View class="w-full flex-row items-center justify-center py-1">
                      <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                        {`> system context · ${store.branch() || "main"} · ${store.messageCount()} msgs`}
                      </Text>
                    </View>
                  </If>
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
                            studio={isStudio}
                            resolveChildSession={store.sessionById}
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
                                  studio={isStudio}
                                  resolveChildSession={store.sessionById}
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
                          · {liveElapsedText()}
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
                          Permission required: {perm().summary}
                        </Text>
                        <View class="flex-row gap-2">
                          <Button
                            variant="accent"
                            label="Allow"
                            onPress={() => store.approve(perm().request_id, true)}
                          />
                          <Button
                            variant="surface"
                            label="Deny"
                            onPress={() => store.approve(perm().request_id, false)}
                          />
                        </View>
                      </View>
                    )}
                  </Each>
                </View>
              </View>
            </Scroll>

            <View class="w-full px-6 pt-1 pb-2.5 items-center">
              <View class="w-full" style={{ maxWidth: isStudio ? 736 : 760 }}>
                <If
                  when={store.isEmbeddedReadOnly()}
                  else={<Composer store={store} docked={true} studio={isStudio} />}
                >
                  {renderSubagentReadonlyBar()}
                </If>
                <If when={isStudio}>{renderStudioMicroBar()}</If>
              </View>
            </View>
          </View>

          <If when={!isStudio && store.inspectorOpen()}>
            <Inspector store={store} />
          </If>
        </View>
      </If>
    </View>
  );
}

mount(ConversationMod);
