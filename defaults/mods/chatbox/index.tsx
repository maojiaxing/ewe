import { host, mount, Scroll, signal, Text, View } from "nsh";
import { TextView } from "nsh/base";
import { theme } from "ewe";
import { Button, Icon, Input, Select } from "ewe/ui";

type ToolStep = {
  kind?: string;
  label: string;
  target?: string | null;
  meta?: string | null;
  command?: string | null;
  output?: string | null;
  detail?: string;
  status?: string;
};

function summarizeToolSteps(steps: ToolStep[]): string {
  const order: string[] = [];
  const counts: Record<string, number> = {};
  let failed = 0;
  let blocked = 0;

  for (const st of steps) {
    const kind = (st.kind || "command").toLowerCase();
    if (!(kind in counts)) {
      counts[kind] = 0;
      order.push(kind);
    }
    counts[kind] += 1;
    const status = (st.status || "done").toLowerCase();
    if (status === "failed" || status === "error") failed += 1;
    else if (status === "blocked") blocked += 1;
  }

  const phraseFor = (kind: string, n: number) => {
    switch (kind) {
      case "command": return n === 1 ? "ran a command" : `ran ${n} commands`;
      case "skill": return n === 1 ? "ran a skill" : `ran skill ${n} times`;
      case "subagent": return n === 1 ? "ran a subagent" : `ran ${n} subagents`;
      case "fetch": return n === 1 ? "fetched a page" : `fetched ${n} pages`;
      case "search_files": return "searched for files";
      case "search_text": return "searched code";
      case "search_web": return "searched the web";
      case "read": return n === 1 ? "read a file" : `read ${n} files`;
      case "edit": return n === 1 ? "edited a file" : `edited ${n} files`;
      default: return n === 1 ? "ran an action" : `ran ${n} actions`;
    }
  };

  const phrases = order.slice(0, 3).map((k) => phraseFor(k, counts[k]));
  const rest = order.slice(3);
  if (rest.length > 0) {
    const restTotal = rest.reduce((s, k) => s + counts[k], 0);
    phrases.push(`and ${restTotal} more action${restTotal > 1 ? "s" : ""}`);
  }
  let out = phrases.join(", ");
  if (failed > 0) out += `, ${failed} failed`;
  if (blocked > 0) out += `, ${blocked} blocked`;
  return out ? out.charAt(0).toUpperCase() + out.slice(1) : "";
}

function formatThinkingDuration(ms?: number | null): string {
  if (ms == null || ms < 0) return "";
  if (ms < 1000) return "<1s";
  const totalSec = Math.max(1, Math.round(ms / 1000));
  if (totalSec < 60) return `${totalSec}s`;
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
}

type ChatMessage = {
  id: string;
  role: "user" | "assistant" | "system";
  content: string;
  thinking?: string | null;
  thinking_duration_ms?: number | null;
  bot_tag?: string | null;
  turn_id?: string | null;
  steps?: ToolStep[];
};

type PendingPermission = {
  request_id: string;
  summary: string;
};

type AgentModelOption = {
  model_id: string;
  name: string;
  description?: string | null;
};

type AgentEffortOption = {
  value: string;
  name: string;
  description?: string | null;
};

type Conversation = {
  id: string;
  title?: string;
  project_id?: string | null;
  machine_id?: string | null;
  profile_id?: string | null;
  cwd?: string | null;
  active_bot_tag?: string | null;
  model?: string | null;
  available_models?: AgentModelOption[];
  effort?: string | null;
  available_efforts?: AgentEffortOption[];
  permission_mode?: string;
  branch?: string | null;
  context_tokens?: number;
  diff_added?: number;
  diff_removed?: number;
  turn_state?: string | null;
  active_turn_id?: string | null;
  messages: ChatMessage[];
  pending_permissions: PendingPermission[];
};

type MachineItem = {
  machine_id: string;
  name: string;
  os?: string;
  online?: boolean;
  is_local?: boolean;
};

type AgentProfileItem = {
  profile_id: string;
  display_name?: string | null;
  available?: boolean;
  auth_status?: string;
  version?: string | null;
};

type DirEntry = {
  name: string;
  path: string;
};

type ProjectItem = {
  id: string;
  name: string;
  instructions?: string;
  workspace_path?: string | null;
};

type BotItem = {
  id: string;
  tag: string;
  name: string;
  model?: string | null;
};

function getGreeting(): string {
  const hour = new Date().getHours();
  if (hour < 12) return "Good morning";
  if (hour < 18) return "Good afternoon";
  return "Good evening";
}

