import { Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import { theme, type Conversation } from "ewe";
import { Icon, type IconName } from "ewe/ui";

export interface ProjectItem {
  id: string;
  name: string;
  description?: string;
  workspace_path?: string | null;
}

export interface ChatSidebarProps {
  sessions: () => Conversation[];
  activeConversationId: () => string;
  activeSurface: () => string;
  projects: () => ProjectItem[];
  pinnedIds: () => string[];
  onTogglePin: (id: string) => void;
  onNewChat: (projectId?: string | null) => void;
  onOpenSession: (id: string) => void;
  onOpenSearch: () => void;
  onOpenLibrary: () => void;
  onRenameSession: (id: string, title: string) => void;
  onHandoffToCode: (conv: Conversation) => void;
  onDeleteSession: (id: string) => void;
  onCreateProject: (name: string, path: string) => Promise<void>;
}

function recencyBucket(ts?: number): "Today" | "Yesterday" | "Last 7 days" | "Older" {
  if (!ts || ts <= 0) return "Today";
  const now = Date.now();
  const diffMs = Math.max(0, now - ts);
  const day = 86_400_000;
  if (diffMs < day) return "Today";
  if (diffMs < 2 * day) return "Yesterday";
  if (diffMs < 7 * day) return "Last 7 days";
  return "Older";
}

export function ChatSidebar(props: ChatSidebarProps) {
  const colors = theme();
  const filterQuery = signal("");
  const projectsCollapsed = signal(false);
  const creatingProject = signal(false);
  const newProjectName = signal("");
  const editingConvId = signal<string | null>(null);
  const editingTitle = signal("");

  const filteredSessions = () => {
    const q = filterQuery().trim().toLowerCase();
    const list = props.sessions();
    if (!q) return list;
    return list.filter((s) => (s.title || s.id).toLowerCase().includes(q));
  };

  const pinnedSessions = () => {
    const set = new Set(props.pinnedIds());
    return filteredSessions().filter((s) => set.has(s.id));
  };

  const recentGroups = () => {
    const pinnedSet = new Set(props.pinnedIds());
    const unpinned = filteredSessions().filter((s) => !pinnedSet.has(s.id));
    const buckets: Record<string, Conversation[]> = {
      Today: [],
      Yesterday: [],
      "Last 7 days": [],
      Older: [],
    };
    for (const conv of unpinned) {
      buckets[recencyBucket(conv.updated_at)].push(conv);
    }
    return (["Today", "Yesterday", "Last 7 days", "Older"] as const)
      .map((label) => ({ label, items: buckets[label] }))
      .filter((g) => g.items.length > 0);
  };

  const renderNavRow = (
    testId: string,
    icon: IconName,
    label: string,
    isActive: boolean,
    onPress: () => void,
  ) => (
    <Button
      testID={testId}
      class="w-full h-8 px-2.5 rounded-lg flex-row items-center justify-start gap-2"
      style={{
        backgroundColor: isActive ? colors.selected : "transparent",
        color: colors.muted,
      }}
      hoverStyle={{ backgroundColor: colors.hover }}
      onPress={onPress}
    >
      <Icon name={icon} size={15} color={isActive ? colors.foreground : colors.muted} />
      <Text
        class="text-xs font-medium"
        style={{ color: isActive ? colors.foreground : colors.muted }}
      >
        {label}
      </Text>
    </Button>
  );

  const renderChatRow = (conv: () => Conversation) => {
    const isActive = () =>
      props.activeSurface() === "pane-chat" && props.activeConversationId() === conv().id;
    const isEditing = () => editingConvId() === conv().id;
    const isPinned = () => props.pinnedIds().includes(conv().id);
    const isRunning = () =>
      conv().turn_state === "running" || conv().turn_state === "waiting_permission";

    const commitRename = () => {
      const next = editingTitle().trim();
      editingConvId.set(null);
      if (next) props.onRenameSession(conv().id, next);
    };

    return (
      <View
        testID={`chat-nav-row-${conv().id}`}
        class="w-full rounded-lg flex-col"
        style={{
          backgroundColor: isActive() ? colors.selected : "transparent",
        }}
      >
        <If
          when={isEditing()}
          else={
            <View class="w-full flex-row items-center gap-1 px-2 py-1.5">
              <Button
                class="flex-1 min-w-0 flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => props.onOpenSession(conv().id)}
              >
                <If when={isRunning()}>
                  <View
                    class="rounded-full"
                    style={{
                      width: 6,
                      height: 6,
                      backgroundColor:
                        conv().turn_state === "waiting_permission"
                          ? colors.blocked
                          : colors.working,
                    }}
                  />
                </If>
                <Text
                  class="text-xs flex-1"
                  numberOfLines={1}
                  style={{
                    color: isActive() ? colors.foreground : colors.muted,
                    fontWeight: isActive() ? "500" : "400",
                  }}
                >
                  {conv().title || "Untitled chat"}
                </Text>
              </Button>
              <Button
                class="w-5 h-5"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                accessibilityLabel={isPinned() ? "Unpin" : "Pin"}
                onPress={() => props.onTogglePin(conv().id)}
              >
                <Icon name="spark" size={11} color={isPinned() ? colors.accent : colors.dim} />
              </Button>
              <Button
                class="w-5 h-5"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                testID={`chat-handoff-${conv().id}`}
                accessibilityLabel="在 Code 中落地"
                onPress={() => props.onHandoffToCode(conv())}
              >
                <Icon name="codeMode" size={11} color={colors.dim} />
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
          }
        >
          <View class="flex-row items-center gap-1 px-2 py-1">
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
      testID="chat-sidebar"
      class="flex-1 flex-col border-r min-h-0"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* Top clean Claude Chat navigation */}
      <View
        class="flex-col px-2 pt-1.5 pb-2 gap-0.5 border-b"
        style={{ borderColor: colors.border }}
      >
        <Button
          testID="nav-new-session"
          class="w-full h-8 px-2.5 rounded-lg flex-row items-center justify-start gap-2"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => props.onNewChat(null)}
        >
          <Icon name="squarePen" size={15} color={colors.accent} />
          <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
            New chat
          </Text>
        </Button>

        {renderNavRow("nav-search", "search", "Search", false, props.onOpenSearch)}

        {renderNavRow(
          "nav-projects-toggle",
          "projects",
          "Projects",
          false,
          () => projectsCollapsed.set(!projectsCollapsed()),
        )}

        {renderNavRow(
          "nav-library",
          "artifacts",
          "Library / Artifacts",
          props.activeSurface() === "pane-library",
          props.onOpenLibrary,
        )}
      </View>

      {/* Light filter bar */}
      <View class="px-2.5 pt-2 pb-1">
        <Input
          testID="chat-sidebar-filter"
          value={filterQuery()}
          placeholder="Filter chats..."
          class="w-full text-xs px-2.5 py-1 rounded-lg border"
          style={{
            backgroundColor: colors.input,
            borderColor: colors.border,
            color: colors.foreground,
            placeholderColor: colors.dim,
          }}
          onChange={(e) => filterQuery.set(e.value)}
        />
      </View>

      <Scroll class="flex-1">
        <View class="flex-col px-2 pb-4 gap-3">
          {/* PINNED */}
          <If when={pinnedSessions().length > 0}>
            <View class="flex-col gap-0.5">
              <Text
                class="font-mono px-2 py-1"
                style={{ fontSize: 10, fontWeight: "600", color: colors.dim }}
              >
                PINNED
              </Text>
              <Each of={pinnedSessions()} key={(s) => s.id}>
                {(conv) => renderChatRow(conv)}
              </Each>
            </View>
          </If>

          {/* PROJECTS */}
          <If when={!projectsCollapsed()}>
            <View class="flex-col gap-1">
              <View class="flex-row items-center justify-between px-2 py-0.5">
                <Text
                  class="font-mono"
                  style={{ fontSize: 10, fontWeight: "600", color: colors.dim }}
                >
                  PROJECTS
                </Text>
                <Button
                  testID="nav-new-project"
                  class="w-5 h-5"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  accessibilityLabel="New Project"
                  onPress={() => creatingProject.set(!creatingProject())}
                >
                  <Icon name="plus" size={12} color={colors.accent} />
                </Button>
              </View>

              <If when={creatingProject()}>
                <View
                  class="flex-col gap-1.5 p-2 rounded-lg border"
                  style={{ backgroundColor: colors.surface, borderColor: colors.border }}
                >
                  <Input
                    autoFocus
                    value={newProjectName()}
                    placeholder="Project name..."
                    class="px-2 py-1 rounded border text-xs"
                    style={{
                      backgroundColor: colors.background,
                      borderColor: colors.border,
                      color: colors.foreground,
                      placeholderColor: colors.dim,
                    }}
                    onChange={(e) => newProjectName.set(e.value)}
                    onSubmit={async () => {
                      const n = newProjectName().trim();
                      if (!n) return;
                      await props.onCreateProject(n, "");
                      newProjectName.set("");
                      creatingProject.set(false);
                    }}
                  />
                  <View class="flex-row justify-end gap-1">
                    <Button
                      class="px-2 py-0.5"
                      style={{ backgroundColor: "transparent", color: colors.muted }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => creatingProject.set(false)}
                    >
                      <Text class="text-xs" style={{ color: colors.muted }}>Cancel</Text>
                    </Button>
                    <Button
                      class="px-2 py-0.5 rounded"
                      style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                      hoverStyle={{ opacity: 0.9 }}
                      onPress={async () => {
                        const n = newProjectName().trim();
                        if (!n) return;
                        await props.onCreateProject(n, "");
                        newProjectName.set("");
                        creatingProject.set(false);
                      }}
                    >
                      <Text class="text-xs" style={{ color: colors.accent_foreground }}>Create</Text>
                    </Button>
                  </View>
                </View>
              </If>

              <Each of={props.projects()} key={(p) => p.id}>
                {(proj) => {
                  const count = () =>
                    props.sessions().filter((s) => s.project_id === proj().id).length;
                  return (
                    <View class="flex-row items-center justify-between px-2 py-1 rounded-md">
                      <View class="flex-row items-center gap-1.5 min-w-0 flex-1">
                        <Icon name="projects" size={12} color={colors.muted} />
                        <Text
                          class="text-xs flex-1"
                          numberOfLines={1}
                          style={{ color: colors.foreground }}
                        >
                          {proj().name}
                        </Text>
                        <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                          {String(count())}
                        </Text>
                      </View>
                      <Button
                        testID={`nav-new-session-${proj().id}`}
                        class="w-5 h-5"
                        style={{ backgroundColor: "transparent", color: colors.muted }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        accessibilityLabel={`New chat in ${proj().name}`}
                        onPress={() => props.onNewChat(proj().id)}
                      >
                        <Icon name="plus" size={11} color={colors.dim} />
                      </Button>
                    </View>
                  );
                }}
              </Each>
            </View>
          </If>

          {/* RECENTS */}
          <View class="flex-col gap-2">
            <Each of={recentGroups()} key={(g) => g.label}>
              {(group) => (
                <View class="flex-col gap-0.5">
                  <Text
                    class="font-mono px-2 py-0.5"
                    style={{ fontSize: 10, fontWeight: "600", color: colors.dim }}
                  >
                    {group().label.toUpperCase()}
                  </Text>
                  <Each of={group().items} key={(s) => s.id}>
                    {(conv) => renderChatRow(conv)}
                  </Each>
                </View>
              )}
            </Each>
            <If when={filteredSessions().length === 0}>
              <Text class="text-xs px-2 py-3" style={{ color: colors.dim }}>
                暂无对话，点击上方 New chat 开始思考。
              </Text>
            </If>
          </View>
        </View>
      </Scroll>
    </View>
  );
}
