import { signal, Text } from "nsh";
import { theme, type Conversation } from "ewe";
import { Button, Icon, Input, View } from "ewe/ui";

export type SessionStatus = "waiting_permission" | "running" | "failed" | "idle";

export interface SessionGroup {
  key: string;
  label: string;
  items: Conversation[];
}

export interface NavigatorProjectItem {
  id: string;
  name: string;
  workspace_path?: string | null;
}

export interface SessionRailProps {
  sessions: () => Conversation[];
  activeConversationId: () => string;
  mode: () => "chat" | "code";
  projects: () => NavigatorProjectItem[];
  onSelect: (id: string) => void;
  onRename: (id: string, title: string) => Promise<void>;
  onDelete: (id: string) => Promise<void>;
  onViewAll: () => void;
}

const MIN_EPOCH_MS = 1_000_000_000_000;
const DAY_MS = 86_400_000;
const SHORT_MONTHS = [
  "Jan", "Feb", "Mar", "Apr", "May", "Jun",
  "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

export function sessionStatus(item: Conversation): SessionStatus {
  if (
    item.turn_state === "waiting_permission" ||
    (item.pending_permissions?.length ?? 0) > 0
  ) {
    return "waiting_permission";
  }
  if (item.turn_state === "running") return "running";
  if (item.turn_state === "failed") return "failed";
  return "idle";
}

export function sessionDisplayTitle(item: Conversation): string {
  const title = item.title?.trim();
  if (title) return title;
  const firstUser = item.messages?.find(
    (m) => m.role === "user" && m.content?.trim().length > 0,
  );
  if (firstUser) {
    const line = firstUser.content.trim().split("\n")[0].trim();
    return line.length > 48 ? `${line.slice(0, 48)}…` : line;
  }
  return "New chat";
}

export function workspaceLabel(
  item: Conversation,
  projectNameById: Record<string, string>,
): string {
  if (item.project_id && projectNameById[item.project_id]) {
    return projectNameById[item.project_id];
  }
  const cwd = item.cwd?.trim().replace(/[\\/]+$/, "");
  if (!cwd) return "";
  const parts = cwd.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || cwd;
}

export function formatRelativeTime(
  updatedAt?: number,
  nowMs: number = Date.now(),
): string {
  if (!updatedAt || updatedAt < MIN_EPOCH_MS) return "";
  const diff = Math.max(0, nowMs - updatedAt);
  if (diff < 60_000) return "Now";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)}m`;
  if (diff < DAY_MS) return `${Math.floor(diff / 3_600_000)}h`;
  const days = Math.floor(diff / DAY_MS);
  if (days === 1) return "1d";
  if (days < 7) return `${days}d`;
  const d = new Date(updatedAt);
  return `${SHORT_MONTHS[d.getMonth()]} ${d.getDate()}`;
}

export function groupSessionsByRecency(
  sessions: Conversation[],
  nowMs: number = Date.now(),
): SessionGroup[] {
  if (sessions.length === 0) return [];
  const hasRealTimestamps = sessions.some((s) => (s.updated_at ?? 0) >= MIN_EPOCH_MS);
  if (!hasRealTimestamps) {
    return [{ key: "all", label: "", items: sessions }];
  }

  const now = new Date(nowMs);
  const startOfToday = new Date(
    now.getFullYear(),
    now.getMonth(),
    now.getDate(),
  ).getTime();
  const startOfYesterday = startOfToday - DAY_MS;
  const startOfWeek = startOfToday - 7 * DAY_MS;

  const buckets: SessionGroup[] = [
    { key: "today", label: "Today", items: [] },
    { key: "yesterday", label: "Yesterday", items: [] },
    { key: "week", label: "Previous 7 days", items: [] },
    { key: "older", label: "Older", items: [] },
  ];

  for (const s of sessions) {
    const ts = s.updated_at ?? 0;
    if (ts >= startOfToday) {
      buckets[0].items.push(s);
    } else if (ts >= startOfYesterday) {
      buckets[1].items.push(s);
    } else if (ts >= startOfWeek) {
      buckets[2].items.push(s);
    } else {
      buckets[3].items.push(s);
    }
  }

  const nonEmpty = buckets.filter((b) => b.items.length > 0);
  if (nonEmpty.length <= 1) {
    return nonEmpty.map((b) => ({ ...b, label: "" }));
  }
  return nonEmpty;
}

export function SessionRail(props: SessionRailProps) {
  const colors = theme();
  const recentsOpen = signal(true);
  const menuSessionId = signal<string | null>(null);
  const confirmDeleteId = signal<string | null>(null);
  const editingId = signal<string | null>(null);
  const editingDraft = signal("");

  const projectMap = () => {
    const map: Record<string, string> = {};
    for (const p of props.projects()) {
      map[p.id] = p.name;
    }
    return map;
  };

  const groups = () => groupSessionsByRecency(props.sessions());

  const liveCounts = () => {
    let running = 0;
    let waiting = 0;
    for (const s of props.sessions()) {
      const st = sessionStatus(s);
      if (st === "running") running += 1;
      else if (st === "waiting_permission") waiting += 1;
    }
    return { running, waiting };
  };

  const startRename = (item: Conversation) => {
    menuSessionId.set(null);
    confirmDeleteId.set(null);
    editingId.set(item.id);
    editingDraft.set(sessionDisplayTitle(item));
  };

  const cancelRename = () => {
    editingId.set(null);
    editingDraft.set("");
  };

  const commitRename = async (id: string) => {
    const next = editingDraft().trim();
    editingId.set(null);
    editingDraft.set("");
    if (!next) return;
    await props.onRename(id, next);
  };

  const toggleMenu = (id: string) => {
    confirmDeleteId.set(null);
    menuSessionId.set(menuSessionId() === id ? null : id);
  };

  const handleDelete = async (id: string) => {
    if (confirmDeleteId() !== id) {
      confirmDeleteId.set(id);
      return;
    }
    confirmDeleteId.set(null);
    menuSessionId.set(null);
    await props.onDelete(id);
  };

  return (
    <View class="flex-col px-2 pt-3 pb-3 gap-1">
      {/* Section header: Recents / Sessions + live badge + View all */}
      <View class="flex-row items-center justify-between px-1.5 py-0.5">
        <View class="flex-row items-center gap-1.5">
          <Button
            variant="ghost"
            class="px-1 py-0.5 rounded-md flex-row items-center gap-1"
            onPress={() => recentsOpen.update((v) => !v)}
          >
            <Text class="text-xs font-medium" style={{ color: colors.dim }}>
              {props.mode() === "code" ? "Sessions" : "Recents"}
            </Text>
            <Icon
              name={recentsOpen() ? "chevronDown" : "chevronRight"}
              size={12}
              color={colors.dim}
            />
          </Button>
          <If when={liveCounts().waiting > 0}>
            <View
              class="px-1.5 py-0.5 rounded-full flex-row items-center gap-1"
              style={{ backgroundColor: colors.selected }}
            >
              <View
                class="rounded-full"
                style={{ width: 5, height: 5, backgroundColor: colors.blocked }}
              />
              <Text style={{ fontSize: 10, color: colors.blocked, fontWeight: "600" }}>
                {liveCounts().waiting}
              </Text>
            </View>
          </If>
          <If when={liveCounts().waiting === 0 && liveCounts().running > 0}>
            <View
              class="px-1.5 py-0.5 rounded-full flex-row items-center gap-1"
              style={{ backgroundColor: colors.selected }}
            >
              <Icon name="spark" size={10} color={colors.working} />
              <Text style={{ fontSize: 10, color: colors.working, fontWeight: "600" }}>
                {liveCounts().running}
              </Text>
            </View>
          </If>
        </View>
        <Button
          variant="ghost"
          class="px-1.5 py-0.5 rounded-md flex-row items-center"
          onPress={props.onViewAll}
        >
          <Text class="text-xs" style={{ color: colors.dim }}>
            View all
          </Text>
        </Button>
      </View>

      <If when={recentsOpen()}>
        <If
          when={props.sessions().length > 0}
          else={
            <View class="flex-col px-2.5 py-3 gap-0.5">
              <Text class="text-xs" style={{ color: colors.dim }}>
                No sessions yet
              </Text>
              <Text style={{ fontSize: 11, color: colors.dim, opacity: 0.75 }}>
                Start a new chat to begin.
              </Text>
            </View>
          }
        >
          <View class="flex-col gap-2 mt-0.5">
            <Each of={groups()} key={(g) => g.key}>
              {(group) => (
                <View class="flex-col gap-0.5">
                  <If when={Boolean(group().label)}>
                    <Text
                      class="px-2 pt-1 pb-0.5"
                      style={{
                        fontSize: 11,
                        fontWeight: "500",
                        color: colors.dim,
                      }}
                    >
                      {group().label}
                    </Text>
                  </If>

                  <Each of={group().items} key={(s) => s.id}>
                    {(item) => {
                      const isActive = () => props.activeConversationId() === item().id;
                      const isEditing = () => editingId() === item().id;
                      const isMenuOpen = () => menuSessionId() === item().id;
                      const isConfirmDelete = () => confirmDeleteId() === item().id;
                      const status = () => sessionStatus(item());
                      const relTime = () => formatRelativeTime(item().updated_at);
                      const workspace = () => workspaceLabel(item(), projectMap());
                      const diffAdded = () => item().diff_added ?? 0;
                      const diffRemoved = () => item().diff_removed ?? 0;
                      const hasDiff = () => diffAdded() > 0 || diffRemoved() > 0;
                      const showBranch = () =>
                        props.mode() === "code" && Boolean(item().branch?.trim());

                      const showMetaRow = () =>
                        status() !== "idle" ||
                        hasDiff() ||
                        (props.mode() === "code" &&
                          (Boolean(workspace()) || showBranch())) ||
                        Boolean(workspace());

                      return (
                        <View class="flex-col gap-0.5">
                          <If
                            when={isEditing()}
                            else={
                              <View
                                class="w-full rounded-lg flex-row items-center pr-1"
                                style={{
                                  backgroundColor: isActive()
                                    ? colors.raised
                                    : "transparent",
                                }}
                              >
                                <Button
                                  variant="ghost"
                                  class="flex-1 px-2 py-1.5 rounded-lg flex-col items-start justify-center gap-0.5"
                                  style={{ backgroundColor: "transparent" }}
                                  hoverStyle={{
                                    backgroundColor: isActive()
                                      ? colors.raised
                                      : colors.hover,
                                  }}
                                  onPress={() => {
                                    menuSessionId.set(null);
                                    confirmDeleteId.set(null);
                                    props.onSelect(item().id);
                                  }}
                                >
                                  {/* Title row */}
                                  <View class="w-full flex-row items-center gap-1.5">
                                    <If when={status() === "running"}>
                                      <Icon name="spark" size={12} color={colors.working} />
                                    </If>
                                    <If when={status() === "waiting_permission"}>
                                      <View
                                        class="rounded-full"
                                        style={{
                                          width: 7,
                                          height: 7,
                                          backgroundColor: colors.blocked,
                                        }}
                                      />
                                    </If>
                                    <If when={status() === "failed"}>
                                      <View
                                        class="rounded-full"
                                        style={{
                                          width: 6,
                                          height: 6,
                                          backgroundColor: colors.blocked,
                                        }}
                                      />
                                    </If>
                                    <Text
                                      class={isActive() ? "flex-1 text-xs font-medium" : "flex-1 text-xs"}
                                      style={{
                                        color: isActive()
                                          ? colors.foreground
                                          : colors.muted,
                                        numberOfLines: 1,
                                      }}
                                    >
                                      {sessionDisplayTitle(item())}
                                    </Text>
                                    <If when={Boolean(relTime()) && !showMetaRow()}>
                                      <Text style={{ fontSize: 11, color: colors.dim }}>
                                        {relTime()}
                                      </Text>
                                    </If>
                                  </View>

                                  {/* Secondary agent metadata row */}
                                  <If when={showMetaRow()}>
                                    <View class="w-full flex-row items-center justify-between gap-1.5">
                                      <View class="flex-1 flex-row items-center gap-1.5">
                                        <If when={status() === "waiting_permission"}>
                                          <Text
                                            style={{
                                              fontSize: 11,
                                              color: colors.blocked,
                                              fontWeight: "500",
                                            }}
                                          >
                                            Needs approval
                                          </Text>
                                        </If>
                                        <If when={status() === "running"}>
                                          <Text
                                            style={{
                                              fontSize: 11,
                                              color: colors.working,
                                              fontWeight: "500",
                                            }}
                                          >
                                            Working…
                                          </Text>
                                        </If>
                                        <If when={status() === "failed"}>
                                          <Text style={{ fontSize: 11, color: colors.blocked }}>
                                            Failed
                                          </Text>
                                        </If>
                                        <If when={Boolean(workspace())}>
                                          <Text
                                            style={{
                                              fontSize: 11,
                                              color: colors.dim,
                                              numberOfLines: 1,
                                            }}
                                          >
                                            {workspace()}
                                          </Text>
                                        </If>
                                        <If when={showBranch()}>
                                          <View class="flex-row items-center gap-0.5">
                                            <Icon name="gitBranch" size={10} color={colors.dim} />
                                            <Text
                                              style={{
                                                fontSize: 11,
                                                color: colors.dim,
                                                numberOfLines: 1,
                                              }}
                                            >
                                              {item().branch}
                                            </Text>
                                          </View>
                                        </If>
                                      </View>

                                      <View class="flex-row items-center gap-1">
                                        <If when={hasDiff()}>
                                          <View class="flex-row items-center gap-1">
                                            <If when={diffAdded() > 0}>
                                              <Text style={{ fontSize: 10, color: colors.done }}>
                                                +{diffAdded()}
                                              </Text>
                                            </If>
                                            <If when={diffRemoved() > 0}>
                                              <Text style={{ fontSize: 10, color: colors.blocked }}>
                                                -{diffRemoved()}
                                              </Text>
                                            </If>
                                          </View>
                                        </If>
                                        <If when={Boolean(relTime())}>
                                          <Text style={{ fontSize: 10, color: colors.dim }}>
                                            {relTime()}
                                          </Text>
                                        </If>
                                      </View>
                                    </View>
                                  </If>
                                </Button>

                                {/* Overflow menu button */}
                                <Button
                                  variant="icon"
                                  class="w-6 h-6 rounded-md flex-row items-center justify-center"
                                  style={{
                                    backgroundColor: isMenuOpen()
                                      ? colors.hover
                                      : "transparent",
                                    opacity: isActive() || isMenuOpen() ? 1 : 0.45,
                                  }}
                                  hoverStyle={{
                                    backgroundColor: colors.hover,
                                    opacity: 1,
                                  }}
                                  onPress={() => toggleMenu(item().id)}
                                >
                                  <Icon
                                    name="dots"
                                    size={13}
                                    color={isActive() || isMenuOpen() ? colors.muted : colors.dim}
                                  />
                                </Button>
                              </View>
                            }
                          >
                            {/* Inline rename row */}
                            <View
                              class="w-full px-1.5 py-1 rounded-lg border flex-row items-center gap-1"
                              style={{
                                backgroundColor: colors.surface,
                                borderColor: colors.accent,
                              }}
                            >
                              <View class="flex-1">
                                <Input
                                  value={editingDraft()}
                                  autoFocus
                                  placeholder="Session title"
                                  class="w-full px-1.5 py-0.5 text-xs"
                                  style={{
                                    backgroundColor: "transparent",
                                    borderWidth: 0,
                                    color: colors.foreground,
                                  }}
                                  onChangeText={(t: string) => editingDraft.set(t)}
                                  onSubmit={() => commitRename(item().id)}
                                />
                              </View>
                              <Button
                                variant="icon"
                                class="w-5 h-5 rounded flex-row items-center justify-center"
                                onPress={() => commitRename(item().id)}
                              >
                                <Icon name="check" size={12} color={colors.accent} />
                              </Button>
                              <Button
                                variant="icon"
                                class="w-5 h-5 rounded flex-row items-center justify-center"
                                onPress={cancelRename}
                              >
                                <Icon name="close" size={12} color={colors.dim} />
                              </Button>
                            </View>
                          </If>

                          {/* Claude-style inline action popover */}
                          <If when={isMenuOpen() && !isEditing()}>
                            <View
                              class="mx-1 mb-1 p-1 rounded-lg border flex-col gap-0.5"
                              style={{
                                backgroundColor: colors.popover,
                                borderColor: colors.border,
                              }}
                            >
                              <Button
                                variant="ghost"
                                class="w-full h-7 px-2 rounded-md flex-row items-center justify-start gap-2"
                                onPress={() => startRename(item())}
                              >
                                <Icon name="pencil" size={13} color={colors.muted} />
                                <Text class="text-xs" style={{ color: colors.foreground }}>
                                  Rename
                                </Text>
                              </Button>
                              <View class="flex-row items-center gap-1">
                                <Button
                                  variant="ghost"
                                  class="flex-1 h-7 px-2 rounded-md flex-row items-center justify-start gap-2"
                                  style={{
                                    backgroundColor: isConfirmDelete()
                                      ? colors.selected
                                      : "transparent",
                                  }}
                                  onPress={() => handleDelete(item().id)}
                                >
                                  <Icon name="trash" size={13} color={colors.blocked} />
                                  <Text class="text-xs" style={{ color: colors.blocked }}>
                                    {isConfirmDelete() ? "Confirm delete" : "Delete"}
                                  </Text>
                                </Button>
                                <If when={isConfirmDelete()}>
                                  <Button
                                    variant="ghost"
                                    class="h-7 px-2 rounded-md flex-row items-center justify-center"
                                    onPress={() => confirmDeleteId.set(null)}
                                  >
                                    <Text class="text-xs" style={{ color: colors.dim }}>
                                      Cancel
                                    </Text>
                                  </Button>
                                </If>
                              </View>
                            </View>
                          </If>
                        </View>
                      );
                    }}
                  </Each>
                </View>
              )}
            </Each>
          </View>
        </If>
      </If>
    </View>
  );
}
