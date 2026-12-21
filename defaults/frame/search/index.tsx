import { host, mount, Scroll, signal, Text } from "nsh";
import {
  agent,
  filterSessionsByScope,
  theme,
  type Conversation,
  type SessionScope,
} from "ewe";
import { Button, Icon, Input, View } from "ewe/ui";

type SearchTab = "All" | "Artifacts" | "Sessions" | "Code" | "Projects" | "Scheduled";

type ProjectItem = {
  id: string;
  name: string;
  description?: string;
  workspace_path?: string | null;
};

type SearchResult = {
  id: string;
  kind: SearchTab;
  title: string;
  subtitle: string;
  onSelect: () => Promise<void>;
};

const TABS: SearchTab[] = ["All", "Artifacts", "Sessions", "Code", "Projects", "Scheduled"];

function SearchFrameMod() {
  const colors = theme();
  const query = signal("");
  const activeTab = signal<SearchTab>("All");
  const sessions = signal<Conversation[]>([]);
  const projects = signal<ProjectItem[]>([]);
  const activeLayout = signal<string>("main");

  // scope 隔离：studio 布局下只检索 studio 会话，其余（含未知布局）按 chat 处理
  const currentScope = (): SessionScope => (activeLayout() === "studio" ? "studio" : "chat");

  const close = () => host.call("v1.command.run", { name: "frame.close", args: {} });

  const refresh = async () => {
    try {
      const shellState = await host.call<any>("v1.state.get", {});
      if (typeof shellState?.active_layout === "string") {
        activeLayout.set(shellState.active_layout);
      }
    } catch {}
    try {
      const state = await agent.getActive();
      if (Array.isArray(state?.sessions)) sessions.set(state.sessions);
    } catch {}
    try {
      const list = await host.call<ProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(list)) projects.set(list);
    } catch {}
  };

  agent.onChange((state) => {
    if (Array.isArray(state?.sessions)) sessions.set(state.sessions);
  });
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) projects.set(list);
  });
  host.on("v1.state.changed", (s: any) => {
    if (typeof s?.active_layout === "string") activeLayout.set(s.active_layout);
  });

  const results = (): SearchResult[] => {
    const q = query().trim().toLowerCase();
    const tab = activeTab();
    const items: SearchResult[] = [];

    if (tab === "All" || tab === "Sessions") {
      for (const s of filterSessionsByScope(sessions(), currentScope())) {
        const title = s.title || s.id;
        const preview = s.messages?.[s.messages.length - 1]?.content || "";
        const haystack = `${title} ${preview}`.toLowerCase();
        if (!q || haystack.includes(q)) {
          items.push({
            id: `session:${s.id}`,
            kind: "Sessions",
            title,
            subtitle: preview.slice(0, 80),
            onSelect: async () => {
              await agent.setActive({ conversationId: s.id });
              await close();
            },
          });
        }
      }
    }

    if (tab === "All" || tab === "Projects") {
      for (const p of projects()) {
        const subtitle = p.workspace_path || p.description || "";
        const haystack = `${p.name} ${subtitle}`.toLowerCase();
        if (!q || haystack.includes(q)) {
          items.push({
            id: `project:${p.id}`,
            kind: "Projects",
            title: p.name,
            subtitle,
            onSelect: async () => {
              const params: {
                conversationId: null;
                projectId: string;
                scope: SessionScope;
              } = { conversationId: null, projectId: p.id, scope: currentScope() };
              await agent.setActive(params);
              await close();
            },
          });
        }
      }
    }

    return items;
  };

  const composeNew = async () => {
    const params: { conversationId: null; scope: SessionScope } = {
      conversationId: null,
      scope: currentScope(),
    };
    await agent.setActive(params);
    await close();
  };

  refresh();

  return (
    <View
      class="flex-1 flex-col"
      style={{
        backgroundColor: colors.popover,
      }}
    >
      {/* Header: Search input + close */}
      <View class="flex-row items-center justify-between px-4 pt-3.5 pb-2 gap-2">
        <Icon name="search" size={16} color={colors.dim} />
        <View class="flex-1">
          <Input
            value={query()}
            autoFocus
            placeholder="Search"
            onChangeText={(t: string) => query.set(t)}
            class="w-full text-sm py-1"
            style={{
              backgroundColor: "transparent",
              borderColor: "transparent",
              borderWidth: 0,
              color: colors.foreground,
            }}
          />
        </View>
        <Button variant="icon" onPress={close}>
          <Icon name="close" size={16} color={colors.muted} />
        </Button>
      </View>

      {/* Category tabs */}
      <View
        class="flex-row items-center px-4 pb-2.5 gap-1 border-b"
        style={{ borderColor: colors.border }}
      >
        {TABS.map((tab) => {
          const isActive = activeTab() === tab;
          return (
            <Button
              variant="ghost"
              class="px-2.5 py-1 rounded-md flex-row items-center justify-center"
              style={{
                backgroundColor: isActive ? colors.raised : "transparent",
              }}
              onPress={() => activeTab.set(tab)}
            >
              <Text
                class="text-xs font-medium"
                style={{ color: isActive ? colors.foreground : colors.muted }}
              >
                {tab}
              </Text>
            </Button>
          );
        })}
      </View>

      {/* Results body */}
      <Scroll class="flex-1">
        <View class="flex-1 flex-col p-3 gap-1">
          {results().length === 0 ? (
            <View class="flex-1 flex-col items-center justify-center py-12 gap-3">
              <Text class="text-sm" style={{ color: colors.muted }}>
                {activeTab() === "All" ? "No results found" : `No results in ${activeTab()}`}
              </Text>
              {activeTab() !== "All" ? (
                <Button variant="raised" label="Search all" onPress={() => activeTab.set("All")} />
              ) : null}
            </View>
          ) : (
            results().map((item) => (
              <Button
                variant="ghost"
                class="w-full px-3 py-2 rounded-lg flex-col items-start gap-0.5"
                onPress={item.onSelect}
              >
                <View class="w-full flex-row items-center justify-between gap-2">
                  <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                    {item.title}
                  </Text>
                  <Text class="text-xs" style={{ color: colors.dim }}>
                    {item.kind}
                  </Text>
                </View>
                {item.subtitle ? (
                  <Text class="text-xs line-clamp-1" style={{ color: colors.muted }}>
                    {item.subtitle}
                  </Text>
                ) : null}
              </Button>
            ))
          )}
        </View>
      </Scroll>

      {/* Footer keyboard hints */}
      <View
        class="flex-row items-center justify-between px-4 py-2.5 border-t"
        style={{ borderColor: colors.border }}
      >
        <Text class="text-xs" style={{ color: colors.dim }}>
          Close [Esc] · Change type [← →] · Filters [/]
        </Text>
        <Button variant="ghost" label="Compose [Tab]" onPress={composeNew} />
      </View>
    </View>
  );
}

mount(SearchFrameMod);
