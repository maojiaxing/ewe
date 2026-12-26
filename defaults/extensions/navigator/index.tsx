import { Scroll, signal, Text } from "nsh";
import {
  agent,
  call,
  filterSessionsByScope,
  onCleanup,
  onHostEvent,
  theme,
  themeMeta,
  usePanelProps,
  workspace,
  type AgentState,
  type Conversation,
} from "ewe";
import { Button, Icon, type IconName, Input, Popover, TitleBarRegion, View } from "ewe/ui";

interface ProjectItem {
  id: string;
  name: string;
  description?: string;
  workspace_path?: string | null;
}

interface ConnectionInfo {
  mode?: string;
  connection_mode?: string | null;
  endpoint?: string;
}

function countPendingApprovals(sessions: Conversation[]): number {
  let total = 0;
  for (const s of sessions) {
    total += s.pending_permissions?.length ?? 0;
    for (const run of s.subagent_runs ?? []) {
      total += run.pending_permissions?.length ?? 0;
    }
  }
  return total;
}

function threadWaitingCount(conv: Conversation): number {
  let total = conv.pending_permissions?.length ?? 0;
  for (const run of conv.subagent_runs ?? []) {
    total += run.pending_permissions?.length ?? 0;
  }
  return total;
}

function threadActiveSubagents(conv: Conversation): number {
  return (conv.subagent_runs ?? []).filter(
    (r) => r.state === "running" || r.state === "waiting_permission",
  ).length;
}

function isThreadRunning(conv: Conversation): boolean {
  return (
    conv.turn_state === "running" ||
    conv.turn_state === "waiting_permission" ||
    threadActiveSubagents(conv) > 0
  );
}

