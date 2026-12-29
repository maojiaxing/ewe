import { Scroll, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { agent, call, theme, usePanelProps, workspace } from "ewe";
import { Icon } from "ewe/ui";

interface ArtifactSummary {
  id: string;
  conversationId: string;
  title: string;
  kind: string;
  version: number;
  updatedAt: number;
}

interface ArtifactFull extends ArtifactSummary {
  content: string;
}

type KindFilter = "all" | "markdown" | "html" | "svg" | "code";

export default function LibraryView() {
  const colors = theme();
  const params = usePanelProps<{ primaryStackId?: string }>();
  const primaryStackId = () =>
    typeof params.primaryStackId === "string" ? params.primaryStackId : "workspace-primary";

  const items = signal<ArtifactSummary[]>([]);
  const filter = signal<KindFilter>("all");
  const selected = signal<ArtifactFull | null>(null);
  const loading = signal(false);

  const loadList = async () => {
    loading.set(true);
    try {
      const res = await call<any>("v1.artifacts.list", {});
      if (Array.isArray(res?.items)) {
        items.set(res.items);
      }
    } catch {
      items.set([]);
    } finally {
      loading.set(false);
    }
  };

  const openArtifact = async (item: ArtifactSummary) => {
    try {
      const full = await call<ArtifactFull>("v1.artifacts.get", {
        conversationId: item.conversationId,
        artifactId: item.id,
      });
      selected.set(full);
    } catch {}
  };

  const deleteArtifact = async (item: ArtifactSummary) => {
    await call("v1.artifacts.delete", {
      conversationId: item.conversationId,
      artifactId: item.id,
    }).catch(() => {});
    if (selected()?.id === item.id) selected.set(null);
    await loadList();
  };

  const openSourceChat = async (convId: string) => {
    await agent.setActive({ conversationId: convId, scope: "chat" }).catch(() => {});
    await call("v1.command.run", {
      name: "stack.select",
      args: { stackId: primaryStackId(), blockId: "pane-chat" },
    }).catch(() => {});
    await workspace
      .openPanel({ slot: "workspace-side", panelId: "toolbox", payload: { tab: "artifacts" } })
      .catch(() => {});
  };

  const filtered = () => {
    const f = filter();
    if (f === "all") return items();
    return items().filter((a) => a.kind === f);
  };

  void loadList();

  return (
    <View
      testID="pane-library"
      class="flex-1 flex-col min-w-0 min-h-0"
      style={{ backgroundColor: colors.background }}
    >
      <View
        class="flex-row items-center justify-between px-4 py-2.5 border-b"
        style={{ borderColor: colors.border, backgroundColor: colors.chrome }}
      >
        <View class="flex-row items-center gap-2">
          <Icon name="artifacts" size={16} color={colors.accent} />
          <Text class="text-sm font-semibold" style={{ color: colors.foreground }}>
            Library / Artifacts
          </Text>
          <Text class="font-mono text-xs" style={{ color: colors.dim }}>
            {String(items().length)}
          </Text>
        </View>
        <View class="flex-row items-center gap-1">
          {(["all", "markdown", "html", "svg", "code"] as KindFilter[]).map((k) => (
            <Button
              testID={`library-filter-${k}`}
              class="px-2 py-1 rounded-md"
              style={{
                backgroundColor: filter() === k ? colors.selected : "transparent",
                color: colors.muted,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => filter.set(k)}
            >
              <Text
                class="font-mono text-xs"
                style={{ color: filter() === k ? colors.foreground : colors.muted }}
              >
                {k}
              </Text>
            </Button>
          ))}
          <Button
            class="px-2 py-1 rounded"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => void loadList()}
          >
            <Text class="text-xs" style={{ color: colors.muted }}>
              {loading() ? "…" : "刷新"}
            </Text>
          </Button>
        </View>
      </View>

      <View class="flex-1 flex-row min-w-0 min-h-0">
        <Scroll class="border-r" style={{ width: 280, borderColor: colors.border }}>
          <View class="flex-col p-3 gap-1.5">
            <If
              when={filtered().length > 0}
              else={
                <Text class="text-xs p-2" style={{ color: colors.muted }}>
                  暂无 Artifact 产物。Chat 模式中产出的文档、图表和 HTML/SVG 原型会自动聚合在此。
                </Text>
              }
            >
              <Each of={filtered()} key={(a) => `${a.conversationId}:${a.id}`}>
                {(art) => (
                  <View
                    testID={`library-item-${art().id}`}
                    class="flex-col gap-1 p-2.5 rounded-lg border"
                    style={{
                      backgroundColor:
                        selected()?.id === art().id ? colors.selected : colors.surface,
                      borderColor: colors.border,
                    }}
                  >
                    <Button
                      class="w-full flex-col items-start gap-0.5"
                      style={{ backgroundColor: "transparent", color: colors.muted }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => void openArtifact(art())}
                    >
                      <Text
                        class="text-xs font-medium"
                        numberOfLines={1}
                        style={{ color: colors.foreground }}
                      >
                        {art().title}
                      </Text>
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                        {`${art().kind} · v${art().version}`}
                      </Text>
                    </Button>
                    <View class="flex-row items-center justify-between pt-1">
                      <Button
                        class="px-1.5 py-0.5 rounded"
                        style={{ backgroundColor: "transparent", color: colors.muted }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        onPress={() => void openSourceChat(art().conversationId)}
                      >
                        <Text class="text-xs" style={{ color: colors.accent }}>
                          跳转对话
                        </Text>
                      </Button>
                      <Button
                        class="w-5 h-5"
                        style={{ backgroundColor: "transparent", color: colors.muted }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        onPress={() => void deleteArtifact(art())}
                      >
                        <Icon name="trash" size={11} color={colors.dim} />
                      </Button>
                    </View>
                  </View>
                )}
              </Each>
            </If>
          </View>
        </Scroll>

        <Scroll class="flex-1">
          <View class="flex-col p-4 gap-3">
            <If
              when={Boolean(selected())}
              else={
                <View class="py-12 items-center">
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    从左侧选择一个 Artifact 预览详情。
                  </Text>
                </View>
              }
            >
              <View class="flex-row items-center justify-between">
                <View class="flex-col gap-0.5">
                  <Text class="text-sm font-semibold" style={{ color: colors.foreground }}>
                    {selected()?.title || ""}
                  </Text>
                  <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                    {`${selected()?.kind || ""} · v${selected()?.version ?? 1} · #${selected()?.conversationId || ""}`}
                  </Text>
                </View>
                <If when={selected()?.kind === "html" || selected()?.kind === "svg"}>
                  <View
                    class="px-2 py-1 rounded border"
                    style={{ backgroundColor: colors.surface, borderColor: colors.border }}
                  >
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.accent }}>
                      隔离沙箱（断网 · 无宿主桥接）
                    </Text>
                  </View>
                </If>
              </View>
              <View
                class="p-3 rounded-xl border"
                style={{ backgroundColor: colors.surface, borderColor: colors.border }}
              >
                <Text class="font-mono text-xs" style={{ color: colors.foreground }}>
                  {selected()?.content || ""}
                </Text>
              </View>
            </If>
          </View>
        </Scroll>
      </View>
    </View>
  );
}
