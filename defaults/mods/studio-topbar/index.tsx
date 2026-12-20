import { host, mount, signal, Text } from "nsh";
import { agent, theme, type AgentState } from "ewe";
import { Button, Icon, type IconName, View } from "ewe/ui";

type SurfaceId = "surface-agent" | "surface-tasks" | "surface-system" | "surface-review";

interface SurfaceItem {
  id: SurfaceId;
  label: string;
  icon: IconName;
}

const SURFACES: readonly SurfaceItem[] = [
  { id: "surface-agent", label: "Agent", icon: "spark" },
  { id: "surface-tasks", label: "Tasks", icon: "scheduled" },
  { id: "surface-system", label: "System", icon: "layers" },
  { id: "surface-review", label: "Review", icon: "checkCircle" },
];

function isMacPlatform(): boolean {
  try {
    const nav = (globalThis as any)?.navigator;
    const platform = String(nav?.platform ?? nav?.userAgent ?? "");
    return /mac|iphone|ipad/i.test(platform);
  } catch {
    return false;
  }
}

function StudioTopBarMod() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const surfaceStackId =
    typeof params.surfaceStackId === "string" ? params.surfaceStackId : "studio-surface";

  const activeSurface = signal<SurfaceId>("surface-agent");
  const pendingApprovals = signal(0);
  const pendingTasks = signal(0);
  const pendingCandidates = signal(0);
  const mac = isMacPlatform();

  const applyShellState = (state: any) => {
    const cur = state?.active_stacks?.[surfaceStackId];
    if (
      cur === "surface-agent" ||
      cur === "surface-tasks" ||
      cur === "surface-system" ||
      cur === "surface-review"
    ) {
      activeSurface.set(cur);
    }
  };

  const applyAgentState = (state: AgentState) => {
    const sessions = Array.isArray(state?.sessions) ? state.sessions : [];
    let count = 0;
    for (const s of sessions) {
      count += Array.isArray(s.pending_permissions) ? s.pending_permissions.length : 0;
    }
    pendingApprovals.set(count);
  };

  const refreshBadges = async () => {
    try {
      const taskRes = await host.call<any>("v1.task.checkpoint.list", {});
      pendingTasks.set(Array.isArray(taskRes?.items) ? taskRes.items.length : 0);
    } catch {}
    try {
      const projects = await host.call<any>("v1.projects.list", {}).catch(() => []);
      const scopes = new Set<string>(["global", "ewe"]);
      if (Array.isArray(projects)) {
        for (const p of projects) {
          if (typeof p?.id === "string" && p.id.trim()) scopes.add(p.id.trim());
        }
      }
      let candCount = 0;
      await Promise.all(
        Array.from(scopes).map(async (scope) => {
          try {
            const diff = await host.call<any>("v1.memory.candidate.get", { scope });
            if (diff?.hasCandidate) candCount += 1;
          } catch {}
        }),
      );
      pendingCandidates.set(candCount);
    } catch {}
  };

  const refresh = async () => {
    try {
      const st = await host.call<any>("v1.state.get", {});
      applyShellState(st);
    } catch {}
    try {
      const ag = await agent.getActive();
      applyAgentState(ag);
    } catch {}
    await refreshBadges();
  };

  const selectSurface = (id: SurfaceId) => {
    activeSurface.set(id);
    void host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId: surfaceStackId, blockId: id },
    });
  };

  const openPalette = () => {
    void host.call("v1.command.run", {
      name: "frame.open",
      args: { screen: "palette" },
    });
  };

  host.on("v1.state.changed", applyShellState);
  agent.onChange(applyAgentState);
  host.on("v1.tasks.changed", (payload: any) => {
    if (Array.isArray(payload?.items)) {
      pendingTasks.set(payload.items.length);
    } else {
      void refreshBadges();
    }
  });
  host.on("v1.memory.changed", () => {
    void refreshBadges();
  });

  void refresh();

  const hasBadge = (id: SurfaceId): boolean => {
    if (id === "surface-tasks") return pendingTasks() > 0;
    if (id === "surface-review") return pendingApprovals() > 0 || pendingCandidates() > 0;
    return false;
  };

  return (
    <View
      testID="studio-topbar"
      class="flex-1 flex-row items-center justify-between px-3 border-b"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      {/* Left: Brand icon + EWE */}
      <Button
        variant="ghost"
        testID="studio-topbar-brand"
        class="h-7 px-1.5 rounded-md flex-row items-center gap-2"
        onPress={() => selectSurface("surface-agent")}
      >
        <Icon name="spark" size={14} color={colors.accent} />
        <Text
          style={{
            fontSize: 11.5,
            fontWeight: "700",
            letterSpacing: 3,
            color: colors.accent,
          }}
        >
          EWE
        </Text>
      </Button>

      {/* Center: Surface navigation tabs */}
      <View
        testID="studio-topbar-surfaces"
        class="h-full flex-row items-stretch gap-5"
      >
        <Each of={SURFACES} key={(item) => item.id}>
          {(item) => {
            const isActive = () => activeSurface() === item().id;
            const showDot = () => hasBadge(item().id);
            return (
              <Button
                variant="ghost"
                testID={`studio-surface-tab-${item().id}`}
                class="h-full px-1 rounded-none flex-row items-center gap-1.5"
                style={{
                  backgroundColor: "transparent",
                  borderBottomWidth: 2,
                  borderBottomColor: isActive() ? colors.accent : "transparent",
                }}
                onPress={() => selectSurface(item().id)}
              >
                <Icon
                  name={item().icon}
                  size={13}
                  color={isActive() ? colors.foreground : colors.dim}
                />
                <Text
                  class="font-mono"
                  style={{
                    fontSize: 11.5,
                    fontWeight: isActive() ? "600" : "400",
                    color: isActive() ? colors.foreground : colors.muted,
                  }}
                >
                  {item().label}
                </Text>
                <If when={showDot()}>
                  <View
                    class="rounded-full"
                    style={{
                      width: 5,
                      height: 5,
                      backgroundColor: colors.working,
                    }}
                  />
                </If>
              </Button>
            );
          }}
        </Each>
      </View>

      {/* Right: commands ⌘K */}
      <Button
        variant="ghost"
        testID="studio-topbar-commands"
        class="h-7 px-2 rounded-md flex-row items-center gap-1.5"
        onPress={openPalette}
      >
        <Text
          class="font-mono"
          style={{ fontSize: 11.5, color: colors.dim }}
        >
          commands
        </Text>
        <View
          class="px-1.5 py-0.5 rounded border flex-row items-center"
          style={{
            backgroundColor: colors.raised,
            borderColor: colors.border,
          }}
        >
          <Text
            class="font-mono"
            style={{ fontSize: 10, color: colors.muted }}
          >
            {mac ? "⌘" : "Ctrl"}
          </Text>
        </View>
        <View
          class="px-1.5 py-0.5 rounded border flex-row items-center"
          style={{
            backgroundColor: colors.raised,
            borderColor: colors.border,
          }}
        >
          <Text
            class="font-mono"
            style={{ fontSize: 10, color: colors.muted }}
          >
            K
          </Text>
        </View>
      </Button>
    </View>
  );
}

mount(StudioTopBarMod);
