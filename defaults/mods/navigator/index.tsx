import { host, mount, Scroll, signal, Text } from "nsh";
import { agent, filterSessionsByScope, isStudioSession, theme, themeMeta, type AgentState, type Conversation } from "ewe";
import { Button, Icon, type IconName, Input, View } from "ewe/ui";
import { SessionRail, type NavigatorProjectItem } from "./session-rail";
import { StudioSidebar } from "./studio-sidebar";

type NavSection = "chat" | "projects" | "artifacts" | "scheduled" | "plugins";

function NavigatorMod() {
  const params = (host.params ?? {}) as Record<string, unknown>;
  if (params.variant === "studio") {
    return <StudioSidebar />;
  }

  const colors = theme();
  const mode = signal<"chat" | "code">("chat");
  const activeNav = signal<NavSection>("chat");
  const activeLayout = signal<string>("");
  const sessions = signal<Conversation[]>([]);
  const activeConversationId = signal<string>("");
  const activeConversation = signal<Conversation | null>(null);
  const chatSessions = () =>
    filterSessionsByScope(sessions(), "chat").filter((s) => !s.parent_conversation_id);
  let agentStateReady = false;
  let scopeSwitchInFlight = false;
  let lastScopeAttempt = "";
  const projects = signal<NavigatorProjectItem[]>([]);
  const newProjectName = signal("");

  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  // 仅已知布局与当前 AgentState 都就绪后纠偏；相同失败状态不重试，避免重入循环。
  const enforceChatScope = () => {
    if (!agentStateReady || !activeLayout() || activeLayout() === "studio") return;
    const conv = activeConversation();
    if (!conv || !isStudioSession(conv, sessions())) {
      lastScopeAttempt = "";
      return;
    }
    const key = `${activeLayout()}|${conv.id}`;
    if (scopeSwitchInFlight || lastScopeAttempt === key) return;
    lastScopeAttempt = key;
    scopeSwitchInFlight = true;
    void agent.setActive({ conversationId: chatSessions()[0]?.id ?? null, scope: "chat" })
      .then(applyAgentState)
      .catch(() => {})
      .finally(() => {
        scopeSwitchInFlight = false;
        enforceChatScope();
      });
  };

  const applyShellState = (state: any) => {
    if (typeof state?.active_layout !== "string") return;
    if (activeLayout() !== state.active_layout) lastScopeAttempt = "";
    activeLayout.set(state.active_layout);
    enforceChatScope();
  };

  const applyAgentState = (payload: AgentState) => {
    if (!payload) return;
    if (typeof payload.activeConversationId === "string") {
      activeConversationId.set(payload.activeConversationId);
    }
    if (Array.isArray(payload.sessions)) {
      sessions.set(payload.sessions);
    }
    const nextConv =
      payload.conversation ??
      (Array.isArray(payload.sessions)
        ? payload.sessions.find((s) => s.id === payload.activeConversationId) ?? null
        : null);
    activeConversation.set(nextConv);
    agentStateReady = true;
    enforceChatScope();
  };

  const refresh = async () => {
    try {
      const state = await agent.getActive();
      applyAgentState(state);
    } catch {}
    try {
      const shellState = await host.call<any>("v1.state.get", {});
      applyShellState(shellState);
    } catch {}
    try {
      const list = await host.call<NavigatorProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(list)) projects.set(list);
    } catch {}
  };

  agent.onChange(applyAgentState);
  host.on("v1.state.changed", applyShellState);
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) projects.set(list);
  });

  const startNewSession = async () => {
    activeNav.set("chat");
    const state = await agent.setActive({ conversationId: null, scope: "chat" });
    applyAgentState(state);
  };

  const openSession = async (id: string) => {
    activeNav.set("chat");
    const state = await agent.setActive({ conversationId: id });
    applyAgentState(state);
  };

  const renameSession = async (id: string, title: string) => {
    const res = await agent.update({ conversationId: id, title });
    if (Array.isArray(res?.sessions)) {
      sessions.set(res.sessions);
    }
  };

  const deleteSession = async (id: string) => {
    const res = await agent.delete(id);
    if (res) {
      applyAgentState({
        activeConversationId: res.activeConversationId,
        conversation: res.conversation,
        sessions: res.sessions,
      });
    }
  };

  const addQuickProject = async () => {
    const name = newProjectName().trim();
    if (!name) return;
    const id = `proj-${Date.now()}`;
    await host.call("v1.projects.upsert", {
      id,
      name,
      description: "",
      instructions: "",
    });
    newProjectName.set("");
    await refresh();
  };

  const renderNavRow = (
    icon: IconName,
    label: string,
    isActive: boolean,
    onPress: () => void,
  ) => (
    <Button
      variant="ghost"
      class="w-full h-8 px-2.5 rounded-lg flex-row items-center justify-start gap-2.5"
      style={{
        backgroundColor: isActive ? colors.hover : "transparent",
      }}
      onPress={onPress}
    >
      <Icon
        name={icon}
        size={15}
        color={isActive ? colors.foreground : colors.muted}
      />
      <Text
        class="text-sm"
        style={{ color: isActive ? colors.foreground : colors.muted }}
      >
        {label}
      </Text>
    </Button>
  );

  refresh();

  return (
    <View
      class="flex-1 flex-col border-r"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* Top utility bar */}
      <View class="flex-row items-center justify-between px-2.5 pt-2.5 pb-2 gap-1.5">
        <View class="flex-row items-center gap-0.5">
          <Button
            variant="icon"
            onPress={() => run("frame.open", { screen: "palette" })}
          >
            <Icon name="menu" size={16} color={colors.muted} />
          </Button>
          <Button
            variant="icon"
            onPress={() => run("layout.toggle", { id: "navigator" })}
          >
            <Icon name="sidebar" size={16} color={colors.muted} />
          </Button>
        </View>
        <View
          class="flex-row items-center rounded-lg p-0.5 border gap-0.5"
          style={{
            backgroundColor: colors.surface,
            borderColor: colors.border,
          }}
        >
          <Button
            variant="ghost"
            class="w-7 h-6 rounded-md flex-row items-center justify-center"
            style={{
              backgroundColor: mode() === "chat" ? colors.popover : "transparent",
            }}
            onPress={() => mode.set("chat")}
          >
            <Icon
              name="chatMode"
              size={15}
              color={mode() === "chat" ? colors.foreground : colors.dim}
            />
          </Button>
          <Button
            variant="ghost"
            class="w-7 h-6 rounded-md flex-row items-center justify-center"
            style={{
              backgroundColor: mode() === "code" ? colors.popover : "transparent",
            }}
            onPress={() => mode.set("code")}
          >
            <Icon
              name="codeMode"
              size={15}
              color={mode() === "code" ? colors.foreground : colors.dim}
            />
          </Button>
        </View>
      </View>

      {/* Primary navigation */}
      <View class="flex-col px-2 pt-1 pb-1.5 gap-0.5">
        <Button
          variant="ghost"
          class="w-full h-9 px-2 mb-1 rounded-lg flex-row items-center justify-start gap-2.5"
          onPress={startNewSession}
        >
          <View
            class="w-5 h-5 rounded-full items-center justify-center"
            style={{ backgroundColor: colors.accent }}
          >
            <Icon name="plus" size={12} color={colors.accent_foreground} />
          </View>
          <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
            {mode() === "code" ? "New session" : "New chat"}
          </Text>
        </Button>

        {renderNavRow("search", "Search", false, () => run("frame.open", { screen: "search" }))}
        {renderNavRow("projects", "Projects", activeNav() === "projects", () =>
          activeNav.set(activeNav() === "projects" ? "chat" : "projects"),
        )}
        {renderNavRow("artifacts", "Artifacts", activeNav() === "artifacts", () =>
          activeNav.set("artifacts"),
        )}
        {renderNavRow("scheduled", "Scheduled", activeNav() === "scheduled", () =>
          activeNav.set("scheduled"),
        )}
        {renderNavRow("plugins", "Plugins", activeNav() === "plugins", () =>
          activeNav.set("plugins"),
        )}
      </View>

      {/* Inline Projects panel */}
      <If when={activeNav() === "projects"}>
        <View
          class="flex-col px-2.5 py-2 gap-1.5 border-b"
          style={{ borderColor: colors.border }}
        >
          <Text class="text-xs font-medium" style={{ color: colors.dim }}>
            Projects ({projects().length})
          </Text>
          <Input
            value={newProjectName()}
            placeholder="New project name..."
            class="px-2.5 py-1.5 rounded-lg border text-xs"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
              color: colors.foreground,
            }}
            onChangeText={(t: string) => newProjectName.set(t)}
            onSubmit={addQuickProject}
          />
          <Button
            variant="raised"
            class="px-2.5 py-1 rounded-md border flex-row items-center justify-center"
            label="+ Create"
            onPress={addQuickProject}
          />
        </View>
      </If>

      {/* Session rail */}
      <Scroll class="flex-1">
        <SessionRail
          sessions={chatSessions}
          activeConversationId={activeConversationId}
          mode={mode}
          projects={projects}
          onSelect={openSession}
          onRename={renameSession}
          onDelete={deleteSession}
          onViewAll={() => run("frame.open", { screen: "search" })}
        />
      </Scroll>

      {/* Layout switcher (Main / Studio) */}
      <View
        testID="navigator-layout-switcher"
        class="px-2.5 py-2 border-t"
        style={{ borderColor: colors.border }}
      >
        <View
          class="flex-row items-center rounded-lg p-0.5 border gap-0.5"
          style={{
            backgroundColor: colors.surface,
            borderColor: colors.border,
          }}
        >
          <Button
            variant="ghost"
            testID="navigator-layout-main"
            class="flex-1 h-6 rounded-md flex-row items-center justify-center"
            style={{
              backgroundColor: activeLayout() === "main" ? colors.popover : "transparent",
            }}
            onPress={() => run("layout.switch", { name: "main" })}
          >
            <Text
              class="text-xs font-medium"
              style={{ color: activeLayout() === "main" ? colors.foreground : colors.muted }}
            >
              Main
            </Text>
          </Button>
          <Button
            variant="ghost"
            testID="navigator-layout-studio"
            class="flex-1 h-6 rounded-md flex-row items-center justify-center"
            style={{
              backgroundColor: activeLayout() === "studio" ? colors.popover : "transparent",
            }}
            onPress={() => run("layout.switch", { name: "studio" })}
          >
            <Text
              class="text-xs font-medium"
              style={{ color: activeLayout() === "studio" ? colors.foreground : colors.muted }}
            >
              Studio
            </Text>
          </Button>
        </View>
      </View>

      {/* Bottom account / settings footer */}
      <View
        class="flex-row items-center justify-between px-2.5 py-2 border-t gap-1"
        style={{ borderColor: colors.border }}
      >
        <Button
          variant="ghost"
          class="flex-1 px-1.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
          onPress={() => run("frame.open", { screen: "settings" })}
        >
          <View
            class="w-5 h-5 rounded-full items-center justify-center"
            style={{ backgroundColor: colors.ansi6 }}
          >
            <Text class="text-xs font-semibold" style={{ color: colors.accent_foreground }}>
              E
            </Text>
          </View>
          <Text class="text-sm" style={{ color: colors.foreground }}>
            ewe
          </Text>
        </Button>
        <Button
          variant="icon"
          onPress={() => run("theme.toggle", {})}
        >
          <Icon
            name={themeMeta().is_dark ? "sun" : "moon"}
            size={15}
            color={colors.muted}
          />
        </Button>
      </View>
    </View>
  );
}

mount(NavigatorMod);
