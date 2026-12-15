import { signal, Text, View } from "nsh";
import { TextView } from "nsh/base";
import { theme } from "ewe";
import { Button, Icon } from "ewe/ui";
import {
  formatThinkingDuration,
  summarizeToolSteps,
  type ChatMessage,
} from "./types";

export interface MessageRowProps {
  msg: () => ChatMessage;
  isRunning: () => boolean;
  activeTurnId: () => string | null;
}

export function MessageRow(props: MessageRowProps) {
  const colors = theme();

  if (props.msg().role === "user") {
    return (
      <View class="w-full flex-row justify-end">
        <View
          class="px-4 py-2.5 rounded-2xl border"
          style={{
            maxWidth: 560,
            backgroundColor: colors.raised,
            borderColor: colors.border,
          }}
        >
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

  const thinkingOverride = signal<boolean | null>(null);
  const traceOpen = signal(false);
  const expandedSteps = signal<Record<number, boolean>>({});

  const toggleStep = (idx: number) => {
    expandedSteps.update((prev) => ({ ...prev, [idx]: !prev[idx] }));
  };

  const hasThinking = () => {
    const t = props.msg().thinking;
    return Boolean(t && t.trim().length > 0);
  };
  const hasSteps = () => (props.msg().steps?.length ?? 0) > 0;
  const hasContent = () => Boolean(props.msg().content);

  const isThinkingLive = () => {
    const m = props.msg();
    return (
      props.isRunning() &&
      Boolean(m.turn_id) &&
      m.turn_id === props.activeTurnId() &&
      !m.content &&
      (!m.steps || m.steps.length === 0)
    );
  };

  const thinkingOpen = () => {
    const manual = thinkingOverride();
    return manual !== null ? manual : isThinkingLive();
  };

  const thinkingHeading = () => {
    if (isThinkingLive()) return "Thinking...";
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

  return (
    <View class="w-full flex-col gap-2.5">
      <If when={() => hasThinking() || hasSteps()}>
        <View class="w-full flex-col items-start gap-1">
          <If when={hasThinking}>
            <View class="w-full flex-col items-start gap-1">
              <Button
                variant="ghost"
                class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5"
                onPress={() => thinkingOverride.set(!thinkingOpen())}
              >
                <If when={isThinkingLive}>
                  <Icon name="spark" size={14} color={colors.accent} />
                </If>
                <Text
                  class="text-sm"
                  style={{ color: isThinkingLive() ? colors.foreground : colors.muted }}
                >
                  {thinkingHeading()}
                </Text>
                <Icon
                  name={thinkingOpen() ? "chevronDown" : "chevronRight"}
                  size={14}
                  color={colors.dim}
                />
              </Button>

              <If when={thinkingOpen}>
                <View
                  class="w-full ml-1 pl-3.5 py-1 border-l"
                  style={{ borderColor: isThinkingLive() ? colors.accent : colors.border }}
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

          <If when={hasSteps}>
            <View class="w-full flex-col items-start gap-1">
              <Button
                variant="ghost"
                class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5"
                onPress={() => traceOpen.update((v) => !v)}
              >
                <Text class="text-sm" style={{ color: colors.muted }}>
                  {summarizeToolSteps(props.msg().steps || [])}
                </Text>
                <Icon
                  name={traceOpen() ? "chevronDown" : "chevronRight"}
                  size={14}
                  color={colors.dim}
                />
              </Button>

              <If when={traceOpen}>
                <View
                  class="w-full flex-col items-start gap-1.5 ml-1 pl-3.5 py-1 border-l"
                  style={{ borderColor: colors.border }}
                >
                  <Each of={props.msg().steps || []} key="index">
                    {(step, idx) => {
                      const hasPanel = () => {
                        const st = step();
                        return Boolean(st.command || st.output || st.detail);
                      };
                      const stepExpanded = () =>
                        hasPanel() && Boolean(expandedSteps()[idx()]);
                      const status = () => (step().status || "done").toLowerCase();
                      const statusColor = () =>
                        status() === "failed" || status() === "error"
                          ? colors.blocked
                          : status() === "running"
                            ? colors.working
                            : colors.dim;

                      return (
                        <View
                          class={
                            stepExpanded()
                              ? "w-full flex-col items-start rounded-lg border p-3 gap-2"
                              : "w-full flex-col items-start"
                          }
                          style={
                            stepExpanded()
                              ? {
                                  backgroundColor: colors.surface,
                                  borderColor:
                                    status() === "failed" || status() === "error"
                                      ? colors.blocked
                                      : colors.border,
                                }
                              : {}
                          }
                        >
                          <Button
                            variant="ghost"
                            class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5 flex-wrap"
                            onPress={() => {
                              if (hasPanel()) toggleStep(idx());
                            }}
                          >
                            <Text class="text-sm" style={{ color: colors.muted }}>
                              {step().label}
                            </Text>
                            <If when={() => Boolean(step().target)}>
                              <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                                {step().target}
                              </Text>
                            </If>
                            <If when={() => Boolean(step().meta)}>
                              <Text class="text-sm" style={{ color: colors.dim }}>
                                {step().meta?.startsWith("(") ? step().meta : `· ${step().meta}`}
                              </Text>
                            </If>
                            <If when={() => status() === "failed" || status() === "error"}>
                              <Text class="text-sm font-medium" style={{ color: statusColor() }}>
                                Failed
                              </Text>
                            </If>
                            <If when={() => status() === "blocked"}>
                              <Text class="text-sm font-medium" style={{ color: statusColor() }}>
                                Blocked
                              </Text>
                            </If>
                            <If when={() => status() === "running"}>
                              <Text class="text-sm font-medium" style={{ color: statusColor() }}>
                                Running…
                              </Text>
                            </If>
                            <If when={hasPanel}>
                              <Icon
                                name={stepExpanded() ? "chevronDown" : "chevronRight"}
                                size={13}
                                color={colors.dim}
                              />
                            </If>
                          </Button>

                          <If when={stepExpanded}>
                            <View class="w-full flex-col gap-1.5">
                              <If when={() => Boolean(step().command)}>
                                <View
                                  class="w-full px-3 py-2 rounded-lg border flex-row items-start gap-2"
                                  style={{
                                    backgroundColor: colors.background,
                                    borderColor: colors.border,
                                  }}
                                >
                                  <Text
                                    class="font-mono"
                                    style={{ color: colors.dim, fontSize: 13, lineHeight: 20 }}
                                  >
                                    $
                                  </Text>
                                  <Text
                                    class="font-mono flex-1"
                                    style={{
                                      color: colors.foreground,
                                      fontSize: 13,
                                      lineHeight: 20,
                                      userSelect: "text",
                                    }}
                                  >
                                    {step().command}
                                  </Text>
                                </View>
                              </If>
                              <If when={() => Boolean(step().output)}>
                                <Text
                                  class="font-mono px-1"
                                  style={{
                                    color: colors.muted,
                                    fontSize: 13,
                                    lineHeight: 20,
                                    userSelect: "text",
                                  }}
                                >
                                  {step().output}
                                </Text>
                              </If>
                              <If when={() => Boolean(step().detail)}>
                                <Text
                                  class="px-1"
                                  style={{
                                    color: colors.muted,
                                    fontSize: 13,
                                    lineHeight: 20,
                                    userSelect: "text",
                                  }}
                                >
                                  {step().detail}
                                </Text>
                              </If>
                            </View>
                          </If>
                        </View>
                      );
                    }}
                  </Each>
                </View>
              </If>
            </View>
          </If>
        </View>
      </If>

      <If when={hasContent}>
        <TextView markdown={props.msg().content} selectable styles={markdownStyles()} />
      </If>
    </View>
  );
}
