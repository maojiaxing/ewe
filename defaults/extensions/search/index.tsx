import { Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import {
  agent,
  call,
  filterSessionsByScope,
  onCleanup,
  onHostEvent,
  theme,
  workspace,
  type Conversation,
  type SessionScope,
} from "ewe";
import { Icon } from "ewe/ui";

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

export default function SearchFrame() {
  const colors = theme();
  const query = signal("");
  const activeTab = signal<SearchTab>("All");
  const sessions = signal<Conversation[]>(agent.sessions());
  const projects = signal<ProjectItem[]>([]);
  let disposed = false;

  const currentScope = (): SessionScope => workspace.mode();

  const close = () => call("v1.command.run", { name: "frame.close", args: {} });

  const refresh = async () => {
    try {
      const state = await agent.getActive();
      if (!disposed && Array.isArray(state?.sessions)) sessions.set(state.sessions);
    } catch {}
    try {
      const list = await call<ProjectItem[]>("v1.projects.list", {});
      if (!disposed && Array.isArray(list)) projects.set(list);
    } catch {}
  };

  const offAgent = agent.onChange((state) => {
    if (!disposed && Array.isArray(state?.sessions)) sessions.set(state.sessions);
  });
  onHostEvent("v1.projects.changed", (list: any) => {
    if (!disposed && Array.isArray(list)) projects.set(list);
  });
  onCleanup(() => {
    disposed = true;
    offAgent();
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
    await agent.setActive({ conversationId: null, scope: currentScope() });
    await close();
  };

  void refresh();

  return (
    <View
      testID="search-frame"
      class="flex-1 flex-col"
      style={{ backgroundColor: colors.popover }}
    >
      <View class="flex-row items-center justify-between px-4 pt-3.5 pb-2 gap-2">
        <Icon name="search" size={16} color={colors.dim} />
        <View class="flex-1">
          <Input
            testID="search-input"
            value={query()}
            autoFocus
            placeholder="Search"
            onChange={(e) => query.set(e.value)}
            class="w-full text-sm py-1"
            style={{
              backgroundColor: "transparent",
              borderColor: "transparent",
              borderWidth: 0,
              color: colors.foreground,
              placeholderColor: colors.dim,
            }}
          />
        </View>
        <Button
          testID="search-close"
          class="w-7 h-7 rounded-md flex-row items-center justify-center"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => void close()}
        >
          <Icon name="close" size={16} color={colors.muted} />
        </Button>
      </View>

      <View
        class="flex-row items-center px-4 pb-2.5 gap-1 border-b"
        style={{ borderColor: colors.border }}
      >
        {TABS.map((tab) => {
          const isActive = activeTab() === tab;
          return (
            <Button
              class="px-2.5 py-1 rounded-md flex-row items-center justify-center"
              style={{
                backgroundColor: isActive ? colors.raised : "transparent",
                color: colors.muted,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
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

      <Scroll class="flex-1">
        <View class="flex-1 flex-col p-3 gap-1">
          {results().length === 0 ? (
            <View class="flex-1 flex-col items-center justify-center py-12 gap-3">
              <Text class="text-sm" style={{ color: colors.muted }}>
                {activeTab() === "All" ? "No results found" : `No results in ${activeTab()}`}
              </Text>
              {activeTab() !== "All" ? (
                <Button
                  class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                  style={{
                    backgroundColor: colors.raised,
                    borderColor: colors.border,
                    color: colors.foreground,
                  }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => activeTab.set("All")}
                >
                  <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                    Search all
                  </Text>
                </Button>
              ) : null}
            </View>
          ) : (
            results().map((item) => (
              <Button
                class="w-full px-3 py-2 rounded-lg flex-col items-start gap-0.5"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => void item.onSelect()}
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

      <View
        class="flex-row items-center justify-between px-4 py-2.5 border-t"
        style={{ borderColor: colors.border }}
      >
        <Text class="text-xs" style={{ color: colors.dim }}>
          Close [Esc] · Change type [← →] · Filters [/]
        </Text>
        <Button
          class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => void composeNew()}
        >
          <Text class="text-xs font-medium" style={{ color: colors.muted }}>
            Compose [Tab]
          </Text>
        </Button>
      </View>
    </View>
  );
}
