import { host, mount, Scroll, signal, Text } from "nsh";
import { agent, theme, type AgentState, type Conversation } from "ewe";
import { Button, Icon, type IconName, Input, View } from "ewe/ui";

interface ProjectItem {
  id: string;
  name: string;
  instructions?: string;
  workspace_path?: string | null;
}

interface MachineItem {
  machine_id: string;
  name: string;
  is_local?: boolean;
}

const RIGHT_STACK_TABS: ReadonlyArray<{ id: string; label: string; icon: IconName }> = [
  { id: "studio-activity", label: "Activity", icon: "activity" },
  { id: "studio-memory", label: "Memory", icon: "brain" },
  { id: "studio-toolbox", label: "Toolbox", icon: "plugins" },
  { id: "studio-context", label: "Context", icon: "info" },
];

function ContextMod() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const embedded = Boolean(params.embedded);
  const stackId = typeof params.stackId === "string" ? params.stackId : "toolbox";

  const conversation = signal<Conversation | null>(null);
  const projects = signal<ProjectItem[]>([]);
  const machines = signal<MachineItem[]>([]);
  const instructionsOpen = signal(false);
  const instructionsDraft = signal("");
  const saving = signal(false);
  const notice = signal<string | null>(null);

  const selectStackTab = (blockId: string) => {
    void host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId, blockId },
    });
  };

  const applyAgentState = (state: AgentState) => {
    conversation.set(state?.conversation ?? null);
  };

  const refresh = async () => {
    try {
      const st = await agent.getActive();
      applyAgentState(st);
    } catch {}
    try {
      const projs = await host.call<ProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(projs)) projects.set(projs);
    } catch {}
    try {
      const mRes = await host.call<any>("v1.machines.list", {});
      if (Array.isArray(mRes?.items)) machines.set(mRes.items);
      else if (Array.isArray(mRes)) machines.set(mRes);
    } catch {}
  };

  agent.onChange(applyAgentState);
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) projects.set(list);
  });

  void refresh();

  const activeProject = () => {
    const pid = conversation()?.project_id;
    if (!pid) return null;
    return projects().find((p) => p.id === pid) ?? null;
  };

  const machineLabel = () => {
    const mid = conversation()?.machine_id;
    if (!mid) return "This computer";
    const found = machines().find((m) => m.machine_id === mid);
    return found?.name || mid;
  };

  const contextTokens = () => conversation()?.context_tokens ?? 0;
  const contextWindow = () => {
    const ext = conversation() as any;
    return typeof ext?.context_window === "number" && ext.context_window > 0
      ? ext.context_window
      : 200_000;
  };
  const contextPct = () =>
    Math.min(100, Math.round((contextTokens() / contextWindow()) * 100));

  const openInstructions = () => {
    notice.set(null);
    instructionsDraft.set(activeProject()?.instructions || "");
    instructionsOpen.update((v) => !v);
  };

  const saveInstructions = async () => {
    const proj = activeProject();
    if (!proj || saving()) return;
    saving.set(true);
    notice.set(null);
    try {
      await host.call("v1.projects.upsert", {
        id: proj.id,
        name: proj.name,
        workspace_path: proj.workspace_path ?? null,
        instructions: instructionsDraft(),
      });
      instructionsOpen.set(false);
      notice.set("Saved AGENTS.md instructions");
      await refresh();
    } catch {} finally {
      saving.set(false);
    }
  };

  return (
    <View
      testID="context-panel"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    >
      <If when={embedded}>
        <View
          testID="studio-stack-bar"
          class="h-10 flex-row items-center justify-between px-2 border-b gap-1"
          style={{ borderColor: colors.border }}
        >
          <View class="flex-row items-center gap-0.5">
            <Each of={RIGHT_STACK_TABS} key={(t) => t.id}>
              {(tab) => {
                const isActive = () => tab().id === "studio-context";
                return (
                  <Button
                    variant="ghost"
                    testID={`studio-tab-${tab().id}`}
                    class="h-6 rounded-md flex-row items-center justify-center gap-1.5"
                    style={{
                      paddingLeft: isActive() ? 8 : 6,
                      paddingRight: isActive() ? 8 : 6,
                      backgroundColor: isActive() ? colors.raised : "transparent",
                    }}
                    onPress={() => selectStackTab(tab().id)}
                  >
                    <Icon
                      name={tab().icon}
                      size={13}
                      color={isActive() ? colors.foreground : colors.muted}
                    />
                    <If when={isActive()}>
                      <Text
                        class="font-mono"
                        style={{
                          fontSize: 11.5,
                          fontWeight: "500",
                          color: colors.foreground,
                        }}
                      >
                        {tab().label}
                      </Text>
                    </If>
                  </Button>
                );
              }}
            </Each>
          </View>
        </View>
      </If>

      <Scroll class="flex-1">
        <View class="flex-col p-3.5 gap-4">
          {/* Environment */}
          <View class="flex-col gap-2">
            <Text
              class="font-mono"
              style={{
                fontSize: 10.5,
                fontWeight: "600",
                letterSpacing: 1.1,
                color: colors.dim,
              }}
            >
              ENVIRONMENT
            </Text>
            <View
              class="rounded-lg border p-2.5 flex-col gap-2"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
              }}
            >
              <View class="flex-row items-center justify-between gap-2">
                <View class="flex-row items-center gap-1.5">
                  <Icon name="monitor" size={13} color={colors.dim} />
                  <Text class="font-mono" style={{ fontSize: 11.5, color: colors.muted }}>
                    Host
                  </Text>
                </View>
                <Text class="font-mono" style={{ fontSize: 11.5, color: colors.foreground }}>
                  {machineLabel()}
                </Text>
              </View>

              <View class="flex-row items-center justify-between gap-2">
                <View class="flex-row items-center gap-1.5">
                  <Icon name="gitBranch" size={13} color={colors.dim} />
                  <Text class="font-mono" style={{ fontSize: 11.5, color: colors.muted }}>
                    Branch
                  </Text>
                </View>
                <Text class="font-mono" style={{ fontSize: 11.5, color: colors.foreground }}>
                  {conversation()?.branch || "main"}
                </Text>
              </View>

              <If when={Boolean(conversation()?.cwd)}>
                <View class="flex-row items-center justify-between gap-2">
                  <View class="flex-row items-center gap-1.5">
                    <Icon name="folder" size={13} color={colors.dim} />
                    <Text class="font-mono" style={{ fontSize: 11.5, color: colors.muted }}>
                      CWD
                    </Text>
                  </View>
                  <Text
                    class="flex-1 font-mono"
                    style={{
                      fontSize: 11,
                      color: colors.foreground,
                      textAlign: "right",
                      numberOfLines: 1,
                    }}
                  >
                    {conversation()?.cwd || ""}
                  </Text>
                </View>
              </If>

              <View class="flex-row items-center justify-between gap-2">
                <View class="flex-row items-center gap-1.5">
                  <Icon name="cpu" size={13} color={colors.dim} />
                  <Text class="font-mono" style={{ fontSize: 11.5, color: colors.muted }}>
                    Model
                  </Text>
                </View>
                <Text class="font-mono" style={{ fontSize: 11.5, color: colors.foreground }}>
                  {conversation()?.model || "Default"}
                </Text>
              </View>
            </View>
          </View>

          {/* Project Instructions */}
          <View class="flex-col gap-2">
            <Text
              class="font-mono"
              style={{
                fontSize: 10.5,
                fontWeight: "600",
                letterSpacing: 1.1,
                color: colors.dim,
              }}
            >
              INSTRUCTIONS
            </Text>
            <Button
              variant="ghost"
              testID="context-instructions-toggle"
              class="w-full px-2.5 py-2 rounded-lg border flex-row items-center justify-between"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
              }}
              onPress={openInstructions}
            >
              <View class="flex-row items-center gap-2">
                <Icon name="fileText" size={13} color={colors.muted} />
                <Text class="text-xs" style={{ color: colors.foreground }}>
                  {activeProject() ? `${activeProject()!.name} · AGENTS.md` : "No project bound"}
                </Text>
              </View>
              <Icon
                name={instructionsOpen() ? "chevronDown" : "chevronRight"}
                size={12}
                color={colors.dim}
              />
            </Button>

            <If when={Boolean(notice())}>
              <Text class="font-mono" style={{ fontSize: 11, color: colors.done }}>
                {notice() || ""}
              </Text>
            </If>

            <If when={instructionsOpen()}>
              <View
                class="flex-col p-2.5 gap-2 rounded-lg border"
                style={{
                  backgroundColor: colors.surface,
                  borderColor: colors.border,
                }}
              >
                <If
                  when={Boolean(activeProject())}
                  else={
                    <Text class="text-xs" style={{ color: colors.dim }}>
                      Bind this session to a project in the composer to edit project instructions.
                    </Text>
                  }
                >
                  <Input
                    multiline
                    value={instructionsDraft()}
                    placeholder="# AGENTS.md"
                    class="px-2 py-1.5 rounded-md border text-xs min-h-20"
                    style={{
                      backgroundColor: colors.background,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    onChangeText={(t: string) => instructionsDraft.set(t)}
                  />
                  <View class="flex-row justify-end gap-1.5">
                    <Button
                      variant="ghost"
                      label="Cancel"
                      onPress={() => instructionsOpen.set(false)}
                    />
                    <Button
                      variant="accent"
                      label={saving() ? "Saving..." : "Save"}
                      disabled={saving()}
                      onPress={saveInstructions}
                    />
                  </View>
                </If>
              </View>
            </If>
          </View>

          {/* Context window */}
          <View class="flex-col gap-2">
            <View class="flex-row items-center justify-between">
              <Text
                class="font-mono"
                style={{
                  fontSize: 10.5,
                  fontWeight: "600",
                  letterSpacing: 1.1,
                  color: colors.dim,
                }}
              >
                CONTEXT
              </Text>
              <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                {`${contextPct()}%`}
              </Text>
            </View>
            <View
              class="w-full h-1.5 rounded-full overflow-hidden"
              style={{ backgroundColor: colors.raised }}
            >
              <View
                class="h-1.5 rounded-full"
                style={{
                  backgroundColor:
                    contextPct() > 80 ? colors.working : colors.accent,
                  width: `${Math.max(2, contextPct())}%`,
                }}
              />
            </View>
            <Text class="font-mono" style={{ fontSize: 11, color: colors.muted }}>
              {`~${contextTokens()} tokens · ${conversation()?.messages?.length ?? 0} messages`}
            </Text>
          </View>

          {/* Changes */}
          <View class="flex-col gap-1.5">
            <Text
              class="font-mono"
              style={{
                fontSize: 10.5,
                fontWeight: "600",
                letterSpacing: 1.1,
                color: colors.dim,
              }}
            >
              CHANGES
            </Text>
            <View class="flex-row items-center gap-2">
              <Text class="font-mono text-xs font-medium" style={{ color: colors.done }}>
                {`+${conversation()?.diff_added ?? 0}`}
              </Text>
              <Text class="font-mono text-xs font-medium" style={{ color: colors.blocked }}>
                {`-${conversation()?.diff_removed ?? 0}`}
              </Text>
            </View>
          </View>
        </View>
      </Scroll>
    </View>
  );
}

mount(ContextMod);
