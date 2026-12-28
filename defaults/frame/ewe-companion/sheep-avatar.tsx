import { Text } from "nsh";
import { agent, theme, type Conversation } from "ewe";
import { Image, View } from "ewe/ui";

export type CompanionVisualState = "idle" | "working" | "waiting" | "notice";

export const PIXEL_EWE_SVG = `data:image/svg+xml,${encodeURIComponent(
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 18 12" width="36" height="24"><path fill="white" fill-rule="evenodd" d="M4 0h9v2h2v1h3v2h-3v4h-2v3h-2V9H7v3H5V9H3V5H0V3h3V2h1zM5 3v2h1V3zm7 0v2h1V3zM8 6v1h2V6z"/></svg>',
)}`;

export function computeCompanionStatus(
  sessions: readonly Conversation[],
  hasNotice: boolean,
  muted: boolean,
): { state: CompanionVisualState; waitingCount: number; workingCount: number } {
  let waitingCount = 0;
  let workingCount = 0;
  for (const s of sessions) {
    const isEwe = s.scope === "ewe";
    const hasPending =
      (s.pending_permissions?.length ?? 0) > 0 || s.turn_state === "waiting_permission";
    if (hasPending) waitingCount += Math.max(1, s.pending_permissions?.length ?? 1);
    if (isEwe && s.turn_state === "running") workingCount += 1;
    for (const run of s.subagent_runs ?? []) {
      if ((run.pending_permissions?.length ?? 0) > 0 || run.state === "waiting_permission") {
        waitingCount += Math.max(1, run.pending_permissions?.length ?? 1);
      } else if (isEwe && run.state === "running") {
        workingCount += 1;
      }
    }
  }
  if (!muted && waitingCount > 0) return { state: "waiting", waitingCount, workingCount };
  if (!muted && workingCount > 0) return { state: "working", waitingCount, workingCount };
  if (!muted && hasNotice) return { state: "notice", waitingCount, workingCount };
  return { state: "idle", waitingCount, workingCount };
}

export function SheepAvatar(props: {
  size?: number;
  muted?: boolean;
  noticeText?: string | null;
  active?: boolean;
}) {
  const colors = theme();
  const sz = () => props.size ?? 52;
  const status = () =>
    computeCompanionStatus(
      agent.sessions(),
      Boolean(props.noticeText),
      Boolean(props.muted),
    );

  const badgeColor = () => {
    const st = status().state;
    if (st === "waiting") return colors.blocked;
    if (st === "working") return colors.working;
    if (st === "notice") return colors.accent;
    return null;
  };

  return (
    <View
      testID="pixel-ewe-l0"
      class="relative items-center justify-center rounded-2xl border"
      style={{
        width: sz(),
        height: sz(),
        backgroundColor: props.active ? colors.raised : colors.popover,
        borderColor:
          status().state === "waiting"
            ? colors.blocked
            : status().state === "working"
              ? colors.working
              : props.active
                ? colors.accent
                : colors.border,
        boxShadow: "0 6px 20px rgba(0, 0, 0, 0.22)",
      }}
    >
      <Image
        src={PIXEL_EWE_SVG}
        style={{
          width: Math.round(sz() * 0.68),
          height: Math.round(sz() * 0.45),
          tintColor:
            status().state === "waiting"
              ? colors.blocked
              : status().state === "working"
                ? colors.working
                : colors.accent,
        }}
      />
      <If when={Boolean(badgeColor())}>
        <View
          testID="pixel-ewe-badge"
          class="absolute rounded-full items-center justify-center"
          style={{
            top: -4,
            right: -4,
            minWidth: 16,
            height: 16,
            paddingLeft: 4,
            paddingRight: 4,
            backgroundColor: badgeColor() || colors.accent,
            borderWidth: 2,
            borderColor: colors.background,
          }}
        >
          <Text
            class="font-mono"
            style={{
              fontSize: 9,
              fontWeight: "700",
              color: colors.accent_foreground,
            }}
          >
            {status().waitingCount > 0
              ? String(status().waitingCount)
              : status().workingCount > 0
                ? String(status().workingCount)
                : "!"}
          </Text>
        </View>
      </If>
    </View>
  );
}
