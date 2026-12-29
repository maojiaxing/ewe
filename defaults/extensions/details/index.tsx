import { effect, Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import { agent, call, onCleanup, theme, workspace, type SubagentRunSummary } from "ewe";
import { Icon } from "ewe/ui";

interface MachineEntry {
  machine_id?: string;
  id?: string;
  name?: string;
  hostname?: string;
  local?: boolean;
}

function formatTokens(n?: number | null): string {
  if (!n || n <= 0) return "0";
  if (n >= 1000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

const PERM_LABELS: Record<string, string> = {
  plan: "Plan (read-only)",
  ask: "Ask",
  manual: "Ask",
  accept_edits: "Accept Edits",
  auto: "Auto",
};

export default function Details() {
  const machines = signal<MachineEntry[]>([]);
  const agentsMdExpanded = signal(false);
  const agentsMdContent = signal("");
  const agentsMdLoadedFor = signal<string | null>(null);
  const agentsMdSaving = signal(false);
  const agentsMdStatus = signal<string | null>(null);
  let disposed = false;
  onCleanup(() => {
    disposed = true;
  });

  void call<any>("v1.machines.list", {})
    .then((res) => {
      if (disposed) return;
      const items = Array.isArray(res) ? res : Array.isArray(res?.items) ? res.items : [];
      machines.set(items);
    })
    .catch(() => {});

  const conv = () => agent.conversation();
  const isCode = () => workspace.mode() === "code";

  effect(() => {
    const expanded = agentsMdExpanded();
    const dir = conv()?.cwd;
    if (!expanded || !dir || agentsMdLoadedFor() === dir) return;
    agentsMdLoadedFor.set(dir);
    void call<any>("v1.fs.agents_md.get", { cwd: dir })
      .then((res) => {
        if (!disposed && typeof res?.content === "string") {
          agentsMdContent.set(res.content);
        }
      })
      .catch(() => {});
  });

  const saveAgentsMd = async () => {
    const dir = conv()?.cwd;
    if (!dir || agentsMdSaving()) return;
    agentsMdSaving.set(true);
    agentsMdStatus.set(null);
    try {
      await call("v1.fs.agents_md.set", { cwd: dir, content: agentsMdContent() });
      agentsMdStatus.set("已保存 AGENTS.md");
    } catch (err: any) {
      agentsMdStatus.set(String(err?.message || err));
    } finally {
      agentsMdSaving.set(false);
    }
  };

  const runCompact = async () => {
    const cid = conv()?.id;
    if (!cid) return;
    await agent
      .send({
        conversationId: cid,
        text: "/compact",
        command: { name: "compact", kind: "agent_native" },
      })
      .catch(() => {});
  };

  const hostLabel = () => {
    const mid = conv()?.machine_id;
    if (!mid || mid === "local") return "Local";
    const found = machines().find((m) => m.machine_id === mid || m.id === mid);
    return found?.name || found?.hostname || mid;
  };

  const contextRatio = () => {
    const used = conv()?.context_tokens ?? 0;
    const win = conv()?.context_window ?? 0;
    if (!win || win <= 0) return 0;
    return Math.min(100, Math.round((used / win) * 100));
  };

  const openSubagent = (run: SubagentRunSummary) => {
    workspace
      .openPanel({
        slot: "workspace-side",
        panelId: "subagent-pane",
        payload: { runId: run.id },
      })
      .catch(() => {});
  };

  const openMemory = () => {
    workspace
      .openPanel({
        slot: "workspace-side",
        panelId: "memory",
      })
      .catch(() => {});
  };

  return (
    <View
      testID="pane-details"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: theme().background,
        borderColor: theme().border,
      }}
    >
      <View
        class="h-9 px-3 flex-row items-center justify-between border-b"
        style={{ borderColor: theme().border }}
      >
        <Text class="text-xs font-semibold" style={{ color: theme().foreground }}>
          {isCode() ? "Context & Details" : "Details"}
        </Text>
        <Button
          testID="details-close"
          class="w-7 h-7 rounded-md flex-row items-center justify-center"
          style={{ backgroundColor: "transparent", color: theme().muted }}
          hoverStyle={{ backgroundColor: theme().hover }}
          onPress={() => workspace.setDetails(false).catch(() => {})}
        >
          <Icon name="close" size={13} color={theme().muted} />
        </Button>
      </View>

      <Scroll class="flex-1">
        <View class="flex-col gap-4 p-3">
          {/* Code-only Environment + Editable AGENTS.md (hidden in Chat mode per §4.2) */}
          <If when={isCode()}>
            <View class="flex-col gap-2">
              <Text class="text-xs font-semibold" style={{ color: theme().muted }}>
                ENVIRONMENT
              </Text>
              <View
                class="flex-col gap-1.5 p-2.5 rounded-lg border"
                style={{
                  backgroundColor: theme().surface,
                  borderColor: theme().border,
                }}
              >
                <View class="flex-row items-center justify-between gap-2">
                  <View class="flex-row items-center gap-1.5">
                    <Icon name="monitor" size={12} color={theme().muted} />
                    <Text class="text-xs" style={{ color: theme().muted }}>
                      Host
                    </Text>
                  </View>
                  <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
                    {hostLabel()}
                  </Text>
                </View>

                <If when={Boolean(conv()?.cwd)}>
                  <View class="flex-row items-center justify-between gap-2">
                    <View class="flex-row items-center gap-1.5">
                      <Icon name="folder" size={12} color={theme().muted} />
                      <Text class="text-xs" style={{ color: theme().muted }}>
                        Directory
                      </Text>
                    </View>
                    <Text
                      class="text-xs font-mono"
                      style={{ color: theme().foreground }}
                      numberOfLines={1}
                    >
                      {conv()?.cwd ?? ""}
                    </Text>
                  </View>
                </If>

                <If when={Boolean(conv()?.branch)}>
                  <View class="flex-row items-center justify-between gap-2">
                    <View class="flex-row items-center gap-1.5">
                      <Icon name="gitBranch" size={12} color={theme().muted} />
                      <Text class="text-xs" style={{ color: theme().muted }}>
                        Branch
                      </Text>
                    </View>
                    <Text class="text-xs font-mono" style={{ color: theme().foreground }}>
                      {conv()?.branch ?? ""}
                    </Text>
                  </View>
                </If>

                <View
                  class="flex-row items-center justify-between pt-1 border-t"
                  style={{ borderColor: theme().border }}
                >
                  <Button
                    testID="details-agents-md-toggle"
                    class="px-1.5 py-0.5 rounded flex-row items-center gap-1"
                    style={{ backgroundColor: "transparent", color: theme().muted }}
                    hoverStyle={{ backgroundColor: theme().hover }}
                    onPress={() => agentsMdExpanded.set(!agentsMdExpanded())}
                  >
                    <Icon
                      name={agentsMdExpanded() ? "chevronDown" : "chevronRight"}
                      size={11}
                      color={theme().muted}
                    />
                    <Text class="text-xs" style={{ color: theme().muted }}>
                      AGENTS.md
                    </Text>
                  </Button>
                  <Button
                    class="px-1.5 py-0.5 rounded flex-row items-center gap-1"
                    style={{ backgroundColor: "transparent", color: theme().muted }}
                    hoverStyle={{ backgroundColor: theme().hover }}
                    onPress={openMemory}
                  >
                    <Icon name="brain" size={11} color={theme().accent} />
                    <Text class="text-xs" style={{ color: theme().accent }}>
                      Memory
                    </Text>
                  </Button>
                </View>

                <If when={agentsMdExpanded()}>
                  <View class="flex-col gap-1.5 pt-1">
                    <If
                      when={Boolean(conv()?.cwd)}
                      else={
                        <Text class="text-xs font-mono" style={{ color: theme().dim }}>
                          当前会话未绑定工作目录
                        </Text>
                      }
                    >
                      <Input
                        testID="details-agents-md-editor"
                        multiline
                        value={agentsMdContent()}
                        placeholder="# AGENTS.md..."
                        class="w-full font-mono text-xs p-2 rounded border"
                        style={{
                          minHeight: 110,
                          backgroundColor: theme().background,
                          borderColor: theme().border,
                          color: theme().foreground,
                          placeholderColor: theme().dim,
                        }}
                        onChange={(e) => agentsMdContent.set(e.value)}
                      />
                      <View class="flex-row items-center justify-between">
                        <Text class="text-xs" style={{ color: theme().done }}>
                          {agentsMdStatus() || ""}
                        </Text>
                        <Button
                          testID="details-agents-md-save"
                          disabled={agentsMdSaving()}
                          class="px-2.5 py-1 rounded"
                          style={{
                            backgroundColor: theme().accent,
                            color: theme().accent_foreground,
                          }}
                          hoverStyle={{ opacity: 0.9 }}
                          onPress={() => void saveAgentsMd()}
                        >
                          <Text class="text-xs" style={{ color: theme().accent_foreground }}>
                            {agentsMdSaving() ? "保存中…" : "保存"}
                          </Text>
                        </Button>
                      </View>
                    </If>
                  </View>
                </If>
              </View>
            </View>
          </If>

          {/* Chat-mode lightweight Project & Memory card */}
          <If when={!isCode()}>
            <View class="flex-col gap-2">
              <Text class="text-xs font-semibold" style={{ color: theme().muted }}>
                PROJECT & MEMORY
              </Text>
              <View
                class="flex-col gap-1.5 p-2.5 rounded-lg border"
                style={{ backgroundColor: theme().surface, borderColor: theme().border }}
              >
                <View class="flex-row items-center justify-between">
                  <Text class="text-xs" style={{ color: theme().muted }}>
                    Project
                  </Text>
                  <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
                    {conv()?.project_id || "General Chat"}
                  </Text>
                </View>
                <Button
                  class="px-1.5 py-1 rounded flex-row items-center gap-1.5"
                  style={{ backgroundColor: "transparent", color: theme().muted }}
                  hoverStyle={{ backgroundColor: theme().hover }}
                  onPress={openMemory}
                >
                  <Icon name="brain" size={12} color={theme().accent} />
                  <Text class="text-xs" style={{ color: theme().accent }}>
                    打开 Project Memory
                  </Text>
                </Button>
              </View>
            </View>
          </If>

          <View class="flex-col gap-2">
            <Text class="text-xs font-semibold" style={{ color: theme().muted }}>
              MODEL & CONTEXT
            </Text>
            <View
              class="flex-col gap-2 p-2.5 rounded-lg border"
              style={{
                backgroundColor: theme().surface,
                borderColor: theme().border,
              }}
            >
              <View class="flex-row items-center justify-between gap-2">
                <Text class="text-xs" style={{ color: theme().muted }}>
                  Model
                </Text>
                <Text
                  class="text-xs font-medium"
                  style={{ color: theme().foreground }}
                  numberOfLines={1}
                >
                  {conv()?.last_model_provenance?.resolvedModelName ||
                    conv()?.model ||
                    conv()?.model_family ||
                    "Default"}
                </Text>
              </View>
              <If when={isCode()}>
                <View class="flex-row items-center justify-between gap-2">
                  <Text class="text-xs" style={{ color: theme().muted }}>
                    Permission
                  </Text>
                  <Text class="text-xs font-mono" style={{ color: theme().accent }}>
                    {PERM_LABELS[conv()?.permission_mode || "ask"] || conv()?.permission_mode || "Ask"}
                  </Text>
                </View>
              </If>
              <If when={Boolean(conv()?.effort || conv()?.last_model_provenance?.resolvedEffort)}>
                <View class="flex-row items-center justify-between gap-2">
                  <Text class="text-xs" style={{ color: theme().muted }}>
                    Effort
                  </Text>
                  <Text class="text-xs" style={{ color: theme().foreground }}>
                    {conv()?.last_model_provenance?.resolvedEffort || conv()?.effort || ""}
                  </Text>
                </View>
              </If>
              <If when={Boolean(conv()?.context_window)}>
                <View class="flex-col gap-1 pt-1">
                  <View class="flex-row items-center justify-between">
                    <Text class="text-xs" style={{ color: theme().muted }}>
                      Context
                    </Text>
                    <Text class="text-xs font-mono" style={{ color: theme().dim }}>
                      {`${formatTokens(conv()?.context_tokens)} / ${formatTokens(conv()?.context_window)} (${contextRatio()}%)`}
                    </Text>
                  </View>
                  <View
                    class="w-full h-1.5 rounded-full overflow-hidden"
                    style={{ backgroundColor: theme().background }}
                  >
                    <View
                      class="h-full rounded-full"
                      style={{
                        width: `${contextRatio()}%`,
                        backgroundColor: contextRatio() > 80 ? theme().working : theme().accent,
                      }}
                    />
                  </View>
                  <If when={isCode()}>
                    <Button
                      testID="details-compact-btn"
                      class="mt-1 px-2 py-1 rounded border"
                      style={{
                        backgroundColor: "transparent",
                        color: theme().muted,
                        borderColor: theme().border,
                      }}
                      hoverStyle={{ backgroundColor: theme().hover }}
                      onPress={() => void runCompact()}
                    >
                      <Text class="font-mono text-xs" style={{ color: theme().muted }}>
                        /compact 压缩上下文
                      </Text>
                    </Button>
                  </If>
                </View>
              </If>
            </View>
          </View>

          <If when={isCode()}>
            <View class="flex-col gap-2">
              <Text class="text-xs font-semibold" style={{ color: theme().muted }}>
                CHANGES
              </Text>
              <View
                class="flex-row items-center justify-between p-2.5 rounded-lg border"
                style={{
                  backgroundColor: theme().surface,
                  borderColor: theme().border,
                }}
              >
                <Text class="text-xs" style={{ color: theme().muted }}>
                  Diff
                </Text>
                <View class="flex-row items-center gap-2">
                  <Text class="text-xs font-mono" style={{ color: theme().done }}>
                    {`+${conv()?.diff_added ?? 0}`}
                  </Text>
                  <Text class="text-xs font-mono" style={{ color: theme().blocked }}>
                    {`-${conv()?.diff_removed ?? 0}`}
                  </Text>
                </View>
              </View>
            </View>
          </If>

          <If when={(conv()?.subagent_runs?.length ?? 0) > 0}>
            <View class="flex-col gap-2">
              <Text class="text-xs font-semibold" style={{ color: theme().muted }}>
                {`SUBAGENTS (${conv()?.subagent_runs?.length ?? 0})`}
              </Text>
              <View class="flex-col gap-1">
                <Each of={conv()?.subagent_runs ?? []} key={(r) => r.id}>
                  {(run) => (
                    <Button
                      class="w-full px-2.5 py-2 rounded-lg flex-row items-center justify-between border"
                      style={{
                        backgroundColor: theme().surface,
                        borderColor: theme().border,
                        color: theme().foreground,
                      }}
                      hoverStyle={{ backgroundColor: theme().hover }}
                      onPress={() => openSubagent(run())}
                    >
                      <View class="flex-row items-center gap-1.5 flex-1">
                        <Icon name="layers" size={12} color={theme().accent} />
                        <Text
                          class="text-xs"
                          style={{ color: theme().foreground }}
                          numberOfLines={1}
                        >
                          {run().title || run().role_label || run().id}
                        </Text>
                      </View>
                      <Text class="text-xs" style={{ color: theme().dim }}>
                        {run().state}
                      </Text>
                    </Button>
                  )}
                </Each>
              </View>
            </View>
          </If>
        </View>
      </Scroll>
    </View>
  );
}
