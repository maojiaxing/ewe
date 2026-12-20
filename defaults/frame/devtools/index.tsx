import { host, mount, Scroll, signal, Text } from "nsh";
import { theme } from "ewe";
import { Button, Icon, View } from "ewe/ui";

type TabId = "Runtime" | "Mods" | "Layout" | "Console" | "Preview" | "Tests";

const TABS: TabId[] = ["Runtime", "Mods", "Layout", "Console", "Preview", "Tests"];
const STUDIO_STACK_TABS = [
  { id: "studio-devtools", label: "DevTools" },
  { id: "studio-tasks", label: "Tasks" },
  { id: "studio-memory", label: "Memory" },
  { id: "studio-toolbox", label: "Toolbox" },
] as const;

type PanelSnapshot = {
  enabled: boolean;
  runtime?: {
    instanceId?: string | null;
    hostPlatform?: string;
    mode?: string;
    version?: string;
    views?: Array<{ viewId?: string; platform?: string }>;
    modules?: string[];
    registeredHostMethodsCount?: number;
    paths?: Record<string, string | null>;
  };
  mods?: Array<{
    modKey: string;
    sourceRevision?: string | null;
    builtRevision?: string | null;
    builtVersion?: string | null;
    latestAttempt?: { revision?: string; phase?: string; status?: string; diagnosticId?: number } | null;
    instances?: Array<{
      viewId?: string;
      blockId?: string;
      loadId?: number;
      state?: string;
      mountedRevision?: string | null;
      visible?: boolean;
      width?: number;
      height?: number;
    }>;
  }>;
  layout?: {
    active?: string;
    available?: string[];
    hasError?: boolean;
    lastError?: string | null;
    authored?: any;
    effective?: any;
  };
  console?: {
    diagnostics?: Array<Record<string, any>>;
    events?: Array<Record<string, any>>;
    totalDiagnostics?: number;
    totalEvents?: number;
  };
  previews?: Array<Record<string, any>>;
  tests?: Array<Record<string, any>>;
};

function flattenLayout(node: any, depth = 0): Array<{ depth: number; line: string; hidden: boolean }> {
  if (!node || typeof node !== "object") return [];
  const kind = node.type ?? "node";
  const id = node.id ? `#${node.id}` : "";
  const mod = node.content?.mod ? ` → ${node.content.mod}` : "";
  const hidden = Boolean(node.hidden);
  const tag = hidden ? " [hidden]" : "";
  const out = [{ depth, line: `${kind}${id}${mod}${tag}`, hidden }];
  if (Array.isArray(node.children)) {
    for (const ch of node.children) {
      out.push(...flattenLayout(ch, depth + 1));
    }
  }
  return out;
}

