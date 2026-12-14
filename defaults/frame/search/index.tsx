import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme } from "ewe";
import { Input } from "ewe/ui";

type SearchTab = "All" | "Artifacts" | "Sessions" | "Code" | "Projects" | "Scheduled";

type SessionItem = {
  id: string;
  title?: string;
  project_id?: string | null;
  messages: { id: string; role: string; content: string }[];
};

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
  const sessions = signal<SessionItem[]>([]);
  const projects = signal<ProjectItem[]>([]);

  const close = () => host.call("v1.command.run", { name: "frame.close", args: {} });

  const refresh = async () => {
    try {
      const state = await host.call<any>("v1.agent.active.get", {});
      if (Array.isArray(state?.sessions)) sessions.set(state.sessions);
    } catch {}
    try {
      const list = await host.call<ProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(list)) projects.set(list);
    } catch {}
  };

  host.on("v1.agent.changed", (state: any) => {
    if (Array.isArray(state?.sessions)) sessions.set(state.sessions);
  });
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) projects.set(list);
  });

  const results = (): SearchResult[] => {
    const q = query().trim().toLowerCase();
    const tab = activeTab();
    const items: SearchResult[] = [];

    if (tab === "All" || tab === "Sessions") {
      for (const s of sessions()) {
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
              await host.call("v1.agent.active.set", { conversationId: s.id });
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
              await host.call("v1.agent.active.set", { conversationId: null, projectId: p.id });
              await close();
            },
          });
        }
      }
    }

    return items;
  };

  const composeNew = async () => {
    await host.call("v1.agent.active.set", { conversationId: null });
    await close();
  };

  refresh();

  return (
    <View
      className="flex-1 flex-col rounded-2xl border"
      style={{
        backgroundColor: () => colors.popover,
        borderColor: () => colors.border,
      }}
    >
      {/* Header: Search input + close */}
      <View className="flex-row items-center justify-between px-4 pt-3.5 pb-2 gap-2">
        <View className="flex-1">
          <Input
            value={() => query()}
            placeholder="Search"
            onChangeText={(t: string) => query.set(t)}
            style={{
              backgroundColor: () => colors.popover,
              borderColor: () => colors.popover,
              color: () => colors.foreground,
            }}
          />
        </View>
        <Button label="×" onPress={close} />
      </View>

      {/* Category tabs */}
      <View
        className="flex-row items-center px-4 pb-3 gap-1.5 border-b"
        style={{ borderColor: () => colors.border }}
      >
        {TABS.map((tab) => (
          <Button label={tab} onPress={() => activeTab.set(tab)} />
        ))}
      </View>

      {/* Results body */}
      <View className="flex-1 flex-col p-4 gap-2">
        {() => {
          const list = results();
          if (list.length === 0) {
            return (
              <View className="flex-1 flex-col items-center justify-center gap-3">
                <Text className="text-sm" style={{ color: () => colors.muted }}>
                  {activeTab() === "All" ? "No results found" : `No results in ${activeTab()}`}
                </Text>
                {activeTab() !== "All" ? (
                  <Button label="Search all" onPress={() => activeTab.set("All")} />
                ) : null}
              </View>
            );
          }
          return (
            <View className="flex-col gap-1.5">
              {list.map((item) => (
                <Button
                  label={`${item.title}${item.subtitle ? ` · ${item.subtitle}` : ""}`}
                  onPress={item.onSelect}
                />
              ))}
            </View>
          );
        }}
      </View>

      {/* Footer keyboard hints */}
      <View
        className="flex-row items-center justify-between px-4 py-2.5 border-t"
        style={{ borderColor: () => colors.border }}
      >
        <Text className="text-xs" style={{ color: () => colors.dim }}>
          Close [Esc] · Change type [← →] · Filters [/]
        </Text>
        <Button label="Compose [Tab]" onPress={composeNew} />
      </View>
    </View>
  );
}

mount(SearchFrameMod);
