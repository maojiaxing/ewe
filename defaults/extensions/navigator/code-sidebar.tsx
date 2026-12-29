import { Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import { theme, type Conversation } from "ewe";
import { Icon, type IconName } from "ewe/ui";
import type { ProjectItem } from "./chat-sidebar";

type StatusFilter = "all" | "running" | "waiting";
type GroupBy = "recent" | "repo";

export interface CodeSidebarProps {
  sessions: () => Conversation[];
  activeConversationId: () => string;
  activeSurface: () => string;
  projects: () => ProjectItem[];
  pendingInboxCount: () => number;
  totalRunningCount: () => number;
  connLabel: () => string;
  onNewSession: (projectId?: string | null) => void;
  onOpenSession: (id: string) => void;
  onOpenSessionDiff: (id: string) => void;
  onOpenSessionSubagents: (id: string) => void;
  onOpenSearch: () => void;
  onSelectSurface: (surface: string) => void;
  onToggleConcluded: (conv: Conversation) => void;
  onRenameSession: (id: string, title: string) => void;
  onDeleteSession: (id: string) => void;
  onStopAllActive: () => void;
}

function repoLabel(conv: Conversation, projects: ProjectItem[]): string {
  if (conv.project_id) {
    const p = projects.find((x) => x.id === conv.project_id);
    if (p) return p.name;
  }
  if (conv.cwd) {
    const parts = conv.cwd.replace(/\/+$/, "").split("/");
    return parts[parts.length - 1] || conv.cwd;
  }
  return "No workspace";
}

function envLabel(conv: Conversation): string {
  const m = conv.machine_id?.trim();
  if (!m || m === "local") return "Local";
  if (m.toLowerCase().includes("cloud")) return "Cloud";
  return `SSH · ${m}`;
}

function waitingCount(conv: Conversation): number {
  let n = conv.pending_permissions?.length ?? 0;
  for (const r of conv.subagent_runs ?? []) {
    n += r.pending_permissions?.length ?? 0;
  }
  return n;
}

function activeSubagentsCount(conv: Conversation): number {
  return (conv.subagent_runs ?? []).filter(
    (r) => r.state === "running" || r.state === "waiting_permission",
  ).length;
}

function isRunning(conv: Conversation): boolean {
  return (
    conv.turn_state === "running" ||
    conv.turn_state === "waiting_permission" ||
    activeSubagentsCount(conv) > 0
  );
}

export function CodeSidebar(props: CodeSidebarProps) {
  const colors = theme();
  const statusFilter = signal<StatusFilter>("all");
  const groupBy = signal<GroupBy>("recent");
  const archivedCollapsed = signal(true);
  const editingConvId = signal<string | null>(null);
  const editingTitle = signal("");

  const activeSessions = () => {
    let list = props.sessions().filter((s) => !s.concluded);
    const sf = statusFilter();
    if (sf === "running") list = list.filter(isRunning);
    else if (sf === "waiting") list = list.filter((s) => waitingCount(s) > 0 || s.turn_state === "waiting_permission");
    return list;
  };

  const archivedSessions = () => props.sessions().filter((s) => Boolean(s.concluded));

  const groupedActive = () => {
    const list = activeSessions();
    if (groupBy() === "recent") {
      return [{ key: "recent", label: "SESSIONS", items: list }];
    }
    const map = new Map<string, Conversation[]>();
    for (const c of list) {
      const k = repoLabel(c, props.projects());
      const arr = map.get(k) ?? [];
      arr.push(c);
      map.set(k, arr);
    }
    return Array.from(map.entries()).map(([label, items]) => ({
      key: `repo:${label}`,
      label,
      items,
    }));
  };

  const renderNavRow = (
    testId: string,
    icon: IconName,
    label: string,
    isActive: boolean,
    badgeCount: number,
    onPress: () => void,
  ) => (
    <Button
      testID={testId}
      class="w-full h-7 px-2 rounded-md flex-row items-center justify-between gap-2"
      style={{
        backgroundColor: isActive ? colors.selected : "transparent",
        color: colors.muted,
      }}
      hoverStyle={{ backgroundColor: colors.hover }}
      onPress={onPress}
    >
      <View class="flex-row items-center gap-2 min-w-0">
        <Icon name={icon} size={14} color={isActive ? colors.foreground : colors.muted} />
        <Text class="text-xs font-medium" style={{ color: isActive ? colors.foreground : colors.muted }}>
          {label}
        </Text>
      </View>
      <If when={badgeCount > 0}>
        <View
          class="px-1.5 py-0.5 rounded-full"
          style={{ backgroundColor: colors.blocked }}
        >
          <Text class="font-mono" style={{ fontSize: 10, color: colors.accent_foreground }}>
            {String(badgeCount)}
          </Text>
        </View>
      </If>
    </Button>
  );

  const renderSessionCard = (conv: () => Conversation) => {
    const isActive = () =>
      props.activeSurface() === "pane-chat" && props.activeConversationId() === conv().id;
    const waits = () => waitingCount(conv());
    const subCount = () => activeSubagentsCount(conv());
    const running = () => isRunning(conv());
    const hasDiff = () => (conv().diff_added ?? 0) > 0 || (conv().diff_removed ?? 0) > 0;
    const isEditing = () => editingConvId() === conv().id;

    const commitRename = () => {
      const next = editingTitle().trim();
      editingConvId.set(null);
      if (next) props.onRenameSession(conv().id, next);
    };

    return (
      <View
        testID={`code-nav-card-${conv().id}`}
        class="w-full rounded-lg border flex-col px-2 py-1.5 gap-1"
        style={{
          backgroundColor: isActive() ? colors.selected : colors.surface,
          borderColor: waits() > 0 ? colors.blocked : isActive() ? colors.accent : colors.border,
        }}
      >
        <If
          when={isEditing()}
          else={
            <>
              {/* Row 1: status dot + title + quick actions */}
              <View class="flex-row items-center justify-between gap-1">
                <Button
                  class="flex-1 min-w-0 flex-row items-center justify-start gap-1.5"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => props.onOpenSession(conv().id)}
                >
                  <View
                    class="rounded-full"
                    style={{
                      width: 6,
                      height: 6,
                      backgroundColor:
                        waits() > 0
                          ? colors.blocked
                          : running()
                            ? colors.working
                            : conv().turn_state === "completed"
                              ? colors.done
                              : colors.idle,
                    }}
                  />
                  <Text
                    class="text-xs font-medium flex-1"
                    numberOfLines={1}
                    style={{ color: colors.foreground }}
                  >
                    {conv().title || "Untitled session"}
                  </Text>
                </Button>
                <View class="flex-row items-center gap-0.5">
                  <Button
                    class="w-5 h-5"
                    style={{ backgroundColor: "transparent", color: colors.muted }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    accessibilityLabel={conv().concluded ? "Restore" : "Archive"}
                    onPress={() => props.onToggleConcluded(conv())}
                  >
                    <Icon name={conv().concluded ? "back" : "check"} size={11} color={colors.dim} />
                  </Button>
                  <Button
                    class="w-5 h-5"
                    style={{ backgroundColor: "transparent", color: colors.muted }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    accessibilityLabel="Rename"
                    onPress={() => {
                      editingConvId.set(conv().id);
                      editingTitle.set(conv().title || "");
                    }}
                  >
                    <Icon name="pencil" size={11} color={colors.dim} />
                  </Button>
                  <Button
                    class="w-5 h-5"
                    style={{ backgroundColor: "transparent", color: colors.muted }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    accessibilityLabel="Delete"
                    onPress={() => props.onDeleteSession(conv().id)}
                  >
                    <Icon name="trash" size={11} color={colors.dim} />
                  </Button>
                </View>
              </View>

              {/* Row 2: branch/worktree + env + +add -del */}
              <View class="flex-row items-center justify-between gap-1 flex-wrap pl-3">
                <View class="flex-row items-center gap-1.5 flex-wrap">
                  <If when={Boolean(conv().branch)}>
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.muted }}>
                      {`⎇ ${conv().branch}`}
                    </Text>
                  </If>
                  <Text class="font-mono" style={{ fontSize: 9.5, color: colors.dim }}>
                    {envLabel(conv())}
                  </Text>
                </View>
                <If when={hasDiff()}>
                  <Button
                    testID={`code-nav-diff-${conv().id}`}
                    class="px-1 py-0.5 rounded"
                    style={{ backgroundColor: "transparent", color: colors.muted }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => props.onOpenSessionDiff(conv().id)}
                  >
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.done }}>
                      {`+${conv().diff_added ?? 0} -${conv().diff_removed ?? 0}`}
                    </Text>
                  </Button>
                </If>
              </View>

              {/* Row 3: Priority status capsules */}
              <If when={waits() > 0 || subCount() > 0}>
                <View class="flex-row items-center gap-1.5 flex-wrap pl-3">
                  <If when={waits() > 0}>
                    <View
                      class="px-1.5 py-0.5 rounded-full"
                      style={{ backgroundColor: colors.blocked }}
                    >
                      <Text class="font-mono" style={{ fontSize: 9.5, color: colors.accent_foreground }}>
                        waits on you
                      </Text>
                    </View>
                  </If>
                  <If when={subCount() > 0}>
                    <Button
                      testID={`nav-subagents-${conv().id}`}
                      class="px-1.5 py-0.5 rounded-full border"
                      style={{
                        backgroundColor: colors.chrome,
                        borderColor: colors.border,
                        color: colors.muted,
                      }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => props.onOpenSessionSubagents(conv().id)}
                    >
                      <Text class="font-mono" style={{ fontSize: 9.5, color: colors.accent }}>
                        {`● ${subCount()} ${subCount() === 1 ? "agent" : "agents"}`}
                      </Text>
                    </Button>
                  </If>
                </View>
              </If>
            </>
          }
        >
          <View class="flex-row items-center gap-1">
            <Input
              autoFocus
              value={editingTitle()}
              class="flex-1 text-xs px-1.5 py-0.5 rounded border"
              style={{
                backgroundColor: colors.background,
                borderColor: colors.accent,
                color: colors.foreground,
                placeholderColor: colors.dim,
              }}
              onChange={(e) => editingTitle.set(e.value)}
              onSubmit={commitRename}
            />
            <Button
              class="w-7 h-7 rounded-md flex-row items-center justify-center"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={commitRename}
            >
              <Icon name="check" size={12} color={colors.accent} />
            </Button>
          </View>
        </If>
      </View>
    );
  };

  return (
    <View
      testID="code-sidebar"
      class="flex-1 flex-col border-r min-h-0"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* Top engineering nav (NO @ewe, NO System) */}
      <View
        class="flex-col px-2 pt-1.5 pb-1.5 gap-0.5 border-b"
        style={{ borderColor: colors.border }}
      >
        <Button
          testID="nav-new-session"
          class="w-full h-8 px-2 rounded-md flex-row items-center justify-start gap-2"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => props.onNewSession(null)}
        >
          <Icon name="plus" size={15} color={colors.accent} />
          <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
            New session
          </Text>
        </Button>

        {renderNavRow("nav-search", "search", "Search", false, 0, props.onOpenSearch)}

        {renderNavRow(
          "nav-inbox",
          "inbox",
          "Inbox",
          props.activeSurface() === "pane-review",
          props.pendingInboxCount(),
          () => props.onSelectSurface("pane-review"),
        )}

        {renderNavRow(
          "nav-tasks",
          "scheduled",
          "Tasks",
          props.activeSurface() === "pane-tasks",
          0,
          () => props.onSelectSurface("pane-tasks"),
        )}
      </View>

      {/* Status filter & Grouping controls */}
      <View
        class="flex-row items-center justify-between px-2 py-1.5 border-b gap-1"
        style={{ borderColor: colors.border }}
      >
        <View class="flex-row items-center gap-0.5">
          {(["all", "running", "waiting"] as StatusFilter[]).map((sf) => (
            <Button
              testID={`code-filter-${sf}`}
              class="px-1.5 py-0.5 rounded"
              style={{
                backgroundColor: statusFilter() === sf ? colors.selected : "transparent",
                color: colors.muted,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => statusFilter.set(sf)}
            >
              <Text
                class="font-mono"
                style={{
                  fontSize: 10,
                  color: statusFilter() === sf ? colors.foreground : colors.muted,
                }}
              >
                {sf === "all" ? "All" : sf === "running" ? "Run" : "Wait"}
              </Text>
            </Button>
          ))}
        </View>
        <Button
          testID="code-group-toggle"
          class="px-1.5 py-0.5 rounded border"
          style={{
            backgroundColor: "transparent",
            color: colors.muted,
            borderColor: colors.border,
          }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => groupBy.set(groupBy() === "recent" ? "repo" : "recent")}
        >
          <Text class="font-mono" style={{ fontSize: 9.5, color: colors.muted }}>
            {groupBy() === "recent" ? "By Time" : "By Repo"}
          </Text>
        </Button>
      </View>

      {/* Parallel session list */}
      <Scroll class="flex-1">
        <View class="flex-col p-2 gap-2.5">
          <Each of={groupedActive()} key={(g) => g.key}>
            {(group) => (
              <View class="flex-col gap-1">
                <Text
                  class="font-mono px-1"
                  style={{ fontSize: 10, fontWeight: "600", color: colors.dim }}
                >
                  {`${group().label} · ${group().items.length}`}
                </Text>
                <Each of={group().items} key={(s) => s.id}>
                  {(conv) => renderSessionCard(conv)}
                </Each>
              </View>
            )}
          </Each>
          <If when={activeSessions().length === 0}>
            <Text class="text-xs px-1 py-2" style={{ color: colors.dim }}>
              暂无匹配的 Code 会话。
            </Text>
          </If>
        </View>
      </Scroll>

      {/* Bottom sticky Archived + Connection + Stop */}
      <View
        class="flex-col border-t px-2 py-1.5 gap-1"
        style={{ borderColor: colors.border, backgroundColor: colors.surface }}
      >
        <If when={archivedSessions().length > 0}>
          <Button
            testID="code-archived-toggle"
            class="w-full flex-row items-center justify-between px-1 py-0.5"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => archivedCollapsed.set(!archivedCollapsed())}
          >
            <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
              {`${archivedCollapsed() ? "▸" : "▾"} ARCHIVED · ${archivedSessions().length}`}
            </Text>
          </Button>
          <If when={!archivedCollapsed()}>
            <Scroll style={{ maxHeight: 130 }}>
              <View class="flex-col gap-1 pb-1">
                <Each of={archivedSessions()} key={(s) => s.id}>
                  {(conv) => renderSessionCard(conv)}
                </Each>
              </View>
            </Scroll>
          </If>
        </If>

        <View class="flex-row items-center justify-between px-1 pt-0.5">
          <Text class="font-mono" style={{ fontSize: 10, color: colors.muted }}>
            {`● ${props.connLabel()}`}
          </Text>
          <If when={props.totalRunningCount() > 0}>
            <Button
              testID="code-stop-all"
              class="px-1.5 py-0.5 rounded flex-row items-center gap-1"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={props.onStopAllActive}
            >
              <Icon name="stop" size={10} color={colors.blocked} />
              <Text class="font-mono" style={{ fontSize: 10, color: colors.blocked }}>
                {`Stop (${props.totalRunningCount()})`}
              </Text>
            </Button>
          </If>
        </View>
      </View>
    </View>
  );
}
