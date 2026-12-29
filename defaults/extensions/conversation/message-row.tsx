import { signal, Text, View } from "nsh";
import { Button, TextView } from "nsh/base";
import { theme, themeMeta, workspace, type SubagentRunSummary } from "ewe";
import { agent } from "ewe/agent";
import { Icon } from "ewe/ui";
import { isImageAttachment, MessageAttachment } from "./message-attachment";
import { Spinner } from "./activity";
import {
  DecisionCard,
  PreviewLinkBanner,
  parseAssistantContent,
} from "./decision-card";
import {
  describeRunningSteps,
  formatElapsedDuration,
  formatThinkingDuration,
  getToolStepInputText,
  getToolStepTitle,
  summarizeToolSteps,
  withAlpha,
  type ChatMessage,
  type Conversation,
} from "./types";

export interface MessageRowProps {
  msg: () => ChatMessage;
  conversationId: () => string;
  isRunning: () => boolean;
  activeTurnId: () => string | null;
  isLatestActiveSegment?: () => boolean;
  turnElapsedMs?: () => number;
  studio?: boolean;
  resolveChildSession?: (id: string) => Conversation | undefined;
  resolveSubagentRun?: (runId: string) => SubagentRunSummary | undefined;
  onOpenSubagent?: (runId: string) => void;
  onApproveSubagent?: (runId: string, requestId: string, allow: boolean) => void;
  onConfirmDecision?: (text: string) => void;
  onFillDecisionDraft?: (text: string) => void;
}

// Keep the turn and its sticky backdrop full-width; only constrain the foreground.
export function MessageColumn(props: { class?: string; children?: any }) {
  return (
    <View class="w-full items-center px-6">
      <View class={`w-full ${props.class ?? ""}`} style={{ maxWidth: 760 }}>
        {props.children}
      </View>
    </View>
  );
}

function StickyUserMessage(props: { children?: any }) {
  return (
    <View
      class="w-full py-2"
      style={{
        position: "sticky",
        top: 0,
        zIndex: 20,
      }}
    >
      <View
        class="absolute inset-0"
        style={{
          pointerEvents: "none",
          backdropFilter: "blur(16px)",
          maskImage:
            "linear-gradient(to top, transparent 1px, rgba(0, 0, 0, 0.15) 4px, rgba(0, 0, 0, 0.9) 13px, black 20px)",
        }}
      />
      <MessageColumn class="flex-row justify-end">{props.children}</MessageColumn>
    </View>
  );
}