function DevToolsFrame() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const embedded = Boolean(params.embedded);
  const isSurface = Boolean(params.surface);
  const stackId = typeof params.stackId === "string" ? params.stackId : null;
  const surfaceStackId =
    typeof params.surfaceStackId === "string" ? params.surfaceStackId : "studio-surface";
  const activeTab = signal<TabId>("Runtime");
  const snapshot = signal<PanelSnapshot | null>(null);
  const errorText = signal<string | null>(null);
  const loading = signal(false);

  const close = () => host.call("v1.command.run", { name: "frame.close", args: {} });
  const selectStackTab = (blockId: string) => {
    if (!stackId) return;
    host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId, blockId },
    });
  };
  const collapsePanel = () => {
    host.call("v1.command.run", {
      name: "layout.toggle",
      args: { id: stackId ?? "toolbox" },
    });
  };

  const refresh = async () => {
    loading.set(true);
    errorText.set(null);
    try {
      const data = await host.call<PanelSnapshot>("v1.devtools.panel.get", {});
      snapshot.set(data);
    } catch (err: any) {
      try {
        const state = await host.call<any>("v1.state.get", {});
        snapshot.set({
          enabled: false,
          runtime: { hostPlatform: "desktop", mode: "user" },
          layout: { active: state?.active_layout ?? "main", available: [] },
          mods: [],
          console: { diagnostics: [], events: [], totalDiagnostics: 0, totalEvents: 0 },
          previews: [],
          tests: [],
        });
      } catch {
        errorText.set(String(err?.message ?? err ?? "Failed to load DevTools snapshot"));
      }
    } finally {
      loading.set(false);
    }
  };

  host.on("v1.frame.focus", () => {
    refresh();
  });
  host.on("v1.state.changed", () => {
    refresh();
  });

  refresh();

  const Row = (label: string, value: string) => (
    <View class="flex-row items-center justify-between py-1.5 gap-3">
      <Text class="text-xs" style={{ color: colors.muted, flexShrink: 0 }}>
        {label}
      </Text>
      <Text
        class="text-xs"
        style={{
          color: colors.foreground,
          flexShrink: 1,
          textAlign: "right",
          wordBreak: "break-all",
        }}
      >
        {value}
      </Text>
    </View>
  );

  const Empty = (msg: string) => (
    <View class="py-8 items-center justify-center">
      <Text class="text-xs" style={{ color: colors.dim }}>
        {msg}
      </Text>
    </View>
  );

  const renderContent = () => {
    const snap = snapshot();
    if (!snap) {
      return Empty(errorText() ?? "Loading DevTools state...");
    }
    const tab = activeTab();

    if (tab === "Runtime") {
      const rt = snap.runtime ?? {};
      const views = rt.views ?? [];
      const paths = rt.paths ?? {};
      return (
        <View class="flex-col gap-3">
          {!snap.enabled ? (
            <View
              class="px-3 py-2 rounded-lg border"
              style={{ backgroundColor: colors.surface, borderColor: colors.border }}
            >
              <Text class="text-xs" style={{ color: colors.muted }}>
                DevTools observation is disabled. Start with `ewe --devtools` or `ewe web --devtools` for live telemetry.
              </Text>
            </View>
          ) : null}

          <View
            class="px-3 py-2 rounded-lg border flex-col"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            {Row("Instance", rt.instanceId ?? "—")}
            {Row("Platform", rt.hostPlatform ?? "unknown")}
            {Row("Mode", rt.mode ?? "user")}
            {Row("Version", rt.version ?? "—")}
            {Row("Host Methods", String(rt.registeredHostMethodsCount ?? 0))}
            {Row("Modules", (rt.modules ?? []).join(", ") || "—")}
          </View>

          <View
            class="px-3 py-2 rounded-lg border flex-col gap-1"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              {`Connected Views (${views.length})`}
            </Text>
            {views.length === 0 ? (
              <Text class="text-xs" style={{ color: colors.dim }}>
                No active views observed.
              </Text>
            ) : (
              views.map((v) => Row(v.platform ?? "view", v.viewId ?? "—"))
            )}
          </View>

          <View
            class="px-3 py-2 rounded-lg border flex-col gap-1"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Resolved Paths
            </Text>
            {Object.entries(paths).map(([k, v]) => Row(k, v ?? "—"))}
          </View>
        </View>
      );
    }

    if (tab === "Mods") {
      const mods = snap.mods ?? [];
      if (mods.length === 0) return Empty("No observed mods yet.");
      return (
        <View class="flex-col gap-2">
          {mods.map((m) => (
            <View
              class="px-3 py-2 rounded-lg border flex-col gap-1"
              style={{ backgroundColor: colors.surface, borderColor: colors.border }}
            >
              <View class="flex-row items-center justify-between">
                <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                  {m.modKey}
                </Text>
                <Text class="text-xs" style={{ color: colors.muted }}>
                  {m.latestAttempt?.status ?? "idle"}
                </Text>
              </View>
              {Row("Source", m.sourceRevision ?? "—")}
              {Row("Built", m.builtRevision ?? "—")}
              {(m.instances ?? []).map((inst) => (
                <Text class="text-xs" style={{ color: colors.dim }}>
                  {`${inst.viewId ?? "?"} · #${inst.blockId ?? "?"} · ${inst.state ?? "unknown"} · ${inst.visible ? "visible" : "hidden"} (${Math.round(inst.width ?? 0)}×${Math.round(inst.height ?? 0)})`}
                </Text>
              ))}
            </View>
          ))}
        </View>
      );
    }

    if (tab === "Layout") {
      const layout = snap.layout ?? {};
      const rows = flattenLayout(layout.effective ?? layout.authored);
      return (
        <View class="flex-col gap-3">
          <View
            class="px-3 py-2 rounded-lg border flex-col"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            {Row("Active Layout", layout.active ?? "—")}
            {Row("Available", (layout.available ?? []).join(", ") || "—")}
            {Row("Status", layout.hasError ? `Error: ${layout.lastError ?? "invalid"}` : "OK")}
          </View>
          <View
            class="px-3 py-2 rounded-lg border flex-col gap-1"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Effective Layout Tree
            </Text>
            {rows.length === 0
              ? Empty("No layout tree available.")
              : rows.map((r) => (
                  <Text
                    class="text-xs"
                    style={{
                      color: r.hidden ? colors.dim : colors.foreground,
                      paddingLeft: r.depth * 12,
                    }}
                  >
                    {r.line}
                  </Text>
                ))}
          </View>
        </View>
      );
    }

    if (tab === "Console") {
      const diags = snap.console?.diagnostics ?? [];
      const events = snap.console?.events ?? [];
      return (
        <View class="flex-col gap-3">
          <View
            class="px-3 py-2 rounded-lg border flex-col gap-1"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              {`Diagnostics (${diags.length} / ${snap.console?.totalDiagnostics ?? diags.length})`}
            </Text>
            {diags.length === 0 ? (
              <Text class="text-xs" style={{ color: colors.dim }}>
                No diagnostics recorded.
              </Text>
            ) : (
              diags
                .slice()
                .reverse()
                .map((d) => (
                  <Text class="text-xs" style={{ color: colors.blocked }}>
                    {`#${d.seq ?? "?"} [${d.phase ?? "error"}] ${d.modKey ?? ""}: ${d.message ?? ""}`}
                  </Text>
                ))
            )}
          </View>

          <View
            class="px-3 py-2 rounded-lg border flex-col gap-1"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              {`Events (${events.length} / ${snap.console?.totalEvents ?? events.length})`}
            </Text>
            {events.length === 0 ? (
              <Text class="text-xs" style={{ color: colors.dim }}>
                No events recorded.
              </Text>
            ) : (
              events
                .slice()
                .reverse()
                .map((e) => (
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    {`#${e.seq ?? "?"} ${e.kind ?? "event"} · ${e.modKey ?? ""}${e.method ? ` · ${e.method}` : ""}${e.status ? ` (${e.status})` : ""}`}
                  </Text>
                ))
            )}
          </View>
        </View>
      );
    }

    if (tab === "Preview") {
      const previews = snap.previews ?? [];
      if (previews.length === 0) return Empty("No active isolated previews.");
      return (
        <View class="flex-col gap-2">
          {previews.map((p) => (
            <View
              class="px-3 py-2 rounded-lg border flex-col"
              style={{ backgroundColor: colors.surface, borderColor: colors.border }}
            >
              {Row("Preview", `${p.previewId ?? "?"} (${p.state ?? "unknown"})`)}
              {Row("Mod / Revision", `${p.modKey ?? "?"} @ ${p.revision ?? "?"}`)}
              {Row("View / Fixture", `${p.viewId ?? "?"} · ${p.fixture ?? "—"} (#${p.fixtureSeq ?? 0})`)}
              {Row("Visible", p.visible ? `yes (${Math.round(p.width ?? 0)}×${Math.round(p.height ?? 0)})` : "no")}
            </View>
          ))}
        </View>
      );
    }

    const tests = snap.tests ?? [];
    if (tests.length === 0) return Empty("No verification runs recorded yet.");
    return (
      <View class="flex-col gap-2">
        {tests.map((t) => (
          <View
            class="px-3 py-2 rounded-lg border flex-col gap-1"
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            <View class="flex-row items-center justify-between">
              <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                {`${t.runId ?? "?"} · ${t.scenario ?? "verify"}`}
              </Text>
              <Text
                class="text-xs"
                style={{ color: t.status === "passed" ? colors.done : colors.blocked }}
              >
                {String(t.status ?? "unknown")}
              </Text>
            </View>
            {Row("Target", `${t.platform ?? "?"} · preview ${t.previewId ?? "?"}`)}
            {Array.isArray(t.checks)
              ? t.checks.map((c: any) => (
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    {`- ${c.name ?? "?"}: ${c.status ?? "?"}${c.observed != null ? ` (observed: ${c.observed})` : ""}`}
                  </Text>
                ))
              : null}
          </View>
        ))}
      </View>
    );
  };

  return (
    <View
      testID={isSurface ? "system-surface" : "devtools-frame"}
      class={embedded ? "flex-1 flex-col border-l" : "flex-1 flex-col"}
      style={{
        backgroundColor: isSurface
          ? colors.background
          : embedded
            ? colors.chrome
            : colors.popover,
        borderColor: colors.border,
      }}
    >
      {embedded && stackId ? (
        <View
          testID="studio-stack-bar"
          class="flex-row items-center justify-between px-2 py-1.5 border-b gap-1"
          style={{ borderColor: colors.border }}
        >
          <View class="flex-row items-center gap-1">
            {STUDIO_STACK_TABS.map((tab) => {
              const isActive = tab.id === "studio-devtools";
              return (
                <Button
                  variant="ghost"
                  testID={`studio-tab-${tab.id}`}
                  class="px-2 py-1 rounded-md"
                  style={{
                    backgroundColor: isActive ? colors.selected : "transparent",
                  }}
                  onPress={() => selectStackTab(tab.id)}
                >
                  <Text
                    class="text-xs font-medium"
                    style={{ color: isActive ? colors.foreground : colors.muted }}
                  >
                    {tab.label}
                  </Text>
                </Button>
              );
            })}
          </View>
          <Button variant="icon" testID="studio-collapse-panel" onPress={collapsePanel}>
            <Icon name="panelRight" size={15} color={colors.muted} />
          </Button>
        </View>
      ) : null}

      {/* Header */}
      <View
        class={
          isSurface
            ? "h-10 flex-row items-center justify-between px-4 border-b gap-2"
            : embedded
              ? "flex-row items-center justify-between px-3 py-2 border-b gap-2"
              : "flex-row items-center justify-between px-4 py-3 border-b gap-2"
        }
        style={{ borderColor: colors.border }}
      >
        <View class="flex-row items-center gap-2">
          {!embedded ? (
            <View class="flex-row items-center gap-2">
              {isSurface ? <Icon name="layers" size={14} color={colors.muted} /> : null}
              <Text
                class={isSurface ? "font-mono text-xs font-semibold" : "text-sm font-medium"}
                style={{ color: colors.foreground }}
              >
                {isSurface ? "System" : "DevTools"}
              </Text>
            </View>
          ) : null}
          <Text
            class="font-mono text-xs px-2 py-0.5 rounded"
            style={{
              backgroundColor: colors.surface,
              color: snapshot()?.enabled ? colors.done : colors.dim,
            }}
          >
            {snapshot()?.enabled ? "Read-only · Live" : "Read-only · Offline"}
          </Text>
        </View>
        <View class="flex-row items-center gap-1.5">
          <Button variant="ghost" class="h-7 px-2 rounded-md" onPress={refresh}>
            <Text class="font-mono text-xs" style={{ color: colors.muted }}>
              {loading() ? "Refreshing..." : "Refresh"}
            </Text>
          </Button>
          {isSurface ? (
            <Button
              variant="ghost"
              testID="system-back-agent"
              class="h-7 px-2 rounded-md"
              onPress={() =>
                host.call("v1.command.run", {
                  name: "stack.select",
                  args: { stackId: surfaceStackId, blockId: "surface-agent" },
                })
              }
            >
              <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                Agent ↗
              </Text>
            </Button>
          ) : !embedded ? (
            <Button variant="icon" onPress={close}>
              <Icon name="close" size={16} color={colors.muted} />
            </Button>
          ) : null}
        </View>
      </View>

      {/* Tabs */}
      <View class="border-b" style={{ borderColor: colors.border }}>
        <Scroll horizontal>
          <View class="flex-row items-center px-3 py-1.5 gap-1">
            {TABS.map((tab) => {
              const selected = activeTab() === tab;
              return (
                <Button
                  variant="ghost"
                  testID={`devtools-tab-${tab.toLowerCase()}`}
                  class="px-2.5 py-1 rounded-md"
                  style={{
                    backgroundColor: selected ? colors.raised : "transparent",
                  }}
                  onPress={() => activeTab.set(tab)}
                >
                  <Text
                    class="font-mono text-xs"
                    style={{ color: selected ? colors.foreground : colors.muted }}
                  >
                    {tab}
                  </Text>
                </Button>
              );
            })}
          </View>
        </Scroll>
      </View>

      {/* Body */}
      <Scroll class="flex-1">
        {isSurface ? (
          <View class="w-full flex-col items-center px-6 py-5">
            <View class="w-full" style={{ maxWidth: 1040 }}>
              {renderContent()}
            </View>
          </View>
        ) : (
          <View class={embedded ? "p-3" : "p-4"}>{renderContent()}</View>
        )}
      </Scroll>

      {/* Footer */}
      {!embedded && !isSurface ? (
        <View
          class="flex-row items-center justify-between px-4 py-2 border-t"
          style={{ borderColor: colors.border }}
        >
          <Text class="text-xs" style={{ color: colors.dim }}>
            Read-only view · Pairing, activation & rollback require the trusted host terminal
          </Text>
          <Text class="text-xs" style={{ color: colors.dim }}>
            Esc to close
          </Text>
        </View>
      ) : null}
    </View>
  );
}

mount(DevToolsFrame);
