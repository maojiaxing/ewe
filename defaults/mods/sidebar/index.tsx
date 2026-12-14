import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme } from "ewe";
import { Input } from "ewe/ui";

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

type NavSection = "chat" | "search" | "projects" | "artifacts" | "scheduled" | "plugins";

function SidebarMod() {
  const colors = theme();
  const mode = signal<"chat" | "code">("chat");
  const activeNav = signal<NavSection>("chat");
  const recentsOpen = signal(true);
  const searchQuery = signal("");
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

  const filteredSessions = () => {
    const q = searchQuery().trim().toLowerCase();
    const list = sessions();
    if (!q) return list;
    return list.filter((s) => (s.title || s.id).toLowerCase().includes(q));
  };

  refresh();

  return (
    <View
      className="flex-1 flex-col border-r"
      style={{
        backgroundColor: () => colors.chrome,
        borderColor: () => colors.border,
      }}
    >
      {/* Top utility bar */}
      <View className="flex-row items-center justify-between px-2.5 pt-2.5 pb-1.5 gap-1">
        <View className="flex-row items-center gap-1">
          <Button label="≡" onPress={() => run("frame.open", { screen: "palette" })} />
          <Button label="◫" onPress={() => run("layout.toggle", { id: "sidebar" })} />
        </View>
        <View
          className="flex-row items-center rounded-lg p-0.5 border"
          style={{
            backgroundColor: () => colors.surface,
            borderColor: () => colors.border,
          }}
        >
          <Button
            label="Chat"
            onPress={() => mode.set("chat")}
          />
          <Button
            label="</>"
            onPress={() => mode.set("code")}
          />
        </View>
      </View>

      {/* Primary navigation */}
      <View className="flex-col px-2 py-1 gap-1">
        <Button label="+ New" onPress={startNewSession} />
        <Button
          label="Search"
          onPress={() => activeNav.set(activeNav() === "search" ? "chat" : "search")}
        />
        <Button
          label="Projects"
          onPress={() => activeNav.set(activeNav() === "projects" ? "chat" : "projects")}
        />
        <Button label="Artifacts" onPress={() => activeNav.set("artifacts")} />
        <Button label="Scheduled" onPress={() => activeNav.set("scheduled")} />
        <Button label="Plugins" onPress={() => activeNav.set("plugins")} />
      </View>

      {/* Inline Search / Projects panel */}
      {() =>
        activeNav() === "search" ? (
          <View className="px-3 py-1.5">
            <Input
              value={() => searchQuery()}
              placeholder="Search sessions..."
              onChangeText={(t: string) => searchQuery.set(t)}
            />
          </View>
        ) : activeNav() === "projects" ? (
          <View className="flex-col px-3 py-2 gap-1.5">
            <Text className="text-xs font-semibold" style={{ color: () => colors.muted }}>
              Projects ({() => projects().length})
            </Text>
            <Input
              value={() => newProjectName()}
              placeholder="New project name..."
              onChangeText={(t: string) => newProjectName.set(t)}
              onSubmit={addQuickProject}
            />
            <Button label="+ Create" onPress={addQuickProject} />
          </View>
        ) : null
      }

      {/* Recents */}
      <View className="flex-1 flex-col px-3 pt-3 gap-1.5">
        <Button
          label={() => (recentsOpen() ? "Recents ⌄" : "Recents ›")}
          onPress={() => recentsOpen.update((v) => !v)}
        />
        <Text className="text-xs" style={{ color: () => colors.muted }}>
          View all
        </Text>
        {() => {
          if (!recentsOpen()) return null;
          const items = filteredSessions();
          if (items.length === 0) {
            return (
              <Text className="text-xs mt-1" style={{ color: () => colors.dim }}>
                Sessions you start will show up here.
              </Text>
            );
          }
          return (
            <View className="flex-col gap-1 mt-1">
              {items.map((item) => (
                <Button
                  label={item.title || item.id}
                  onPress={() => openSession(item.id)}
                />
              ))}
            </View>
          );
        }}
      </View>

      {/* Bottom account / settings footer */}
      <View
        className="flex-row items-center justify-between px-3 py-2.5 border-t"
        style={{ borderColor: () => colors.border }}
      >
        <Button
          label="ewe"
          onPress={() => run("frame.open", { screen: "settings" })}
        />
        <Button
          label="Theme"
          onPress={() => run("theme.toggle", {})}
        />
      </View>
    </View>
  );
}

mount(SidebarMod);