function ChatboxMod() {
  const colors = theme();
  const sidebarHidden = signal(false);
  const inspectorOpen = signal(true);
  const instructionsOpen = signal(false);
  const instructionsDraft = signal("");
  const expandedThinking = signal<Record<string, boolean>>({});
  const expandedTraces = signal<Record<string, boolean>>({});
  const expandedSteps = signal<Record<string, boolean>>({});
  const conversation = signal<Conversation>({
    id: (host.params?.conversationId as string) || "session-1",
    permission_mode: "manual",
    branch: "main",
    context_tokens: 0,
    diff_added: 0,
    diff_removed: 0,
    messages: [],
    pending_permissions: [],
  });
  const projects = signal<ProjectItem[]>([]);
  const bots = signal<BotItem[]>([]);
  const machines = signal<MachineItem[]>([
    { machine_id: "local", name: "This computer", online: true, is_local: true },
  ]);
  const localMachineId = signal<string>("local");
  const agentProfiles = signal<AgentProfileItem[]>([]);
  const localDirs = signal<DirEntry[]>([]);
  const selectedMachineId = signal<string | null>(null);
  const selectedProfileId = signal<string | null>(null);
  const selectedCwd = signal<string | null>(null);
  const selectedProjectId = signal<string | null>((host.params?.projectId as string) || null);
  const selectedModel = signal<string | null>(null);
  const selectedEffort = signal<string | null>(null);
  const draft = signal("");
  const sending = signal(false);

  const toggleThinking = (msgId: string, currentOpen: boolean) => {
    expandedThinking.update((prev) => ({ ...prev, [msgId]: !currentOpen }));
  };

  const toggleTrace = (msgId: string) => {
    expandedTraces.update((prev) => ({ ...prev, [msgId]: !prev[msgId] }));
  };

  const toggleStep = (stepKey: string) => {
    expandedSteps.update((prev) => ({ ...prev, [stepKey]: !prev[stepKey] }));
  };

  let threadScroll: any = null;
  let stickToBottom = true;

  const scrollToBottom = (animated = false) => {
    if (!stickToBottom) return;
    setTimeout(() => {
      threadScroll?.scrollToEnd?.({ animated });
    }, 0);
  };

  const handleThreadScroll = (e: any) => {
    const contentH = e?.contentSize?.height ?? 0;
    const viewH = e?.size?.height ?? 0;
    const offsetY = e?.offset?.y ?? 0;
    if (contentH <= 0 || viewH <= 0) return;
    stickToBottom = contentH - offsetY - viewH <= 48;
  };

  const applyAgentState = (payload: any) => {
    const conv = payload?.conversation ?? (payload?.id ? payload : null);
    if (conv) {
      const switched = conv.id !== conversation().id;
      conversation.set({
        permission_mode: "manual",
        branch: "main",
        context_tokens: 0,
        diff_added: 0,
        diff_removed: 0,
        ...conv,
      });
      if (conv.project_id !== undefined) selectedProjectId.set(conv.project_id || null);
      if (conv.machine_id !== undefined) {
        selectedMachineId.set(conv.machine_id && conv.machine_id !== localMachineId() ? conv.machine_id : null);
      }
      if (conv.profile_id !== undefined) selectedProfileId.set(conv.profile_id || null);
      if (conv.cwd !== undefined) selectedCwd.set(conv.cwd || null);
      if (conv.model !== undefined) selectedModel.set(conv.model || null);
      if (conv.effort !== undefined) selectedEffort.set(conv.effort || null);
      if (switched) stickToBottom = true;
      scrollToBottom(false);
    }
  };

  const loadMachines = async () => {
    try {
      const res = await host.call<any>("v1.machines.list", {});
      if (res?.local_machine_id) localMachineId.set(res.local_machine_id);
      if (Array.isArray(res?.items) && res.items.length > 0) {
        machines.set(res.items);
      }
    } catch {}
  };

  const loadProfiles = async (machineId?: string | null, refreshFlag = false) => {
    try {
      const target = machineId && machineId !== localMachineId() ? machineId : undefined;
      const res = await host.call<any>("v1.agent.profiles.list", {
        machine: target,
        refresh: refreshFlag,
      });
      if (Array.isArray(res?.items)) agentProfiles.set(res.items);
    } catch {}
  };

  const loadLocalDirs = async () => {
    try {
      const res = await host.call<any>("v1.fs.list_dirs", {});
      if (Array.isArray(res?.dirs)) localDirs.set(res.dirs);
    } catch {}
  };

  const refresh = async () => {
    try {
      const state = await host.call<any>("v1.agent.active.get", {});
      applyAgentState(state);
    } catch {}
    try {
      const shellState = await host.call<any>("v1.state.get", {});
      if (typeof shellState?.sidebar_hidden === "boolean") {
        sidebarHidden.set(shellState.sidebar_hidden);
      }
    } catch {}
    try {
      const list = await host.call<ProjectItem[]>("v1.projects.list", {});
      if (Array.isArray(list)) projects.set(list);
    } catch {}
    try {
      const list = await host.call<BotItem[]>("v1.bots.list", {});
      if (Array.isArray(list)) bots.set(list);
    } catch {}
    await Promise.all([loadMachines(), loadProfiles(selectedMachineId()), loadLocalDirs()]);
  };

  host.on("v1.agent.changed", applyAgentState);
  host.on("v1.agent.profiles.changed", (payload: any) => {
    if (Array.isArray(payload?.items)) agentProfiles.set(payload.items);
  });
  host.on("v1.connection.changed", () => {
    loadMachines();
  });
  host.on("v1.projects.changed", (list: any) => {
    if (Array.isArray(list)) projects.set(list);
  });
  host.on("v1.bots.changed", (list: any) => {
    if (Array.isArray(list)) bots.set(list);
  });
  host.on("v1.state.changed", (s: any) => {
    if (typeof s?.sidebar_hidden === "boolean") {
      sidebarHidden.set(s.sidebar_hidden);
    }
  });

  const togglePermissionMode = async () => {
    const cur = conversation();
    const nextMode = cur.permission_mode === "auto" ? "manual" : "auto";
    await host.call("v1.agent.update", {
      conversationId: cur.id,
      permissionMode: nextMode,
    });
    await refresh();
  };

  const sendMessage = async () => {
    const raw = draft().trim();
    if (!raw || sending()) return;
    if (raw === "/clear") {
      draft.set("");
      await host.call("v1.agent.active.set", { conversationId: null });
      return;
    }
    if (raw === "/mode") {
      draft.set("");
      await togglePermissionMode();
      return;
    }
    const tagMatch = raw.match(/^@([a-zA-Z0-9_-]+)\s+/);
    const botTag = tagMatch ? tagMatch[1] : undefined;
    const text = tagMatch ? raw.slice(tagMatch[0].length) : raw;
    if (!text.trim()) return;

    draft.set("");
    sending.set(true);
    stickToBottom = true;
    try {
      const res = await host.call<any>("v1.agent.send", {
        conversationId: conversation().id,
        projectId: selectedProjectId() || undefined,
        machineId: selectedMachineId() || undefined,
        profileId: selectedProfileId() || undefined,
        cwd: selectedCwd() || undefined,
        botTag,
        model: selectedModel() || undefined,
        effort: selectedEffort() || undefined,
        text,
      });
      if (res?.conversation) conversation.set(res.conversation);
      scrollToBottom(false);
    } finally {
      sending.set(false);
    }
  };

  const approve = async (requestId: string, allow: boolean) => {
    await host.call("v1.agent.approve", {
      conversationId: conversation().id,
      requestId,
      allow,
    });
    await refresh();
  };

  const cancelTurn = async () => {
    await host.call("v1.agent.cancel", { conversationId: conversation().id });
    await refresh();
  };

  const machineOptions = () =>
    machines().map((m) => ({
      value: m.is_local ? "" : m.machine_id,
      title: m.name || m.machine_id,
    }));

  const agentOptions = () => [
    { value: "", title: "Auto agent" },
    ...agentProfiles().map((p) => {
      const label = p.display_name || p.profile_id;
      const suffix = !p.available
        ? " (unavailable)"
        : p.auth_status === "missing_credentials"
          ? " (needs auth)"
          : "";
      return {
        value: p.profile_id,
        title: `${label}${suffix}`,
      };
    }),
  ];

  const folderOptions = () => [
    { value: "", title: "Choose folder" },
    ...projects().map((p) => ({
      value: `project:${p.id}`,
      title: p.workspace_path ? `${p.name} (${p.workspace_path})` : p.name,
      group: "Projects",
    })),
    ...localDirs().map((d) => ({
      value: `dir:${d.path}`,
      title: d.name,
      group: "Folders",
    })),
  ];

  const currentFolderValue = () => {
    if (selectedProjectId()) return `project:${selectedProjectId()}`;
    if (selectedCwd()) return `dir:${selectedCwd()}`;
    return "";
  };

  const onSelectFolder = async (val: string | null) => {
    if (!val) {
      selectedProjectId.set(null);
      selectedCwd.set(null);
      await host.call("v1.agent.update", {
        conversationId: conversation().id,
        projectId: null,
        cwd: null,
      }).catch(() => {});
      return;
    }
    if (val.startsWith("project:")) {
      const pid = val.slice("project:".length);
      const proj = projects().find((p) => p.id === pid);
      selectedProjectId.set(pid);
      selectedCwd.set(proj?.workspace_path || null);
      await host.call("v1.agent.update", {
        conversationId: conversation().id,
        projectId: pid,
        cwd: proj?.workspace_path || null,
      }).catch(() => {});
    } else if (val.startsWith("dir:")) {
      const dirPath = val.slice("dir:".length);
      selectedProjectId.set(null);
      selectedCwd.set(dirPath);
      await host.call("v1.agent.update", {
        conversationId: conversation().id,
        projectId: null,
        cwd: dirPath,
      }).catch(() => {});
    }
  };

  const modelAndEffortOptions = () => {
    const models = conversation().available_models ?? [];
    const efforts = conversation().available_efforts ?? [];
    const curModel = selectedModel() ?? "";
    const curEffort = selectedEffort() ?? "";

    const modelItems = [
      {
        value: "model:",
        title: `${curModel === "" ? "✓ " : ""}Default model`,
        group: "Models",
      },
      ...models.map((m) => ({
        value: `model:${m.model_id}`,
        title: `${curModel === m.model_id ? "✓ " : ""}${m.name || m.model_id}`,
        group: "Models",
      })),
    ];
    if (curModel && !models.some((m) => m.model_id === curModel)) {
      modelItems.push({
        value: `model:${curModel}`,
        title: `✓ ${curModel}`,
        group: "Models",
      });
    }

    if (efforts.length === 0) return modelItems;

    const effortItems = efforts.map((e) => ({
      value: `effort:${e.value}`,
      title: `${curEffort === e.value ? "✓ " : ""}${e.name || e.value}`,
      group: "Effort",
    }));

    return [...modelItems, ...effortItems];
  };

  const modelAndEffortLabel = () => {
    const curModel = selectedModel();
    const matchedModel = (conversation().available_models ?? []).find(
      (m) => m.model_id === curModel,
    );
    const modelName = curModel ? matchedModel?.name || curModel : "Default model";
    const curEffort = selectedEffort();
    const matchedEffort = (conversation().available_efforts ?? []).find(
      (e) => e.value === curEffort,
    );
    const effortName = curEffort ? matchedEffort?.name || curEffort : "";
    return effortName ? `${modelName} · ${effortName}` : modelName;
  };

  const onSelectModelOrEffort = async (val: string | null) => {
    if (!val) return;
    if (val.startsWith("model:")) {
      const next = val.slice("model:".length) || null;
      selectedModel.set(next);
      await host.call("v1.agent.update", {
        conversationId: conversation().id,
        model: next,
      }).catch(() => {});
    } else if (val.startsWith("effort:")) {
      const next = val.slice("effort:".length) || null;
      selectedEffort.set(next);
      await host.call("v1.agent.update", {
        conversationId: conversation().id,
        effort: next,
      }).catch(() => {});
    }
  };

  const isRunning = () => sending() || conversation().turn_state === "running";

  const thinkingMarkdownStyles = () => ({
    root: { color: colors.muted, fontSize: 13.5, lineHeight: 22 },
    paragraph: { color: colors.muted },
    strong: { color: colors.foreground, fontWeight: "600" },
    blockquote: { borderColor: colors.border, color: colors.dim },
    listMarker: { color: colors.dim },
    link: { color: colors.accent },
    code: {
      backgroundColor: colors.raised,
      color: colors.muted,
      borderRadius: 4,
      paddingHorizontal: 4,
      fontSize: 12.5,
    },
    codeBlock: {
      backgroundColor: colors.surface,
      borderColor: colors.border,
      borderWidth: 1,
      borderRadius: 8,
      padding: 10,
    },
    codeBlockCode: {
      color: colors.muted,
      fontSize: 12.5,
      lineHeight: 20,
    },
  });

  const markdownStyles = () => ({
    root: { color: colors.foreground, fontSize: 14, lineHeight: 23 },
    paragraph: { color: colors.foreground },
    heading1: { color: colors.foreground, fontSize: 17, fontWeight: "600" },
    heading2: { color: colors.foreground, fontSize: 15.5, fontWeight: "600" },
    heading3: { color: colors.foreground, fontSize: 14.5, fontWeight: "600" },
    strong: { color: colors.foreground, fontWeight: "600" },
    blockquote: { borderColor: colors.input, color: colors.muted },
    listMarker: { color: colors.dim },
    link: { color: colors.accent },
    code: {
      backgroundColor: colors.raised,
      color: colors.foreground,
      borderRadius: 5,
      paddingHorizontal: 5,
      fontSize: 12.5,
    },
    codeBlock: {
      backgroundColor: colors.surface,
      borderColor: colors.border,
      borderWidth: 1,
      borderRadius: 10,
      padding: 12,
    },
    codeBlockCode: {
      color: colors.foreground,
      fontSize: 12.5,
      lineHeight: 20,
    },
  });

  const renderPermissionSwitch = () => {
    const isAuto = conversation().permission_mode === "auto";
    return (
      <Button
        variant="ghost"
        class="px-1.5 py-0.5 rounded-md flex-row items-center gap-1.5"
        onPress={togglePermissionMode}
      >
        <View
          class="w-7 h-4 rounded-full flex-row items-center px-0.5"
          style={{
            backgroundColor: isAuto ? colors.done : colors.input,
            justifyContent: isAuto ? "flex-end" : "flex-start",
          }}
        >
          <View
            class="w-3 h-3 rounded-full"
            style={{ backgroundColor: isAuto ? "#ffffff" : colors.muted }}
          />
        </View>
        <Text
          class="text-xs font-medium"
          style={{ color: isAuto ? colors.done : colors.accent }}
        >
          {isAuto ? "Auto" : "Manual"}
        </Text>
      </Button>
    );
  };

  const Composer = (props: { docked: boolean }) => (
    <View class="flex-col w-full gap-1.5">
      {props.docked ? (
          <View
            class="flex-row items-center rounded-xl border px-2.5 py-2 gap-2"
            style={{
              backgroundColor: colors.raised,
              borderColor: colors.border,
            }}
          >
            <Button
              variant="icon"
              onPress={() => {
                const cur = draft();
                if (!cur.startsWith("/")) draft.set(`/${cur}`);
              }}
            >
              <Icon name="plus" size={16} color={colors.muted} />
            </Button>
            <Input
              multiline
              autoFocus
              value={draft()}
              placeholder="Type / for commands"
              onChangeText={(t: string) => draft.set(t)}
              onSubmit={sendMessage}
              class="flex-1 text-sm py-0.5"
              style={{
                backgroundColor: "transparent",
                borderColor: "transparent",
                borderWidth: 0,
                color: colors.foreground,
              }}
            />
            {isRunning() ? (
              <Button
                variant="accent"
                class="w-7 h-7 rounded-lg flex-row items-center justify-center"
                onPress={cancelTurn}
              >
                <Icon name="stop" size={13} color={colors.accent_foreground} />
              </Button>
            ) : (
              <Button
                variant="accent"
                class="w-7 h-7 rounded-lg flex-row items-center justify-center"
                style={{ opacity: draft().trim().length > 0 ? 1 : 0.45 }}
                onPress={sendMessage}
              >
                <Icon name="arrowUp" size={16} color={colors.accent_foreground} />
              </Button>
            )}
          </View>
        ) : (
          <View
            class="flex-col rounded-2xl border p-3.5 gap-2.5"
            style={{
              backgroundColor: colors.raised,
              borderColor: colors.border,
            }}
          >
            <Input
              multiline
              autoFocus
              value={draft()}
              placeholder="How can I help you today? (@bot to mention)"
              onChangeText={(t: string) => draft.set(t)}
              onSubmit={sendMessage}
              class="w-full text-sm min-h-11"
              style={{
                backgroundColor: "transparent",
                borderColor: "transparent",
                borderWidth: 0,
                color: colors.foreground,
              }}
            />
            <View class="flex-row items-center justify-between">
              <Button
                variant="icon"
                onPress={() => {
                  const cur = draft();
                  if (!cur.startsWith("/")) draft.set(`/${cur}`);
                }}
              >
                <Icon name="plus" size={16} color={colors.muted} />
              </Button>
              {isRunning() ? (
                <Button
                  variant="accent"
                  class="w-8 h-8 rounded-lg flex-row items-center justify-center"
                  onPress={cancelTurn}
                >
                  <Icon name="stop" size={13} color={colors.accent_foreground} />
                </Button>
              ) : (
                <Button
                  variant="accent"
                  class="w-8 h-8 rounded-lg flex-row items-center justify-center"
                  style={{ opacity: draft().trim().length > 0 ? 1 : 0.45 }}
                  onPress={sendMessage}
                >
                  <Icon name="arrowUp" size={16} color={colors.accent_foreground} />
                </Button>
              )}
            </View>
          </View>
        )}

        <View class="flex-row items-center justify-between px-1 pt-0.5 gap-2">
          <View class="flex-row items-center gap-2">
            <View class="flex-row items-center gap-1">
              <Icon name="monitor" size={14} color={colors.muted} />
              <Select
                items={machineOptions()}
                value={selectedMachineId() ?? ""}
                placeholder="This computer"
                onChange={async (val: string | null) => {
                  const next = val || null;
                  selectedMachineId.set(next);
                  await host.call("v1.agent.update", {
                    conversationId: conversation().id,
                    machineId: next,
                  }).catch(() => {});
                  loadProfiles(next);
                }}
              />
            </View>
            <View class="flex-row items-center gap-1">
              <Icon name="spark" size={14} color={colors.muted} />
              <Select
                items={agentOptions()}
                value={selectedProfileId() ?? ""}
                placeholder="Auto agent"
                onChange={async (val: string | null) => {
                  const next = val || null;
                  selectedProfileId.set(next);
                  await host.call("v1.agent.update", {
                    conversationId: conversation().id,
                    profileId: next,
                  }).catch(() => {});
                }}
              />
            </View>
            <View class="flex-row items-center gap-1">
              <Icon name="folder" size={14} color={colors.muted} />
              <Select
                items={folderOptions()}
                value={currentFolderValue()}
                placeholder="Choose folder"
                searchable
                onChange={onSelectFolder}
              />
            </View>
          </View>
          <View class="flex-row items-center gap-2.5">
            <Select
              items={modelAndEffortOptions()}
              value={`model:${selectedModel() ?? ""}`}
              onChange={onSelectModelOrEffort}
              trigger={
                <View class="flex-row items-center gap-1.5 px-2 py-1 rounded-md">
                  <Text
                    class="text-xs"
                    style={{
                      color:
                        selectedModel() || selectedEffort()
                          ? colors.foreground
                          : colors.muted,
                    }}
                  >
                    {modelAndEffortLabel()}
                  </Text>
                  <Icon name="chevronDown" size={13} color={colors.dim} />
                </View>
              }
            />
            {props.docked ? renderPermissionSwitch() : null}
          </View>
        </View>
      </View>
  );

  const renderMessage = (m: ChatMessage) => {
    if (m.role === "user") {
      return (
        <View class="w-full flex-row justify-end">
          <View
            class="px-4 py-2.5 rounded-2xl border"
            style={{
              maxWidth: 560,
              backgroundColor: colors.raised,
              borderColor: colors.border,
            }}
          >
            <Text
              class="text-sm"
              style={{ color: colors.foreground, lineHeight: 22, userSelect: "text" }}
            >
              {m.content}
            </Text>
          </View>
        </View>
      );
    }

    const traceOpen = Boolean(expandedTraces()[m.id]);
    const hasThinking = Boolean(m.thinking && m.thinking.trim().length > 0);
    const isThinkingLive =
      isRunning() &&
      Boolean(m.turn_id) &&
      m.turn_id === conversation().active_turn_id &&
      !m.content &&
      (!m.steps || m.steps.length === 0);
    const thinkingOpen =
      m.id in expandedThinking()
        ? Boolean(expandedThinking()[m.id])
        : isThinkingLive;
    const durationLabel = formatThinkingDuration(m.thinking_duration_ms);
    const thinkingHeading = isThinkingLive
      ? "Thinking..."
      : durationLabel
        ? `Thought for ${durationLabel}`
        : "Thought process";

    return (
      <View class="w-full flex-col gap-2.5">
        {hasThinking || (m.steps && m.steps.length > 0) ? (
          <View class="w-full flex-col items-start gap-1">
            {hasThinking ? (
              <View class="w-full flex-col items-start gap-1">
                <Button
                  variant="ghost"
                  class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5"
                  onPress={() => toggleThinking(m.id, thinkingOpen)}
                >
                  {isThinkingLive ? (
                    <Icon name="spark" size={14} color={colors.accent} />
                  ) : null}
                  <Text
                    class="text-sm"
                    style={{ color: isThinkingLive ? colors.foreground : colors.muted }}
                  >
                    {thinkingHeading}
                  </Text>
                  <Icon
                    name={thinkingOpen ? "chevronDown" : "chevronRight"}
                    size={14}
                    color={colors.dim}
                  />
                </Button>

                {thinkingOpen ? (
                  <View
                    class="w-full ml-1 pl-3.5 py-1 border-l"
                    style={{ borderColor: isThinkingLive ? colors.accent : colors.border }}
                  >
                    <TextView
                      markdown={m.thinking || ""}
                      selectable
                      styles={thinkingMarkdownStyles()}
                    />
                  </View>
                ) : null}
              </View>
            ) : null}

            {m.steps && m.steps.length > 0 ? (
              <View class="w-full flex-col items-start gap-1">
                <Button
                  variant="ghost"
                  class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5"
                  onPress={() => toggleTrace(m.id)}
                >
                  <Text class="text-sm" style={{ color: colors.muted }}>
                    {summarizeToolSteps(m.steps)}
                  </Text>
                  <Icon
                    name={traceOpen ? "chevronDown" : "chevronRight"}
                    size={14}
                    color={colors.dim}
                  />
                </Button>

                {traceOpen ? (
                  <View
                    class="w-full flex-col items-start gap-1.5 ml-1 pl-3.5 py-1 border-l"
                    style={{ borderColor: colors.border }}
                  >
                    {m.steps.map((st, idx) => {
                      const stepKey = `${m.id}:${idx}`;
                      const hasPanel = Boolean(st.command || st.output || st.detail);
                      const stepExpanded = hasPanel && Boolean(expandedSteps()[stepKey]);
                      const status = (st.status || "done").toLowerCase();
                      const statusColor =
                        status === "failed" || status === "error"
                          ? colors.blocked
                          : status === "running"
                            ? colors.working
                            : colors.dim;

                      return (
                        <View
                          class={
                            stepExpanded
                              ? "w-full flex-col items-start rounded-lg border p-3 gap-2"
                              : "w-full flex-col items-start"
                          }
                          style={
                            stepExpanded
                              ? {
                                  backgroundColor: colors.surface,
                                  borderColor:
                                    status === "failed" || status === "error"
                                      ? colors.blocked
                                      : colors.border,
                                }
                              : {}
                          }
                        >
                          <Button
                            variant="ghost"
                            class="self-start px-0 py-0.5 rounded-md flex-row items-center justify-start gap-1.5 flex-wrap"
                            onPress={() => {
                              if (hasPanel) toggleStep(stepKey);
                            }}
                          >
                            <Text class="text-sm" style={{ color: colors.muted }}>
                              {st.label}
                            </Text>
                            {st.target ? (
                              <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                                {st.target}
                              </Text>
                            ) : null}
                            {st.meta ? (
                              <Text class="text-sm" style={{ color: colors.dim }}>
                                {st.meta.startsWith("(") ? st.meta : `· ${st.meta}`}
                              </Text>
                            ) : null}
                            {status === "failed" || status === "error" ? (
                              <Text class="text-sm font-medium" style={{ color: statusColor }}>
                                Failed
                              </Text>
                            ) : status === "blocked" ? (
                              <Text class="text-sm font-medium" style={{ color: statusColor }}>
                                Blocked
                              </Text>
                            ) : status === "running" ? (
                              <Text class="text-sm font-medium" style={{ color: statusColor }}>
                                Running…
                              </Text>
                            ) : null}
                            {hasPanel ? (
                              <Icon
                                name={stepExpanded ? "chevronDown" : "chevronRight"}
                                size={13}
                                color={colors.dim}
                              />
                            ) : null}
                          </Button>

                          {stepExpanded ? (
                            <View class="w-full flex-col gap-1.5">
                              {st.command ? (
                                <View
                                  class="w-full px-3 py-2 rounded-lg border flex-row items-start gap-2"
                                  style={{
                                    backgroundColor: colors.background,
                                    borderColor: colors.border,
                                  }}
                                >
                                  <Text
                                    class="font-mono"
                                    style={{ color: colors.dim, fontSize: 13, lineHeight: 20 }}
                                  >
                                    $
                                  </Text>
                                  <Text
                                    class="font-mono flex-1"
                                    style={{
                                      color: colors.foreground,
                                      fontSize: 13,
                                      lineHeight: 20,
                                      userSelect: "text",
                                    }}
                                  >
                                    {st.command}
                                  </Text>
                                </View>
                              ) : null}
                              {st.output ? (
                                <Text
                                  class="font-mono px-1"
                                  style={{
                                    color: colors.muted,
                                    fontSize: 13,
                                    lineHeight: 20,
                                    userSelect: "text",
                                  }}
                                >
                                  {st.output}
                                </Text>
                              ) : null}
                              {st.detail ? (
                                <Text
                                  class="px-1"
                                  style={{
                                    color: colors.muted,
                                    fontSize: 13,
                                    lineHeight: 20,
                                    userSelect: "text",
                                  }}
                                >
                                  {st.detail}
                                </Text>
                              ) : null}
                            </View>
                          ) : null}
                        </View>
                      );
                    })}
                  </View>
                ) : null}
              </View>
            ) : null}
          </View>
        ) : null}

        {m.content ? (
          <TextView markdown={m.content} selectable styles={markdownStyles()} />
        ) : null}
      </View>
    );
  };

  refresh();

  return (
    <View
      class="flex-1 flex-col"
      style={{ backgroundColor: colors.background }}
    >
      {/* Top chrome when sidebar is collapsed or session active */}
      {sidebarHidden() || conversation().messages.length > 0 ? (
        <View
          class="h-11 flex-row items-center justify-between px-4 border-b"
          style={{ borderColor: colors.border }}
        >
          <View class="flex-row items-center gap-2">
            {sidebarHidden() ? (
              <Button
                variant="icon"
                onPress={() =>
                  host.call("v1.command.run", {
                    name: "layout.toggle",
                    args: { id: "sidebar" },
                  })
                }
              >
                <Icon name="sidebar" size={16} color={colors.muted} />
              </Button>
            ) : null}
            <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
              {conversation().title || ""}
            </Text>
          </View>
          {conversation().messages.length > 0 ? (
            <Button
              variant="icon"
              onPress={() => inspectorOpen.update((v) => !v)}
            >
              <Icon
                name="panelRight"
                size={16}
                color={inspectorOpen() ? colors.foreground : colors.muted}
              />
            </Button>
          ) : null}
        </View>
      ) : null}

      {conversation().messages.length === 0 ? (
        <View class="flex-1 flex-col items-center justify-center px-6 pb-12">
          <View class="flex-col items-center w-full gap-6" style={{ maxWidth: 680 }}>
            <View class="flex-row items-center gap-3">
              <Icon name="spark" size={30} color={colors.accent} />
              <Text class="text-3xl" style={{ color: colors.foreground }}>
                {getGreeting()}
              </Text>
            </View>
            <Composer docked={false} />
          </View>
        </View>
      ) : (
        <View class="flex-1 flex-row">
          {/* Left chat thread */}
          <View class="flex-1 flex-col items-center">
            <Scroll
              ref={(el: any) => {
                threadScroll = el;
                if (el && stickToBottom) scrollToBottom(false);
              }}
              onScroll={handleThreadScroll}
              class="flex-1 w-full"
            >
              <View class="w-full flex-col items-center px-7 pt-5 pb-8">
                <View selectable class="flex-col w-full gap-5" style={{ maxWidth: 760 }}>
                  {conversation().messages.map((m) => renderMessage(m))}

                  {(() => {
                    if (!isRunning()) return null;
                    const msgs = conversation().messages;
                    const last = msgs[msgs.length - 1];
                    const hasActiveAssistant =
                      last &&
                      last.role === "assistant" &&
                      (!conversation().active_turn_id ||
                        last.turn_id === conversation().active_turn_id);
                    if (hasActiveAssistant) return null;
                    return (
                      <View class="flex-row items-center gap-1.5 px-0 py-1">
                        <Icon name="spark" size={14} color={colors.accent} />
                        <Text class="text-sm" style={{ color: colors.muted }}>
                          Thinking...
                        </Text>
                      </View>
                    );
                  })()}

                  {conversation().pending_permissions.map((perm) => (
                    <View
                      class="p-3.5 rounded-xl border gap-2.5"
                      style={{
                        backgroundColor: colors.popover,
                        borderColor: colors.accent,
                      }}
                    >
                      <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                        Permission required: {perm.summary}
                      </Text>
                      <View class="flex-row gap-2">
                        <Button
                          variant="accent"
                          label="Allow"
                          onPress={() => approve(perm.request_id, true)}
                        />
                        <Button
                          variant="surface"
                          label="Deny"
                          onPress={() => approve(perm.request_id, false)}
                        />
                      </View>
                    </View>
                  ))}
                </View>
              </View>
            </Scroll>

            <View class="w-full px-7 pt-1 pb-3 items-center">
              <View class="w-full" style={{ maxWidth: 760 }}>
                <Composer docked={true} />
              </View>
            </View>
          </View>

          {/* Right Environment / Context / Changes inspector panel */}
          {inspectorOpen() ? (
            <View
              class="flex-col border-l"
              style={{
                width: 268,
                borderColor: colors.border,
                backgroundColor: colors.background,
              }}
            >
              <Scroll class="flex-1">
                <View class="flex-col p-4 gap-4">
                  <View class="flex-col gap-2">
                    <Text class="text-xs font-medium" style={{ color: colors.dim }}>
                      Environment
                    </Text>
                    <View class="flex-row items-center gap-2">
                      <Icon name="monitor" size={15} color={colors.muted} />
                      <Text class="text-xs" style={{ color: colors.foreground }}>
                        This computer
                      </Text>
                    </View>
                    <View class="flex-row items-center gap-2">
                      <Icon name="gitBranch" size={15} color={colors.muted} />
                      <Text class="text-xs" style={{ color: colors.foreground }}>
                        {conversation().branch || "main"}
                      </Text>
                    </View>
                    <Button
                      variant="ghost"
                      class="w-full px-1.5 py-1 rounded-md flex-row items-center justify-between"
                      onPress={() => {
                        const proj = projects().find((p) => p.id === selectedProjectId());
                        instructionsDraft.set(proj?.instructions || "");
                        instructionsOpen.update((v) => !v);
                      }}
                    >
                      <View class="flex-row items-center gap-2">
                        <Icon name="fileText" size={15} color={colors.muted} />
                        <Text class="text-xs" style={{ color: colors.foreground }}>
                          Instructions
                        </Text>
                      </View>
                      <View class="flex-row items-center gap-1">
                        <Text class="text-xs" style={{ color: colors.dim }}>
                          AGENTS.md
                        </Text>
                        <Icon name="chevronRight" size={12} color={colors.dim} />
                      </View>
                    </Button>
                    {instructionsOpen() ? (
                      <View
                        class="flex-col p-2.5 gap-2 rounded-lg border"
                        style={{
                          backgroundColor: colors.surface,
                          borderColor: colors.border,
                        }}
                      >
                        <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                          AGENTS.md
                        </Text>
                        <Input
                          multiline
                          value={instructionsDraft()}
                          placeholder="# AGENTS.md"
                          class="px-2 py-1.5 rounded-md border text-xs min-h-16"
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
                            label="Save"
                            onPress={async () => {
                              const existing = projects().find((p) => p.id === selectedProjectId());
                              const id = existing ? existing.id : `proj-${Date.now()}`;
                              await host.call("v1.projects.upsert", {
                                id,
                                name: existing ? existing.name : (conversation().branch || "Workspace"),
                                description: "",
                                instructions: instructionsDraft(),
                                workspace_path: existing?.workspace_path ?? null,
                                knowledge_refs: ["AGENTS.md"],
                              });
                              selectedProjectId.set(id);
                              instructionsOpen.set(false);
                              await refresh();
                            }}
                          />
                        </View>
                      </View>
                    ) : null}
                  </View>

                  <View
                    class="flex-col gap-2 border-t pt-4"
                    style={{ borderColor: colors.border }}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.dim }}>
                      Context
                    </Text>
                    <View
                      class="w-full h-1.5 rounded-full overflow-hidden"
                      style={{ backgroundColor: colors.raised }}
                    >
                      <View
                        class="h-1.5 rounded-full"
                        style={{
                          backgroundColor: colors.accent,
                          width: `${Math.min(
                            100,
                            Math.max(4, Math.round(((conversation().context_tokens || 0) / 200000) * 100)),
                          )}%`,
                        }}
                      />
                    </View>
                    <Text class="text-xs" style={{ color: colors.muted }}>
                      ~{conversation().context_tokens || 0} tokens · {conversation().messages.length} msgs
                    </Text>
                  </View>

                  <View
                    class="flex-col gap-2 border-t pt-4"
                    style={{ borderColor: colors.border }}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.dim }}>
                      Changes
                    </Text>
                    <View class="flex-row items-center gap-2">
                      <Text class="text-xs font-mono font-medium" style={{ color: colors.done }}>
                        +{conversation().diff_added || 0}
                      </Text>
                      <Text class="text-xs font-mono font-medium" style={{ color: colors.blocked }}>
                        -{conversation().diff_removed || 0}
                      </Text>
                    </View>
                  </View>
                </View>
              </Scroll>
            </View>
          ) : null}
        </View>
      )}
    </View>
  );
}

mount(ChatboxMod);
