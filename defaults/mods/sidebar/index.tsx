import { host, mount, Scroll, signal, Text, View } from "nsh";
import { theme, themeMeta } from "ewe";
import { Button, Icon, type IconName, Input } from "ewe/ui";

type SessionSummary = {
  id: string;
  title?: string;
  project_id?: string | null;
  messages: { id: string; role: string; content: string }[];
};

type ProjectItem = {
  id: string;
  name: string;
  workspace_path?: string | null;
};

type NavSection = "chat" | "projects" | "artifacts" | "scheduled" | "plugins";

function SidebarMod() {
  const colors = theme();
  const mode = signal<"chat" | "code">("chat");
  const activeNav = signal<NavSection>("chat");
  const recentsOpen = signal(true);
  const sessions = signal<SessionSummary[]>([]);
  const activeConversationId = signal<string>("");
  const projects = signal<ProjectItem[]>([]);
  const newProjectName = signal("");

  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  const applyAgentState = (payload: any) => {
    if (!payload) return;
    if (typeof payload.activeConversationId === "string") {
      activeConversationId.set(payload.activeConversationId);
    }
    if (Array.isArray(payload.sessions)) {
      sessions.set(payload.sessions);
    }
  };

  const refresh = async () => {
    try {
      const state = await host.call<any>("v1.agent.active.get", {});
      applyAgentState(state);
    } catch {}
    try {
      const list = await host.call<ProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(list)) projects.set(list);
    } catch {}
  };

  host.on("v1.agent.changed", applyAgentState);
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) projects.set(list);
  });

  const startNewSession = async () => {
    activeNav.set("chat");
    const state = await host.call<any>("v1.agent.active.set", { conversationId: null });
    applyAgentState(state);
  };

  const openSession = async (id: string) => {
    activeNav.set("chat");
    const state = await host.call<any>("v1.agent.active.set", { conversationId: id });
    applyAgentState(state);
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
            onPress={() => run("layout.toggle", { id: "sidebar" })}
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
          variant="raised"
          class="w-full h-9 px-2.5 mb-1 rounded-lg border flex-row items-center justify-start gap-2.5"
          onPress={startNewSession}
        >
          <Icon name="plus" size={16} color={colors.foreground} />
          <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
            New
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
      {activeNav() === "projects" ? (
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
      ) : null}

      {/* Recents */}
      <Scroll class="flex-1">
        <View class="flex-col px-3 pt-3.5 pb-2.5 gap-1">
          <Button
            variant="ghost"
            class="px-1 py-0.5 rounded-md flex-row items-center justify-start gap-1"
            onPress={() => recentsOpen.update((v) => !v)}
          >
            <Text class="text-xs" style={{ color: colors.dim }}>
              Recents
            </Text>
            <Icon
              name={recentsOpen() ? "chevronDown" : "chevronRight"}
              size={13}
              color={colors.dim}
            />
          </Button>
          <Button
            variant="ghost"
            class="px-1 py-0.5 rounded-md flex-row items-center justify-start"
            onPress={() => run("frame.open", { screen: "search" })}
          >
            <Text class="text-xs" style={{ color: colors.muted }}>
              View all
            </Text>
          </Button>
          {recentsOpen() ? (
            sessions().length === 0 ? (
              <Text class="text-xs mt-2 px-1" style={{ color: colors.dim }}>
                Sessions you start will show up here.
              </Text>
            ) : (
              <View class="flex-col gap-0.5 mt-1.5">
                {sessions().map((item) => {
                  const isActive = activeConversationId() === item.id;
                  return (
                    <Button
                      variant="ghost"
                      class="w-full h-8 px-2 rounded-md flex-row items-center justify-start"
                      style={{
                        backgroundColor: isActive ? colors.raised : "transparent",
                      }}
                      onPress={() => openSession(item.id)}
                    >
                      <Text
                        class="text-xs"
                        style={{
                          color: isActive ? colors.foreground : colors.muted,
                          numberOfLines: 1,
                        }}
                      >
                        {item.title || item.id}
                      </Text>
                    </Button>
                  );
                })}
              </View>
            )
          ) : null}
        </View>
      </Scroll>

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
            style={{ backgroundColor: "#2e8b7d" }}
          >
            <Text class="text-xs font-semibold" style={{ color: "#ffffff" }}>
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

mount(SidebarMod);
