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

        <Text class="font-mono" style={{ fontSize: 11.5, color: colors.dim }}>
          {studioRoleCrumb()}
        </Text>

        <If when={store.isRunning()}>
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
          <If when={store.navigatorHidden() || store.hasMessages()}>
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
                  {isStudio ? "Start a conversation" : getGreeting()}
                </Text>
              </View>
              <Composer store={store} docked={isStudio} studio={isStudio} />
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
                <Composer store={store} docked={true} studio={isStudio} />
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