export function MessageRow(props: MessageRowProps) {
  const colors = theme();

  if (props.msg().role === "user") {
    // describe_attachments supplies this model prompt when the user sends no text.
    const isImagePlaceholder = () =>
      props.msg().content === "（随消息附带了文件附件，见下方附件列表）" &&
      props.msg().attachments?.some(isImageAttachment);
    return (
      <StickyUserMessage>
        <View
          class="rounded-2xl flex-col gap-1"
          style={{
            maxWidth: 560,
            flexShrink: 1,
            paddingHorizontal: 17,
            paddingVertical: 11,
          }}
        >
          <If when={Boolean(props.msg().session_message)}>
            <View testID="message-session-meta" class="flex-row items-center gap-1.5">
              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.accent }}>
                {props.msg().session_message?.direction === "outgoing"
                  ? `→ Sent to ${props.msg().session_message?.peer_title || "subagent"}`
                  : `← From ${props.msg().session_message?.peer_title || "parent"}`}
              </Text>
              <If when={Boolean(props.msg().session_message?.peer_conversation_id)}>
                <Button
                  class="h-4 px-1 rounded"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => {
                    const pid = props.msg().session_message?.peer_conversation_id;
                    if (pid) void agent.setActive({ conversationId: pid });
                  }}
                >
                  <Icon name="externalLink" size={10} color={colors.accent} />
                </Button>
              </If>
            </View>
          </If>
          <If when={Boolean(props.msg().bot_tag)}>
            <View testID="message-bot-tag" class="flex-row items-center">
              <Text class="text-xs font-medium" style={{ color: colors.accent }}>
                {`@${props.msg().bot_tag}`}
              </Text>
            </View>
          </If>
          <If
            when={
              (props.msg().invoked_skills ?? []).length > 0 ||
              Boolean(props.msg().invoked_command)
            }
          >
            <View
              testID="message-invoked-commands"
              class="flex-row flex-wrap items-center gap-1.5"
            >
              <If when={Boolean(props.msg().invoked_command)}>
                <View
                  testID="message-invoked-command"
                  class="flex-row items-center gap-1 rounded-md border px-1.5 py-0.5"
                  style={{
                    backgroundColor: withAlpha(colors.accent, 0.1),
                    borderColor: withAlpha(colors.accent, 0.35),
                  }}
                >
                  <Icon name="terminal" size={11} color={colors.accent} />
                  <Text class="font-mono" style={{ fontSize: 11, color: colors.accent }}>
                    {`/${props.msg().invoked_command?.name || ""}`}
                  </Text>
                </View>
              </If>
              <Each of={props.msg().invoked_skills ?? []} key={(sk) => sk.name}>
                {(sk) => (
                  <View
                    testID={`message-invoked-skill-${sk().name}`}
                    class="flex-row items-center gap-1 rounded-md border px-1.5 py-0.5"
                    style={{
                      backgroundColor: withAlpha(colors.accent, 0.12),
                      borderColor: withAlpha(colors.accent, 0.35),
                    }}
                  >
                    <Icon name="spark" size={11} color={colors.accent} />
                    <Text class="font-mono" style={{ fontSize: 11, color: colors.accent }}>
                      {`/${sk().name}`}
                    </Text>
                  </View>
                )}
              </Each>
            </View>
          </If>
          <If when={(props.msg().attachments ?? []).length > 0}>
            <View
              testID={`message-attachments-${props.msg().id}`}
              class="flex-row flex-wrap justify-end items-end gap-1.5"
            >
              <Each of={props.msg().attachments ?? []} key={(a, i) => `${i}:${a.path}`}>
                {(att, idx) => (
                  <MessageAttachment
                    conversationId={props.conversationId()}
                    messageId={props.msg().id}
                    index={idx()}
                    attachment={att()}
                  />
                )}
              </Each>
            </View>
          </If>
          <If when={props.msg().content.length > 0 && !isImagePlaceholder()}>
            <Text
              class="text-sm"
              style={{ color: colors.foreground, lineHeight: 22, userSelect: "text" }}
            >
              {props.msg().content}
            </Text>
          </If>
        </View>
      </StickyUserMessage>
    );
  }

  if (props.msg().role === "system") {
    const hrec = () => props.msg().handoff_record;
    if (hrec()) {
      const expanded = signal(false);
      const loading = signal(false);
      const docContent = signal<string | null>(null);
      const docError = signal<string | null>(null);
      const toggleDoc = async () => {
        if (expanded()) {
          expanded.set(false);
          return;
        }
        expanded.set(true);
        if (docContent() !== null || loading()) return;
        loading.set(true);
        docError.set(null);
        try {
          const rec = hrec();
          const res = await agent.handoffRead({
            conversationId: props.conversationId() || agent.activeConversationId(),
            epoch: rec?.epoch,
          });
          docContent.set(res.content);
        } catch (err: any) {
          docError.set(String(err?.message || err || "读取 handoff.md 失败"));
        } finally {
          loading.set(false);
        }
      };
      const triggerText = () => {
        switch (hrec()?.trigger) {
          case "context_limit":
            return "200k Context";
          case "turn_limit":
            return "50 Turns";
          default:
            return "Manual";
        }
      };
      const statusText = () => {
        switch (hrec()?.status) {
          case "in_progress":
            return "Auto-resumed";
          case "waiting_user":
            return "Waiting user";
          case "completed":
            return "Completed";
          default:
            return "";
        }
      };
      const isFallback = () => Boolean(hrec()?.fallbackGenerated);
      const accentColor = () => (isFallback() ? colors.working : colors.accent);
      return (
        <View class="w-full flex-col py-1">
          <View
            testID={`message-handoff-card-${hrec()?.epoch ?? 1}`}
            class="w-full px-3 py-2.5 rounded-lg border flex-col gap-1.5"
            style={{
              backgroundColor: colors.surface,
              borderColor: isFallback() ? colors.working : colors.border,
            }}
          >
            <View class="flex-row items-center justify-between gap-2 flex-wrap">
              <View class="flex-row items-center gap-2 flex-wrap">
                <Icon
                  name={isFallback() ? "alertTriangle" : "spark"}
                  size={12}
                  color={accentColor()}
                />
                <Text class="font-mono font-medium" style={{ fontSize: 11.5, color: accentColor() }}>
                  {`Context Handoff · Epoch #${hrec()?.epoch ?? 1} → #${(hrec()?.epoch ?? 1) + 1}`}
                </Text>
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                  {`${triggerText()} · ${statusText()}`}
                </Text>
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                  {`${Math.round((hrec()?.contextTokensAtHandoff ?? 0) / 1000)}k tok · ${hrec()?.stepsAtHandoff ?? 0} turns`}
                </Text>
              </View>
              <Button
                testID={`message-handoff-toggle-${hrec()?.epoch ?? 1}`}
                class="h-5 px-1.5 rounded flex-row items-center gap-1"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => void toggleDoc()}
              >
                <Icon name="fileText" size={10} color={colors.accent} />
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.accent }}>
                  {expanded() ? "收起 handoff.md" : "查看 handoff.md"}
                </Text>
              </Button>
            </View>
            <If when={Boolean(hrec()?.summary)}>
              <Text class="text-xs" style={{ color: colors.foreground, lineHeight: 18 }}>
                {hrec()?.summary || ""}
              </Text>
            </If>
            <If when={expanded()}>
              <View
                testID={`message-handoff-body-${hrec()?.epoch ?? 1}`}
                class="w-full p-2.5 rounded-md border flex-col gap-1"
                style={{ backgroundColor: colors.canvas, borderColor: colors.border }}
              >
                <If when={loading()}>
                  <Text class="text-xs" style={{ color: colors.dim }}>
                    正在读取 handoff.md…
                  </Text>
                </If>
                <If when={Boolean(docError())}>
                  <Text class="text-xs" style={{ color: colors.blocked }}>
                    {docError() || ""}
                  </Text>
                </If>
                <If when={docContent() !== null}>
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 11,
                      color: colors.foreground,
                      lineHeight: 17,
                      userSelect: "text",
                    }}
                  >
                    {docContent() || ""}
                  </Text>
                </If>
              </View>
            </If>
          </View>
        </View>
      );
    }

    const sm = () => props.msg().session_message;
    if (sm()) {
      const isOut = () => sm()?.direction === "outgoing";
      const peerLabel = () =>
        sm()?.peer_title || (isOut() ? "parent" : "subagent");
      const peerConvId = () => sm()?.peer_conversation_id || null;
      return (
        <View class="w-full flex-row justify-start">
          <View
            testID="message-session-card"
            class="w-full px-3 py-2 rounded-lg border flex-col gap-1"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
            }}
          >
            <View class="flex-row items-center justify-between gap-2">
              <View class="flex-row items-center gap-1.5">
                <Icon
                  name={isOut() ? "forward" : "back"}
                  size={11}
                  color={colors.accent}
                />
                <Text class="font-mono" style={{ fontSize: 11, color: colors.accent }}>
                  {isOut()
                    ? `Sent to ${peerLabel()}`
                    : `Received from ${peerLabel()}`}
                </Text>
              </View>
              <If when={Boolean(peerConvId())}>
                <Button
                  class="h-5 px-1.5 rounded flex-row items-center gap-1"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => {
                    const pid = peerConvId();
                    if (pid) void agent.setActive({ conversationId: pid });
                  }}
                >
                  <Text class="font-mono" style={{ fontSize: 10.5, color: colors.accent }}>
                    查看对话
                  </Text>
                  <Icon name="externalLink" size={10} color={colors.accent} />
                </Button>
              </If>
            </View>
            <If when={Boolean(props.msg().content?.trim())}>
              <Text
                class="text-xs"
                style={{ color: colors.foreground, lineHeight: 18, userSelect: "text" }}
              >
                {props.msg().content}
              </Text>
            </If>
          </View>
        </View>
      );
    }

    const level = () => props.msg().level ?? "info";
    const iconName = () =>
      level() === "error"
        ? "alertCircle"
        : level() === "warning"
          ? "alertTriangle"
          : "info";
    const toneColor = () =>
      level() === "error"
        ? colors.blocked
        : level() === "warning"
          ? colors.working
          : colors.dim;
    const borderColor = () =>
      level() === "error"
        ? colors.blocked
        : level() === "warning"
          ? colors.working
          : colors.border;
    const textColor = () =>
      level() === "error"
        ? colors.blocked
        : level() === "warning"
          ? colors.foreground
          : colors.muted;

    return (
      <View class="w-full flex-row justify-center">
        <View
          class="px-3 py-1.5 rounded-xl border flex-row items-start gap-2"
          style={{
            maxWidth: 560,
            backgroundColor: colors.surface,
            borderColor: borderColor(),
          }}
        >
          <View style={{ paddingTop: 2 }}>
            <Icon name={iconName()} size={13} color={toneColor()} />
          </View>
          <Text
            class="text-xs"
            style={{ color: textColor(), lineHeight: 18, userSelect: "text", flexShrink: 1 }}
          >
            {props.msg().content}
          </Text>
        </View>
      </View>
    );
  }

  const processOverride = signal<boolean | null>(null);
  const thinkingOverride = signal<boolean | null>(null);
  const expandedSteps = signal<Record<number, boolean | undefined>>({});

  const toggleStep = (idx: number, currentExpanded: boolean) => {
    expandedSteps.update((prev) => ({ ...prev, [idx]: !currentExpanded }));
  };

  const hasThinking = () => {
    const t = props.msg().thinking;
    return Boolean(t && t.trim().length > 0);
  };
  const hasSteps = () => (props.msg().steps?.length ?? 0) > 0;
  const hasContent = () => Boolean(props.msg().content);

  const hasRunningStep = () =>
    (props.msg().steps || []).some((s) => (s.status || "done").toLowerCase() === "running");

  const isActiveProcess = () => {
    if (!props.isRunning()) return false;
    const m = props.msg();
    const latest = props.isLatestActiveSegment
      ? props.isLatestActiveSegment()
      : Boolean(m.turn_id) && m.turn_id === props.activeTurnId();
    if (!latest) return false;
    return hasRunningStep() || !hasContent();
  };

  const processOpen = () => {
    const manual = processOverride();
    return manual !== null ? manual : false;
  };

  const thinkingOpen = () => {
    const manual = thinkingOverride();
    return manual !== null ? manual : true;
  };

  const processHeading = () => {
    if (isActiveProcess()) {
      const runningDesc = describeRunningSteps(props.msg().steps || []);
      return runningDesc ?? "Thinking…";
    }
    const parts: string[] = [];
    if (hasThinking()) {
      const durationLabel = formatThinkingDuration(props.msg().thinking_duration_ms);
      parts.push(durationLabel ? `Thought for ${durationLabel}` : "Thought process");
    }
    if (hasSteps()) {
      const summary = summarizeToolSteps(props.msg().steps || []);
      if (summary) {
        parts.push(
          parts.length > 0 ? summary.charAt(0).toLowerCase() + summary.slice(1) : summary,
        );
      }
    }
    return parts.join(", ");
  };

  const liveElapsedText = () =>
    isActiveProcess() ? formatElapsedDuration(props.turnElapsedMs?.()) : "";

  const thinkingCardHeading = () => {
    if (isActiveProcess() && !hasSteps()) return "Thinking";
    const durationLabel = formatThinkingDuration(props.msg().thinking_duration_ms);
    return durationLabel ? `Thought for ${durationLabel}` : "Thought process";
  };

  const markdownStyles = () => ({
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
  });

  const thinkingMarkdownStyles = () => ({
    root: { color: colors.muted, fontSize: 13.5, lineHeight: 22 },
    paragraph: { color: colors.muted },
    heading1: { color: colors.foreground, fontSize: 17, fontWeight: "600" },
    heading2: { color: colors.foreground, fontSize: 15.5, fontWeight: "600" },
    heading3: { color: colors.foreground, fontSize: 14.5, fontWeight: "600" },
    strong: { color: colors.foreground, fontWeight: "600" },
    blockquote: { borderColor: colors.border, color: colors.dim },
    listMarker: { color: colors.dim },
    link: { color: colors.accent },
    code: {
      backgroundColor: colors.raised,
      color: colors.muted,
      borderRadius: 4,
      paddingHorizontal: 4,
      fontSize: 12.5,
    },
    codeBlock: {
      backgroundColor: colors.surface,
      borderColor: colors.border,
      borderWidth: 1,
      borderRadius: 8,
      padding: 10,
    },
    codeBlockCode: {
      color: colors.muted,
      fontSize: 12.5,
      lineHeight: 20,
    },
  });

  const parsedContent = () => parseAssistantContent(props.msg().content || "");
  const isStudio = () => Boolean(props.studio);
  const isFinalAnswerCard = () =>
    isStudio() &&
    !isActiveProcess() &&
    hasSteps() &&
    Boolean(parsedContent().markdown.trim());

  const renderStudioToolCards = () => (
    <View class="w-full flex-col gap-2">
      <If when={hasThinking()}>
        <View
          class="w-full rounded-lg border flex-col overflow-hidden"
          style={{
            backgroundColor: colors.surface,
            borderColor: colors.border,
          }}
        >
          <Button
            class="w-full px-3 py-1.5 flex-row items-center justify-between gap-2"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => thinkingOverride.set(!thinkingOpen())}
          >
            <View class="flex-row items-center gap-1.5">
              <If when={isActiveProcess() && !hasSteps()}>
                <Spinner size={12} color={colors.working} />
              </If>
              <Text class="font-mono" style={{ fontSize: 11.5, color: colors.dim }}>
                {thinkingCardHeading()}
              </Text>
            </View>
            <Icon
              name={thinkingOpen() ? "chevronDown" : "chevronRight"}
              size={12}
              color={colors.dim}
            />
          </Button>
          <If when={thinkingOpen()}>
            <View
              class="w-full px-3 py-2 border-t"
              style={{ borderColor: colors.border }}
            >
              <TextView
                markdown={props.msg().thinking || ""}
                selectable
                styles={thinkingMarkdownStyles()}
              />
            </View>
          </If>
        </View>
      </If>

      <Each of={props.msg().steps || []} key="index">
        {(step, idx) => {
          const outText = () => {
            const st = step();
            return [st.output, st.detail]
              .filter((v): v is string => Boolean(v && v.trim()))
              .join("\n");
          };
          const inputText = () => getToolStepInputText(step());
          const hasPanel = () => Boolean(step().command?.trim() || outText());
          const status = () => (step().status || "done").toLowerCase();
          const isRunningStep = () => status() === "running";
          const isIdleStep = () => status() === "idle";
          const isCancelled = () =>
            status() === "cancelled" || status() === "canceled" || status() === "aborted";
          const isFailed = () =>
            status() === "failed" || status() === "error" || status() === "blocked";
          const stepExpanded = () => {
            if (!hasPanel()) return false;
            const manual = expandedSteps()[idx()];
            return manual !== undefined ? manual : isRunningStep();
          };
          const isCmd = () => (step().kind || "command").toLowerCase() === "command";
          const primaryLine = () => {
            if (isCmd() && step().command?.trim()) {
              return step().command!.trim().split("\n")[0];
            }
            const title = getToolStepTitle(step());
            const target = step().target;
            if (target && !title.includes(target)) return `${title} ${target}`;
            return title;
          };
          const durationMs = () => (step() as any).duration_ms as number | undefined;
          const rightMeta = () => {
            const parts: string[] = [];
            if (step().target && isCmd()) parts.push(step().target!);
            if (step().meta) parts.push(step().meta!);
            if (typeof durationMs() === "number" && durationMs()! > 0) {
              const ms = durationMs()!;
              parts.push(ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`);
            }
            return parts.join(" ");
          };
          const substeps = () => {
            const raw = (step() as any).substeps;
            return Array.isArray(raw) ? raw : [];
          };
          const stepLink = () => step().link ?? null;
          const linkedSubagentId = () =>
            stepLink()?.kind === "subagent" ? (stepLink() as { kind: "subagent"; run_id: string }).run_id : null;
          const linkedThreadId = () =>
            stepLink()?.kind === "thread" ? (stepLink() as { kind: "thread"; thread_id: string }).thread_id : null;
          const linkedRun = () => {
            const rid = linkedSubagentId();
            return rid && props.resolveSubagentRun ? props.resolveSubagentRun(rid) : undefined;
          };
          const childConv = () => {
            const tid = linkedThreadId();
            return tid && props.resolveChildSession
              ? props.resolveChildSession(tid)
              : undefined;
          };
          const linkedBadge = (): { text: string; color: string } | null => {
            const run = linkedRun();
            if (run) {
              if ((run.pending_permissions?.length ?? 0) > 0 || run.state === "waiting_permission") {
                return { text: "waits on you", color: colors.warning };
              }
              if (run.state === "running") {
                return { text: run.carrier.background ? "background" : "working", color: colors.accent };
              }
              if (run.state === "failed" || run.state === "interrupted") {
                return { text: run.state, color: colors.danger };
              }
              if (run.state === "cancelled") {
                return { text: "cancelled", color: colors.dim };
              }
              if (run.state === "completed") {
                return { text: "done", color: colors.success };
              }
              return null;
            }
            const c = childConv();
            if (!c) return null;
            if ((c.pending_permissions?.length ?? 0) > 0 || c.turn_state === "waiting_permission") {
              return { text: "waits on you", color: colors.warning };
            }
            if (c.turn_state === "running") {
              return { text: "working", color: colors.accent };
            }
            if (c.turn_state === "failed" || c.turn_state === "interrupted") {
              return { text: c.turn_state, color: colors.danger };
            }
            if (c.turn_state === "completed") {
              return { text: "done", color: colors.success };
            }
            return null;
          };

          return (
            <View
              testID={`studio-tool-card-${idx()}`}
              class="w-full rounded-lg border flex-col overflow-hidden"
              style={{
                backgroundColor: colors.surface,
                borderColor: isFailed() ? colors.blocked : colors.border,
              }}
            >
              <Button
                class="w-full px-3 py-1.5 flex-row items-center justify-between gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => {
                  const rid = linkedSubagentId();
                  if (rid) {
                    if (props.onOpenSubagent) props.onOpenSubagent(rid);
                    else void workspace.openPanel({ slot: "workspace-side", panelId: "subagent-pane", payload: { runId: rid } });
                    return;
                  }
                  const tid = linkedThreadId();
                  if (tid) {
                    void agent.setActive({ conversationId: tid });
                  } else if (hasPanel() || substeps().length > 0) {
                    toggleStep(idx(), stepExpanded());
                  }
                }}
              >
                <View class="flex-1 flex-row items-center gap-2" style={{ minWidth: 0 }}>
                  <If
                    when={isRunningStep()}
                    else={
                      <Icon
                        name={
                          isFailed()
                            ? "xCircle"
                            : isCancelled()
                              ? "stop"
                              : isIdleStep()
                                ? "pause"
                                : "check"
                        }
                        size={12}
                        color={
                          isFailed()
                            ? colors.blocked
                            : isCancelled() || isIdleStep()
                              ? colors.dim
                              : colors.done
                        }
                      />
                    }
                  >
                    <Spinner size={12} color={colors.working} />
                  </If>
                  <If when={isCmd()}>
                    <Text class="font-mono" style={{ fontSize: 12, color: colors.dim }}>
                      $
                    </Text>
                  </If>
                  <Text
                    class="flex-1 font-mono"
                    style={{
                      fontSize: 12,
                      color: isFailed()
                        ? colors.blocked
                        : isCancelled()
                          ? colors.muted
                          : colors.foreground,
                      numberOfLines: 1,
                    }}
                  >
                    {primaryLine()}
                  </Text>
                </View>

                <View class="flex-row items-center gap-1.5">
                  <If when={Boolean(rightMeta())}>
                    <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                      {rightMeta()}
                    </Text>
                  </If>
                  <If
                    when={Boolean(linkedSubagentId() || linkedThreadId())}
                    else={
                      <If when={hasPanel() || substeps().length > 0}>
                        <Icon
                          name={stepExpanded() ? "chevronDown" : "chevronRight"}
                          size={12}
                          color={colors.dim}
                        />
                      </If>
                    }
                  >
                    <View class="flex-row items-center gap-1.5">
                      <If when={Boolean(linkedBadge())}>
                        <Text
                          class="font-mono"
                          style={{
                            fontSize: 10.5,
                            color: linkedBadge()?.color || colors.dim,
                          }}
                        >
                          {linkedBadge()?.text || ""}
                        </Text>
                      </If>
                      <Text class="font-mono" style={{ fontSize: 10.5, color: colors.accent }}>
                        {linkedSubagentId() ? "查看过程" : "打开 Thread"}
                      </Text>
                      <Icon name="externalLink" size={11} color={colors.accent} />
                    </View>
                  </If>
                </View>
              </Button>

              <If when={Boolean(linkedSubagentId() && (linkedRun()?.pending_permissions?.length ?? 0) > 0)}>
                <View
                  class="w-full px-3 py-1.5 border-t flex-col gap-1.5"
                  style={{ borderColor: colors.warning, backgroundColor: colors.chrome }}
                >
                  <Each of={linkedRun()?.pending_permissions ?? []} key={(p) => p.request_id}>
                    {(perm) => (
                      <View class="w-full flex-row items-center justify-between gap-2">
                        <Text class="text-xs flex-1" style={{ color: colors.foreground }}>
                          {perm().summary}
                        </Text>
                        <View class="flex-row items-center gap-1">
                          <Button
                            class="px-2 py-0.5 rounded"
                            style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                            hoverStyle={{ opacity: 0.9 }}
                            onPress={() => {
                              const rid = linkedSubagentId();
                              if (rid && props.onApproveSubagent) {
                                props.onApproveSubagent(rid, perm().request_id, true);
                              }
                            }}
                          >
                            <Text class="text-xs" style={{ color: "#ffffff" }}>
                              允许
                            </Text>
                          </Button>
                          <Button
                            class="px-2 py-0.5 rounded border"
                            style={{
                              backgroundColor: "transparent",
                              color: colors.muted,
                              borderColor: colors.border,
                            }}
                            hoverStyle={{ backgroundColor: colors.hover }}
                            onPress={() => {
                              const rid = linkedSubagentId();
                              if (rid && props.onApproveSubagent) {
                                props.onApproveSubagent(rid, perm().request_id, false);
                              }
                            }}
                          >
                            <Text class="text-xs" style={{ color: colors.muted }}>
                              拒绝
                            </Text>
                          </Button>
                        </View>
                      </View>
                    )}
                  </Each>
                </View>
              </If>

              <If when={substeps().length > 0}>
                <View
                  class="w-full px-3 py-1.5 border-t flex-col gap-1"
                  style={{ borderColor: colors.border }}
                >
                  <Each of={substeps()} key="index">
                    {(sub) => {
                      const subStatus = () => String(sub().status || "done").toLowerCase();
                      const isSubCancelled = () =>
                        subStatus() === "cancelled" ||
                        subStatus() === "canceled" ||
                        subStatus() === "aborted";
                      return (
                        <View class="w-full flex-row items-center justify-between gap-2">
                          <View class="flex-1 flex-row items-center gap-1.5" style={{ minWidth: 0 }}>
                            <Icon
                              name={
                                subStatus() === "running"
                                  ? "spark"
                                  : subStatus() === "failed"
                                    ? "xCircle"
                                    : isSubCancelled()
                                      ? "stop"
                                      : "check"
                              }
                              size={11}
                              color={
                                subStatus() === "running"
                                  ? colors.working
                                  : subStatus() === "failed"
                                    ? colors.blocked
                                    : isSubCancelled()
                                      ? colors.dim
                                      : colors.done
                              }
                            />
                            <Text
                              class="flex-1 font-mono"
                              style={{
                                fontSize: 11,
                                color: isSubCancelled() ? colors.dim : colors.muted,
                                numberOfLines: 1,
                              }}
                            >
                              {String(sub().label || "")}
                            </Text>
                          </View>
                          <View class="flex-row items-center gap-1.5">
                            <If when={isSubCancelled()}>
                              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                                Cancelled
                              </Text>
                            </If>
                            <If when={Boolean(sub().duration || sub().timestamp)}>
                              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                                {[sub().duration, sub().timestamp].filter(Boolean).join("  ")}
                              </Text>
                            </If>
                          </View>
                        </View>
                      );
                    }}
                  </Each>
                </View>
              </If>

              <If when={stepExpanded() && (Boolean(outText()) || (!isCmd() && Boolean(inputText())))}>
                <View
                  class="w-full px-3 py-2 border-t flex-col gap-1.5"
                  style={{
                    borderColor: colors.border,
                    backgroundColor: colors.background,
                  }}
                >
                  <If when={!isCmd() && Boolean(inputText())}>
                    <Text
                      class="font-mono"
                      style={{
                        color: colors.dim,
                        fontSize: 11.5,
                        lineHeight: 17,
                        userSelect: "text",
                      }}
                    >
                      {inputText()}
                    </Text>
                  </If>
                  <If when={Boolean(outText())}>
                    <Text
                      class="font-mono"
                      style={{
                        color: colors.muted,
                        fontSize: 12,
                        lineHeight: 18,
                        userSelect: "text",
                      }}
                    >
                      {outText()}
                    </Text>
                  </If>
                </View>
              </If>
            </View>
          );
        }}
      </Each>
    </View>
  );

  return (
    <View class="w-full flex-col gap-2.5">
      <If when={Boolean(props.msg().bot_tag)}>
        <View testID="assistant-bot-tag" class="flex-row items-center">
          <View
            class="px-2 py-0.5 rounded-md border"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
            }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.accent }}>
              {`@${props.msg().bot_tag}`}
            </Text>
          </View>
        </View>
      </If>
      <If when={hasThinking() || hasSteps()}>
        <If
          when={isStudio()}
          else={
            <View class="w-full flex-col items-start gap-0">
              <Button
                class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => processOverride.set(!processOpen())}
              >
                <If when={isActiveProcess()}>
                  <Spinner size={14} color={colors.accent} />
                </If>
                <Text
                  class="text-sm"
                  style={{ color: isActiveProcess() ? colors.accent : colors.muted }}
                >
                  {processHeading()}
                </Text>
                <If when={Boolean(liveElapsedText())}>
                  <Text class="text-xs" style={{ color: colors.accent }}>
                    · {liveElapsedText()}
                  </Text>
                </If>
                <Icon
                  name={processOpen() ? "chevronDown" : "chevronRight"}
                  size={14}
                  color={colors.dim}
                />
              </Button>

              <If when={processOpen()}>
                <View class="w-full flex-col gap-0" style={{ backgroundColor: colors.background }}>
                  <If when={hasThinking()}>
                    <View
                      class="w-full flex-col border-b"
                      style={{ borderColor: colors.border }}
                    >
                      <Button
                        class="w-full px-3 py-2 flex-row items-center justify-between gap-2"
                        style={{ backgroundColor: "transparent", color: colors.muted }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        onPress={() => thinkingOverride.set(!thinkingOpen())}
                      >
                        <Text
                          style={{
                            fontSize: 13.5,
                            lineHeight: 20,
                            color: colors.accent,
                          }}
                        >
                          {thinkingCardHeading()}
                        </Text>
                        <Icon
                          name={thinkingOpen() ? "chevronDown" : "chevronRight"}
                          size={13}
                          color={colors.dim}
                        />
                      </Button>
                      <If when={thinkingOpen()}>
                        <View
                          class="w-full px-3 py-2.5 border-t"
                          style={{ borderColor: colors.border }}
                        >
                          <TextView
                            markdown={props.msg().thinking || ""}
                            selectable
                            styles={thinkingMarkdownStyles()}
                          />
                        </View>
                      </If>
                    </View>
                  </If>

                  <If when={hasSteps()}>
                    <Each of={props.msg().steps || []} key="index">
                      {(step, idx) => {
                        const outText = () => {
                          const st = step();
                          return [st.output, st.detail]
                            .filter((v): v is string => Boolean(v && v.trim()))
                            .join("\n");
                        };
                        const inputText = () => getToolStepInputText(step());
                        const hasPanel = () => Boolean(step().command?.trim() || outText());
                        const status = () => (step().status || "done").toLowerCase();
                        const isRunningStep = () => status() === "running";
                        const isCancelled = () =>
                          status() === "cancelled" ||
                          status() === "canceled" ||
                          status() === "aborted";
                        const stepExpanded = () => {
                          if (!hasPanel()) return false;
                          const manual = expandedSteps()[idx()];
                          return manual !== undefined ? manual : isRunningStep();
                        };
                        const statusColor = () =>
                          status() === "failed" || status() === "error"
                            ? colors.blocked
                            : colors.dim;
                        const stepTitle = () => getToolStepTitle(step());

                        return (
                          <View
                            class="w-full flex-col border-b"
                            style={{
                              borderColor:
                                status() === "failed" || status() === "error"
                                  ? colors.blocked
                                  : colors.border,
                            }}
                          >
                            <Button
                              class="w-full px-3 py-2 flex-row items-center justify-between gap-2"
                              style={{ backgroundColor: "transparent", color: colors.muted }}
                              hoverStyle={{ backgroundColor: colors.hover }}
                              onPress={() => {
                                if (hasPanel()) toggleStep(idx(), stepExpanded());
                              }}
                            >
                              <View
                                class="flex-1 flex-row items-center gap-1.5 flex-wrap"
                                style={{ minWidth: 0 }}
                              >
                                <Text
                                  style={{
                                    fontSize: 13.5,
                                    lineHeight: 20,
                                    color: colors.accent,
                                  }}
                                >
                                  {stepTitle()}
                                </Text>
                                <If
                                  when={Boolean(
                                    step().target &&
                                      !stepTitle().includes(step().target!),
                                  )}
                                >
                                  <Text
                                    style={{
                                      fontSize: 13.5,
                                      lineHeight: 20,
                                      color: colors.accent,
                                    }}
                                  >
                                    {step().target}
                                  </Text>
                                </If>
                                <If when={status() === "failed" || status() === "error"}>
                                  <Text
                                    class="text-xs font-medium"
                                    style={{ color: statusColor() }}
                                  >
                                    Failed
                                  </Text>
                                </If>
                                <If when={status() === "blocked"}>
                                  <Text
                                    class="text-xs font-medium"
                                    style={{ color: statusColor() }}
                                  >
                                    Blocked
                                  </Text>
                                </If>
                                <If when={isCancelled()}>
                                  <Text
                                    class="text-xs font-medium"
                                    style={{ color: colors.dim }}
                                  >
                                    Cancelled
                                  </Text>
                                </If>
                                <If when={status() === "idle"}>
                                  <Text
                                    class="text-xs font-medium"
                                    style={{ color: colors.dim }}
                                  >
                                    Idle
                                  </Text>
                                </If>
                              </View>
                              <View class="flex-row items-center gap-1.5">
                                <If when={Boolean(step().meta)}>
                                  <Text class="text-xs" style={{ color: colors.dim }}>
                                    {step().meta}
                                  </Text>
                                </If>
                                <If when={hasPanel()}>
                                  <Icon
                                    name={stepExpanded() ? "chevronDown" : "chevronRight"}
                                    size={13}
                                    color={colors.dim}
                                  />
                                </If>
                              </View>
                            </Button>

                            <If when={stepExpanded()}>
                              <View class="w-full flex-col">
                                <If when={Boolean(inputText())}>
                                  <View
                                    class="w-full px-3 py-2 flex-col gap-1 border-t"
                                    style={{ borderColor: colors.border }}
                                  >
                                    <Text
                                      style={{
                                        color: colors.dim,
                                        fontSize: 10.5,
                                        fontWeight: "600",
                                        letterSpacing: 0.5,
                                      }}
                                    >
                                      IN
                                    </Text>
                                    <Text
                                      class="font-mono"
                                      style={{
                                        color: colors.foreground,
                                        fontSize: 12.5,
                                        lineHeight: 19,
                                        userSelect: "text",
                                      }}
                                    >
                                      {inputText()}
                                    </Text>
                                  </View>
                                </If>
                                <If when={Boolean(outText())}>
                                  <View
                                    class="w-full px-3 py-2 flex-col gap-1 border-t"
                                    style={{ borderColor: colors.border }}
                                  >
                                    <Text
                                      style={{
                                        color: colors.dim,
                                        fontSize: 10.5,
                                        fontWeight: "600",
                                        letterSpacing: 0.5,
                                      }}
                                    >
                                      OUT
                                    </Text>
                                    <Text
                                      class="font-mono"
                                      style={{
                                        color: colors.muted,
                                        fontSize: 12.5,
                                        lineHeight: 19,
                                        userSelect: "text",
                                      }}
                                    >
                                      {outText()}
                                    </Text>
                                  </View>
                                </If>
                              </View>
                            </If>
                          </View>
                        );
                      }}
                    </Each>
                  </If>
                </View>
              </If>
            </View>
          }
        >
          {renderStudioToolCards()}
        </If>
      </If>

      <If when={Boolean(parsedContent().markdown)}>
        <If
          when={isFinalAnswerCard()}
          else={
            <TextView markdown={parsedContent().markdown} selectable styles={markdownStyles()} />
          }
        >
          <View
            testID="studio-final-answer-card"
            class="w-full rounded-xl border p-3.5 flex-col gap-2"
            style={{
              borderColor: withAlpha(colors.done, 0.45),
              backgroundColor: withAlpha(colors.done, themeMeta().is_dark ? 0.05 : 0.04),
            }}
          >
            <View class="flex-row items-center gap-1.5">
              <Icon name="check" size={12} color={colors.done} />
              <Text class="font-mono" style={{ fontSize: 11.5, color: colors.done }}>
                Final answer
              </Text>
              <If when={Boolean(props.msg().bot_tag)}>
                <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                  {`· from @${props.msg().bot_tag}`}
                </Text>
              </If>
            </View>
            <TextView markdown={parsedContent().markdown} selectable styles={markdownStyles()} />
          </View>
        </If>
      </If>

      <If when={parsedContent().decisions.length > 0}>
        <View class="w-full flex-col gap-2.5">
          <Each of={parsedContent().decisions} key={(_d, i) => `dec-${props.msg().id}-${i}`}>
            {(card, idx) => (
              <DecisionCard
                spec={card()}
                cardIndex={idx()}
                disabled={props.isRunning}
                onConfirmSend={(text) => props.onConfirmDecision?.(text)}
                onFillDraft={(text) => props.onFillDecisionDraft?.(text)}
              />
            )}
          </Each>
        </View>
      </If>

      <If when={parsedContent().previewUrls.length > 0}>
        <View class="w-full flex-col gap-1.5">
          <Each of={parsedContent().previewUrls} key={(url) => url}>
            {(url, idx) => <PreviewLinkBanner url={url()} index={idx()} />}
          </Each>
        </View>
      </If>
    </View>
  );
}
