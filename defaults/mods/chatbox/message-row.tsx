import { signal, Text, View } from "nsh";
import { theme, themeMeta } from "ewe";
import { Button, Icon, TextView } from "ewe/ui";
import { Spinner } from "./activity";
import {
  formatThinkingDuration,
  summarizeToolSteps,
  withAlpha,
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
          class="px-4 py-2.5 rounded-2xl border"
          style={{
            maxWidth: 560,
            backgroundColor: withAlpha(colors.raised, isDark() ? 0.85 : 0.9),
            borderColor: withAlpha(colors.border, isDark() ? 0.85 : 0.95),
            boxShadow: isDark()
              ? "0 4px 16px rgba(0, 0, 0, 0.22), inset 0 1px 0 rgba(255, 255, 255, 0.06)"
              : "0 4px 16px rgba(0, 0, 0, 0.06), inset 0 1px 0 rgba(255, 255, 255, 0.75)",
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

  const isTurnActive = () => {
    const m = props.msg();
    return (
      props.isRunning() &&
      Boolean(m.turn_id) &&
      (!props.activeTurnId() || m.turn_id === props.activeTurnId())
    );
  };

  const currentStep = () => {
    const steps = props.msg().steps || [];
    for (let i = steps.length - 1; i >= 0; i--) {
      if ((steps[i].status || "done").toLowerCase() === "running") return steps[i];
    }
    return null;
  };

  // Claude-style live activity: spinner while thinking or a tool is still running.
  const isActiveProcess = () => {
    if (!isTurnActive()) return false;
    return Boolean(currentStep()) || !hasContent();
  };

  const processOpen = () => {
    const manual = processOverride();
    return manual !== null ? manual : isActiveProcess();
  };

  const processHeading = () => {
    if (isActiveProcess()) {
      const step = currentStep();
      if (step) {
        const target = step.target?.trim();
        return target && !step.label.includes(target)
          ? `${step.label} ${target}…`
          : `${step.label}…`;
      }
      return "Thinking...";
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
      <If when={hasThinking() || hasSteps()}>
        <View class="w-full flex-col items-start gap-1">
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
              style={{ color: isActiveProcess() ? colors.foreground : colors.muted }}
            >
              {processHeading()}
            </Text>
            <Icon
              name={processOpen() ? "chevronDown" : "chevronRight"}
              size={14}
              color={colors.dim}
            />
          </Button>

          <If when={processOpen()}>
            <View
              class="w-full flex-col items-start gap-2 ml-1 pl-3.5 py-1 border-l"
              style={{ borderColor: isActiveProcess() ? colors.accent : colors.border }}
            >
              <If when={hasThinking()}>
                <View class="w-full">
                  <TextView
                    markdown={props.msg().thinking || ""}
                    selectable
                    styles={thinkingMarkdownStyles()}
                  />
                </View>
              </If>

              <If when={hasSteps()}>
                <View class="w-full flex-col items-start gap-1.5">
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
                            <If when={status() === "running"}>
                              <Spinner size={12} color={colors.working} />
                            </If>
                            <Text class="text-sm" style={{ color: colors.muted }}>
                              {step().label}
                            </Text>
                            <If when={Boolean(step().target)}>
                              <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                                {step().target}
                              </Text>
                            </If>
                            <If when={Boolean(step().meta)}>
                              <Text class="text-sm" style={{ color: colors.dim }}>
                                {step().meta?.startsWith("(") ? step().meta : `· ${step().meta}`}
                              </Text>
                            </If>
                            <If when={status() === "failed" || status() === "error"}>
                              <Text class="text-sm font-medium" style={{ color: statusColor() }}>
                                Failed
                              </Text>
                            </If>
                            <If when={status() === "blocked"}>
                              <Text class="text-sm font-medium" style={{ color: statusColor() }}>
                                Blocked
                              </Text>
                            </If>
                            <If when={status() === "running"}>
                              <Text class="text-sm font-medium" style={{ color: statusColor() }}>
                                Running…
                              </Text>
                            </If>
                            <If when={hasPanel()}>
                              <Icon
                                name={stepExpanded() ? "chevronDown" : "chevronRight"}
                                size={13}
                                color={colors.dim}
                              />
                            </If>
                          </Button>

                          <If when={stepExpanded()}>
                            <View class="w-full flex-col gap-1.5">
                              <If when={Boolean(step().command)}>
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
                              <If when={Boolean(step().output)}>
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
                              <If when={Boolean(step().detail)}>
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

      <If when={hasContent()}>
        <TextView markdown={props.msg().content} selectable styles={markdownStyles()} />
      </If>
    </View>
  );
}