export default function Navigator() {
  const colors = theme();
  const params = usePanelProps<{ primaryStackId?: string; sideSlotId?: string }>();
  const primaryStackId = () =>
    typeof params.primaryStackId === "string" ? params.primaryStackId : "workspace-primary";
  const sideSlotId = () =>
    typeof params.sideSlotId === "string" ? params.sideSlotId : "workspace-side";

  const sessions = signal<Conversation[]>(agent.sessions());
  const activeConversationId = signal<string>(agent.activeConversationId());
  const activeSurface = signal<string>("pane-chat");
  const projects = signal<ProjectItem[]>([]);
  const connection = signal<ConnectionInfo>({});
  const collapsedGroups = signal<Record<string, boolean>>({});
  const creatingProject = signal(false);
  const newProjectName = signal("");
  const newProjectPath = signal("");
  const editingConvId = signal<string | null>(null);
  const editingTitle = signal("");
  const menuOpen = signal(false);
  let disposed = false;

  const run = (name: string, args: Record<string, unknown> = {}) =>
    call("v1.command.run", { name, args }).catch(() => {});

  const selectSurface = (blockId: string) => {
    activeSurface.set(blockId);
    void run("stack.select", { stackId: primaryStackId(), blockId });
  };

  const applyAgentState = (payload: AgentState) => {
    if (disposed || !payload) return;
    if (typeof payload.activeConversationId === "string") {
      activeConversationId.set(payload.activeConversationId);
    }
    if (Array.isArray(payload.sessions)) {
      sessions.set(payload.sessions);
    }
  };

  const applyShellState = (st: any) => {
    if (disposed) return;
    const surface = st?.active_stacks?.[primaryStackId()];
    if (typeof surface === "string" && surface) {
      activeSurface.set(surface);
    }
  };

  const refresh = async () => {
    try {
      const state = await agent.getActive();
      applyAgentState(state);
    } catch {}
    try {
      const st = await call<any>("v1.state.get", {});
      applyShellState(st);
    } catch {}
    try {
      const list = await call<ProjectItem[]>("v1.projects.list", {});
      if (!disposed && Array.isArray(list)) projects.set(list);
    } catch {}
    try {
      const conn = await call<ConnectionInfo>("v1.connection.get", {});
      if (!disposed && conn) connection.set(conn);
    } catch {}
  };

  const offAgent = agent.onChange(applyAgentState);
  onHostEvent("v1.state.changed", applyShellState);
  onHostEvent("v1.projects.changed", (list: any) => {
    if (!disposed && Array.isArray(list)) projects.set(list);
  });
  onHostEvent("v1.connection.changed", (conn: any) => {
    if (!disposed && conn) connection.set(conn);
  });
  onCleanup(() => {
    disposed = true;
    offAgent();
  });

  const mode = () => workspace.mode();
  const scopedSessions = () => filterSessionsByScope(sessions(), mode());
  const pendingInboxCount = () => countPendingApprovals(sessions());
  const totalRunningCount = () => sessions().filter(isThreadRunning).length;

  const startNewSession = async (projectId?: string | null) => {
    selectSurface("pane-chat");
    const st = await agent.setActive({
      conversationId: null,
      projectId: projectId ?? null,
      scope: mode(),
      threadType: projectId ? "project" : "chat",
    });
    applyAgentState(st);
  };

  const openEweThread = async () => {
    selectSurface("pane-chat");
    const existing = sessions().find(
      (s) =>
        s.thread_type === "ewe" ||
        (typeof s.active_bot_tag === "string" && s.active_bot_tag.toLowerCase() === "ewe"),
    );
    const st = existing
      ? await agent.setActive({ conversationId: existing.id })
      : await agent.setActive({
          conversationId: null,
          scope: "studio",
          threadType: "ewe",
          botTag: "ewe",
        });
    applyAgentState(st);
  };

  const openSession = async (id: string) => {
    selectSurface("pane-chat");
    const st = await agent.setActive({ conversationId: id });
    applyAgentState(st);
  };

  const openSessionSubagents = async (id: string) => {
    await openSession(id);
    await workspace.openPanel({ slot: sideSlotId(), panelId: "subagent-pane" });
  };

  const toggleConcluded = async (conv: Conversation) => {
    await agent.update({ conversationId: conv.id, concluded: !conv.concluded });
  };

  const saveRename = async (id: string) => {
    const next = editingTitle().trim();
    editingConvId.set(null);
    if (!next) return;
    await agent.update({ conversationId: id, title: next });
  };

  const deleteSession = async (id: string) => {
    await agent.delete(id);
  };

  const stopAllActive = async () => {
    const running = sessions().filter(
      (s) => s.turn_state === "running" || s.turn_state === "waiting_permission",
    );
    for (const s of running) {
      await agent.cancel({ conversationId: s.id }).catch(() => {});
    }
  };

  const createProject = async () => {
    const name = newProjectName().trim();
    if (!name) return;
    const id = `proj-${Date.now()}`;
    await call("v1.projects.upsert", {
      id,
      name,
      workspace_path: newProjectPath().trim() || null,
      description: "",
      instructions: "",
    });
    newProjectName.set("");
    newProjectPath.set("");
    creatingProject.set(false);
    await refresh();
  };

  const toggleGroup = (groupKey: string) => {
    collapsedGroups.update((prev) => ({ ...prev, [groupKey]: !prev[groupKey] }));
  };

  const chatGroups = () => {
    const list = scopedSessions();
    const groups: Array<{
      key: string;
      label: string;
      projectId: string | null;
      items: Conversation[];
    }> = [];
    for (const p of projects()) {
      const items = list.filter((s) => s.project_id === p.id);
      groups.push({ key: `proj:${p.id}`, label: p.name, projectId: p.id, items });
    }
    const projectIds = new Set(projects().map((p) => p.id));
    const general = list.filter((s) => !s.project_id || !projectIds.has(s.project_id));
    groups.push({ key: "general", label: "Threads", projectId: null, items: general });
    return groups;
  };

  const studioGroups = () => {
    const list = scopedSessions();
    const inFlight = list.filter((s) => !s.concluded);
    const concluded = list.filter((s) => Boolean(s.concluded));
    return [
      { key: "in-flight", label: "IN FLIGHT", items: inFlight },
      { key: "concluded", label: "CONCLUDED", items: concluded },
    ];
  };

  const connLabel = () => {
    const c = connection();
    if (c.connection_mode === "cloud") return "cloud";
    if (c.mode && c.mode !== "local_only") return "worker";
    return "local";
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
      variant="ghost"
      testID={testId}
      class="w-full h-7 px-2 rounded-md flex-row items-center justify-between gap-2"
      style={{
        backgroundColor: isActive ? colors.hover : "transparent",
      }}
      onPress={onPress}
    >
      <View class="flex-row items-center gap-2 flex-1">
        <Icon name={icon} size={14} color={isActive ? colors.foreground : colors.muted} />
        <Text
          class="text-xs font-medium"
          style={{ color: isActive ? colors.foreground : colors.muted }}
        >
          {label}
        </Text>
      </View>
      <If when={badgeCount > 0}>
        <View class="px-1.5 py-0.5 rounded-full" style={{ backgroundColor: colors.working }}>
          <Text
            class="font-mono"
            style={{ fontSize: 10, fontWeight: "600", color: colors.accent_foreground }}
          >
            {String(badgeCount)}
          </Text>
        </View>
      </If>
    </Button>
  );

  const renderThreadRow = (conv: () => Conversation) => {
    const isSel = () =>
      activeSurface() === "pane-chat" && activeConversationId() === conv().id;
    const waiting = () => threadWaitingCount(conv());
    const subCount = () => threadActiveSubagents(conv());
    const isEditing = () => editingConvId() === conv().id;

    return (
      <View
        testID={`nav-thread-${conv().id}`}
        class="w-full flex-col rounded-md"
        style={{
          backgroundColor: isSel() ? colors.surface : "transparent",
        }}
      >
        <If
          when={isEditing()}
          else={
            <View class="w-full flex-row items-center px-2 py-1 gap-1.5">
              <Button
                variant="ghost"
                class="flex-1 flex-row items-center gap-1.5 py-0.5"
                onPress={() => void openSession(conv().id)}
              >
                <If when={conv().turn_state === "running"}>
                  <View
                    class="w-1.5 h-1.5 rounded-full"
                    style={{ backgroundColor: colors.accent }}
                  />
                </If>
                <Text
                  class="text-xs flex-1"
                  numberOfLines={1}
                  style={{
                    color: isSel() ? colors.foreground : colors.muted,
                    fontWeight: isSel() ? "500" : "400",
                  }}
                >
                  {conv().title?.trim() || conv().id}
                </Text>
              </Button>

              <If when={waiting() > 0}>
                <Button
                  variant="ghost"
                  class="px-1.5 py-0.5 rounded-full"
                  style={{ backgroundColor: colors.working }}
                  onPress={() => void openSession(conv().id)}
                >
                  <Text
                    style={{
                      fontSize: 10,
                      fontWeight: "600",
                      color: colors.accent_foreground,
                    }}
                  >
                    waits on you
                  </Text>
                </Button>
              </If>

              <If when={waiting() === 0 && subCount() > 0}>
                <Button
                  variant="ghost"
                  testID={`nav-subagents-${conv().id}`}
                  class="px-1.5 py-0.5 rounded-full border"
                  style={{
                    backgroundColor: colors.chrome,
                    borderColor: colors.border,
                  }}
                  onPress={() => void openSessionSubagents(conv().id)}
                >
                  <Text class="font-mono" style={{ fontSize: 10, color: colors.accent }}>
                    {`● ${subCount()} ${subCount() === 1 ? "agent" : "agents"}`}
                  </Text>
                </Button>
              </If>

              <If when={mode() === "studio"}>
                <Button
                  variant="icon"
                  class="w-5 h-5"
                  onPress={() => void toggleConcluded(conv())}
                >
                  <Icon name={conv().concluded ? "back" : "check"} size={11} color={colors.dim} />
                </Button>
              </If>
              <Button
                variant="icon"
                class="w-5 h-5"
                onPress={() => {
                  editingConvId.set(conv().id);
                  editingTitle.set(conv().title || "");
                }}
              >
                <Icon name="pencil" size={11} color={colors.dim} />
              </Button>
              <Button
                variant="icon"
                class="w-5 h-5"
                onPress={() => void deleteSession(conv().id)}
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
              }}
              onChangeText={(t: string) => editingTitle.set(t)}
              onSubmit={() => void saveRename(conv().id)}
            />
            <Button variant="icon" onPress={() => void saveRename(conv().id)}>
              <Icon name="check" size={12} color={colors.accent} />
            </Button>
          </View>
        </If>
      </View>
    );
  };

  void refresh();

  return (
    <View
      testID="navigator"
      class="flex-1 flex-col border-r"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* Full-bleed left-segment 40px TitleBarRegion (§3.5) */}
      <TitleBarRegion inset="left" class="justify-between px-2">
        <Button
          testID="nav-collapse"
          variant="icon"
          accessibilityLabel="折叠导航栏"
          onPress={() => void run("layout.toggle", { id: params.blockId })}
        >
          <Icon name="sidebar" size={16} color={colors.muted} />
        </Button>

        <Popover
          open={menuOpen()}
          onOpenChange={(next) => menuOpen.set(next)}
          placement="bottom"
          align="start"
          offset={4}
          popupStyle={{ width: 196 }}
          trigger={
            <View
              testID="nav-menu-trigger"
              accessibilityLabel="会话菜单"
              desktop={{ windowDrag: false }}
              class="w-7 h-7 rounded-md items-center justify-center"
            >
              <Icon name="dots" size={16} color={colors.muted} />
            </View>
          }
        >
          <View testID="nav-menu" class="flex-col gap-1">
            <Button
              testID="nav-menu-new-session"
              variant="ghost"
              label="新建会话"
              onPress={() => {
                menuOpen.set(false);
                void startNewSession(null);
              }}
            />
            <Button
              testID="nav-theme-toggle"
              variant="ghost"
              label={themeMeta().is_dark ? "切换到浅色主题" : "切换到深色主题"}
              onPress={() => {
                menuOpen.set(false);
                void run("theme.toggle", {});
              }}
            />
            <Button
              testID="nav-menu-settings"
              variant="ghost"
              label="设置"
              onPress={() => {
                menuOpen.set(false);
                void run("frame.open", { screen: "settings" });
              }}
            />
          </View>
        </Popover>
      </TitleBarRegion>

      <View
        class="flex-col px-2 pt-1 pb-1.5 gap-0.5 border-b"
        style={{ borderColor: colors.border }}
      >
        <Button
          variant="ghost"
          testID="nav-new-session"
          class="w-full h-8 px-2 rounded-md flex-row items-center justify-start gap-2"
          onPress={() => void startNewSession(null)}
        >
          <View
            class="w-4 h-4 rounded-full items-center justify-center"
            style={{ backgroundColor: colors.accent }}
          >
            <Icon name="plus" size={11} color={colors.accent_foreground} />
          </View>
          <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
            New
          </Text>
        </Button>

        {renderNavRow("nav-search", "search", "Search", false, 0, () => {
          void run("frame.open", { screen: "search" });
        })}

        <If when={mode() === "studio"}>
          {renderNavRow("nav-ewe", "spark", "@ewe", false, 0, () => {
            void openEweThread();
          })}
        </If>

        {renderNavRow(
          "nav-inbox",
          "inbox",
          "Inbox",
          activeSurface() === "pane-review",
          pendingInboxCount(),
          () => selectSurface("pane-review"),
        )}

        {renderNavRow(
          "nav-tasks",
          "scheduled",
          "Tasks",
          activeSurface() === "pane-tasks",
          0,
          () => selectSurface("pane-tasks"),
        )}

        {renderNavRow(
          "nav-system",
          "cpu",
          "System",
          activeSurface() === "pane-system",
          0,
          () => selectSurface("pane-system"),
        )}
      </View>

      <View class="flex-col px-2 pt-2 pb-1 gap-1.5">
        <View class="flex-row items-center justify-between px-1">
          <Text
            class="font-mono"
            style={{ fontSize: 10.5, fontWeight: "600", color: colors.dim }}
          >
            {mode() === "studio" ? "STUDIO THREADS" : "PROJECTS & THREADS"}
          </Text>
          <Button
            variant="ghost"
            testID="nav-new-project"
            class="px-1.5 py-0.5 rounded flex-row items-center gap-1"
            onPress={() => creatingProject.set(!creatingProject())}
          >
            <Icon name="plus" size={11} color={colors.accent} />
            <Text class="text-xs" style={{ color: colors.accent }}>
              New Project
            </Text>
          </Button>
        </View>

        <If when={creatingProject()}>
          <View
            class="flex-col gap-1.5 p-2 rounded-lg border"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
            }}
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
              }}
              onChangeText={(t: string) => newProjectName.set(t)}
              onSubmit={() => void createProject()}
            />
            <Input
              value={newProjectPath()}
              placeholder="Workspace path (optional)"
              class="px-2 py-1 rounded border text-xs font-mono"
              style={{
                backgroundColor: colors.background,
                borderColor: colors.border,
                color: colors.foreground,
              }}
              onChangeText={(t: string) => newProjectPath.set(t)}
              onSubmit={() => void createProject()}
            />
            <View class="flex-row items-center justify-end gap-1.5">
              <Button variant="ghost" class="px-2 py-1" onPress={() => creatingProject.set(false)}>
                <Text class="text-xs" style={{ color: colors.muted }}>
                  Cancel
                </Text>
              </Button>
              <Button
                variant="accent"
                class="px-2.5 py-1 rounded-md"
                onPress={() => void createProject()}
              >
                <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                  Create
                </Text>
              </Button>
            </View>
          </View>
        </If>
      </View>

      <Scroll class="flex-1">
        <View class="flex-col px-1.5 pb-3 gap-2">
          <If
            when={mode() === "studio"}
            else={
              <Each of={chatGroups()} key={(g) => g.key}>
                {(group) => {
                  const collapsed = () => Boolean(collapsedGroups()[group().key]);
                  return (
                    <View class="flex-col gap-0.5">
                      <View class="flex-row items-center justify-between px-1.5 py-1">
                        <Button
                          variant="ghost"
                          class="flex-1 flex-row items-center gap-1"
                          onPress={() => toggleGroup(group().key)}
                        >
                          <Icon
                            name={collapsed() ? "chevronRight" : "chevronDown"}
                            size={11}
                            color={colors.dim}
                          />
                          <Text
                            class="text-xs font-medium"
                            numberOfLines={1}
                            style={{ color: colors.muted }}
                          >
                            {group().label}
                          </Text>
                          <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                            {String(group().items.length)}
                          </Text>
                        </Button>
                        <If when={group().projectId !== null}>
                          <Button
                            variant="icon"
                            class="w-5 h-5"
                            onPress={() => void startNewSession(group().projectId)}
                          >
                            <Icon name="plus" size={11} color={colors.dim} />
                          </Button>
                        </If>
                      </View>
                      <If when={!collapsed()}>
                        <View class="flex-col gap-0.5 pl-1">
                          <Each of={group().items} key={(s) => s.id}>
                            {(conv) => renderThreadRow(conv)}
                          </Each>
                        </View>
                      </If>
                    </View>
                  );
                }}
              </Each>
            }
          >
            <Each of={studioGroups()} key={(g) => g.key}>
              {(group) => {
                const collapsed = () => Boolean(collapsedGroups()[group().key]);
                return (
                  <View class="flex-col gap-0.5">
                    <Button
                      variant="ghost"
                      class="w-full flex-row items-center justify-between px-1.5 py-1"
                      onPress={() => toggleGroup(group().key)}
                    >
                      <View class="flex-row items-center gap-1">
                        <Icon
                          name={collapsed() ? "chevronRight" : "chevronDown"}
                          size={11}
                          color={colors.dim}
                        />
                        <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                          {group().label}
                        </Text>
                      </View>
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                        {String(group().items.length)}
                      </Text>
                    </Button>
                    <If when={!collapsed()}>
                      <View class="flex-col gap-0.5 pl-1">
                        <Each of={group().items} key={(s) => s.id}>
                          {(conv) => renderThreadRow(conv)}
                        </Each>
                      </View>
                    </If>
                  </View>
                );
              }}
            </Each>
          </If>
        </View>
      </Scroll>

      <View
        testID="navigator-footer"
        class="h-9 px-2.5 flex-row items-center justify-between border-t gap-2"
        style={{ borderColor: colors.border }}
      >
        <View class="flex-row items-center gap-2">
          <View class="flex-row items-center gap-1">
            <View class="w-1.5 h-1.5 rounded-full" style={{ backgroundColor: colors.done }} />
            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.muted }}>
              {connLabel()}
            </Text>
          </View>
          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
            {`${totalRunningCount()} active`}
          </Text>
        </View>

        <View class="flex-row items-center gap-1">
          <If when={totalRunningCount() > 0}>
            <Button
              variant="icon"
              testID="nav-stop-all"
              class="w-6 h-6 rounded"
              onPress={() => void stopAllActive()}
            >
              <Icon name="stop" size={11} color={colors.blocked} />
            </Button>
          </If>
          <Button
            variant="icon"
            testID="nav-settings-btn"
            class="w-6 h-6 rounded"
            onPress={() => void run("frame.open", { screen: "settings" })}
          >
            <Icon name="sliders" size={13} color={colors.muted} />
          </Button>
        </View>
      </View>
    </View>
  );
}
