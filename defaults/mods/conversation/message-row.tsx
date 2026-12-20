import { signal, Text } from "nsh";
import { theme, themeMeta } from "ewe";
import { Button, Icon, TextView, View } from "ewe/ui";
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
} from "./types";

export interface MessageRowProps {
  msg: () => ChatMessage;
  isRunning: () => boolean;
  activeTurnId: () => string | null;
  isLatestActiveSegment?: () => boolean;
  turnElapsedMs?: () => number;
  onConfirmDecision?: (text: string) => void;
  onFillDecisionDraft?: (text: string) => void;
}

export function MessageRow(props: MessageRowProps) {
  const colors = theme();

  if (props.msg().role === "user") {
    const isDark = () => themeMeta().is_dark;
    return (
      <View
        class="w-full flex-row justify-end py-2"
        style={{
          position: "sticky",
          top: 0,
          zIndex: 20,
          backgroundColor: withAlpha(colors.background, isDark() ? 0.72 : 0.78),
          backdropFilter: "blur(16px) saturate(1.4)",
        }}
      >
        <View
          class="px-4 py-2.5 rounded-2xl border flex-col gap-1"
          style={{
            maxWidth: 560,
            backgroundColor: withAlpha(colors.raised, isDark() ? 0.85 : 0.9),
            borderColor: withAlpha(colors.border, isDark() ? 0.85 : 0.95),
            boxShadow: isDark()
              ? "0 4px 16px rgba(0, 0, 0, 0.22), inset 0 1px 0 rgba(255, 255, 255, 0.06)"
              : "0 4px 16px rgba(0, 0, 0, 0.06), inset 0 1px 0 rgba(255, 255, 255, 0.75)",
          }}
        >
          <If when={Boolean(props.msg().bot_tag)}>
            <View testID="message-bot-tag" class="flex-row items-center">
              <Text class="text-xs font-medium" style={{ color: colors.accent }}>
                {`@${props.msg().bot_tag}`}
              </Text>
            </View>
          </If>
          <Text
            class="text-sm"
            style={{ color: colors.foreground, lineHeight: 22, userSelect: "text" }}
          >
            {props.msg().content}
          </Text>
        </View>
      </View>
    );
  }

  if (props.msg().role === "system") {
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
        <View class="w-full flex-col items-start gap-0">
          <Button
            variant="ghost"
            class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5"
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
            <View class="w-full flex-col gap-0" tone="background">
              <If when={hasThinking()}>
                <View
                  class="w-full flex-col border-b"
                  style={{ borderColor: colors.border }}
                >
                  <Button
                    variant="ghost"
                    class="w-full px-3 py-2 flex-row items-center justify-between gap-2"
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
                          variant="ghost"
                          class="w-full px-3 py-2 flex-row items-center justify-between gap-2"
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
      </If>

      <If when={Boolean(parsedContent().markdown)}>
        <TextView markdown={parsedContent().markdown} selectable styles={markdownStyles()} />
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
