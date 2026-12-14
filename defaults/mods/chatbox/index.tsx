import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme } from "ewe";
import { Input, Select } from "ewe/ui";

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

type ChatMessage = {
  id: string;
  role: "user" | "assistant" | "system";
  content: string;
  bot_tag?: string | null;
  steps?: ToolStep[];
};

type PendingPermission = {
  request_id: string;
  summary: string;
};

type Conversation = {
  id: string;
  title?: string;
  project_id?: string | null;
  active_bot_tag?: string | null;
  model?: string | null;
  permission_mode?: string;
  branch?: string | null;
  context_tokens?: number;
  diff_added?: number;
  diff_removed?: number;
  turn_state?: string | null;
  messages: ChatMessage[];
  pending_permissions: PendingPermission[];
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
  const selectedProjectId = signal<string | null>((host.params?.projectId as string) || null);
  const selectedBotTag = signal<string | null>(null);
  const draft = signal("");
  const sending = signal(false);

  const applyAgentState = (payload: any) => {
    const conv = payload?.conversation ?? (payload?.id ? payload : null);
    if (conv) {
      conversation.set({
        permission_mode: "manual",
        branch: "main",
        context_tokens: 0,
        diff_added: 0,
        diff_removed: 0,
        ...conv,
      });
      if (conv.project_id) selectedProjectId.set(conv.project_id);
    }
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
  };

  host.on("v1.agent.changed", applyAgentState);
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
    const botTag = tagMatch ? tagMatch[1] : selectedBotTag() || undefined;
    const text = tagMatch ? raw.slice(tagMatch[0].length) : raw;
    if (!text.trim()) return;

    draft.set("");
    sending.set(true);
    try {
      const res = await host.call<any>("v1.agent.send", {
        conversationId: conversation().id,
        projectId: selectedProjectId() || undefined,
        botTag,
        text,
      });
      if (res?.conversation) conversation.set(res.conversation);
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

  const projectOptions = () => [
    { value: "", title: "Project or folder" },
    ...projects().map((p) => ({
      value: p.id,
      title: p.workspace_path ? `${p.name} (${p.workspace_path})` : p.name,
    })),
  ];

  const modelOptions = () => [
    { value: "", title: "Default model" },
    ...bots().map((b) => ({
      value: b.tag,
      title: b.model ? `@${b.tag} · ${b.model}` : `@${b.tag} · ${b.name}`,
    })),
  ];

  const isRunning = () => sending() || conversation().turn_state === "running";

  const renderComposer = (docked: boolean) => (
    <View className="flex-col w-full gap-2">
      <View
        className="flex-col rounded-2xl border p-3 gap-2"
        style={{
          backgroundColor: () => colors.raised,
          borderColor: () => colors.border,
        }}
      >
        <Input
          multiline
          value={() => draft()}
          placeholder={docked ? "Type / for commands" : "How can I help you today? (@bot to mention)"}
          onChangeText={(t: string) => draft.set(t)}
          onSubmit={sendMessage}
          style={{
            backgroundColor: () => colors.raised,
            color: () => colors.foreground,
            borderColor: () => colors.raised,
          }}
        />
        <View className="flex-row items-center justify-between">
          <Button
            label="+"
            onPress={() => {
              const cur = draft();
              if (!cur.startsWith("/")) draft.set(`/${cur}`);
            }}
          />
          {() =>
            isRunning() ? (
              <Button label="■" onPress={cancelTurn} />
            ) : (
              <Button label="↑" onPress={sendMessage} />
            )
          }
        </View>
      </View>

      <View className="flex-row items-center justify-between px-1 gap-2">
        {!docked ? (
          <Select
            items={projectOptions}
            value={() => selectedProjectId() ?? ""}
            placeholder="Project or folder"
            onChange={(val: string | null) => selectedProjectId.set(val || null)}
          />
        ) : (
          <View className="flex-1" />
        )}
        <View className="flex-row items-center gap-2">
          <Select
            items={modelOptions}
            value={() => selectedBotTag() ?? ""}
            placeholder="Default model"
            onChange={(val: string | null) => selectedBotTag.set(val || null)}
          />
          {docked ? (
            <Button
              label={() => (conversation().permission_mode === "auto" ? "Auto" : "Manual")}
              onPress={togglePermissionMode}
            />
          ) : null}
        </View>
      </View>
    </View>
  );

  refresh();

  return (
    <View
      className="flex-1 flex-col"
      style={{ backgroundColor: () => colors.background }}
    >
      {/* Top chrome when sidebar is collapsed or session active */}
      {() =>
        sidebarHidden() || conversation().messages.length > 0 ? (
          <View
            className="flex-row items-center justify-between px-4 py-2.5 border-b"
            style={{ borderColor: () => colors.border }}
          >
            <View className="flex-row items-center gap-2">
              {() =>
                sidebarHidden() ? (
                  <Button
                    label="◫"
                    onPress={() =>
                      host.call("v1.command.run", {
                        name: "layout.toggle",
                        args: { id: "sidebar" },
                      })
                    }
                  />
                ) : null
              }
              <Text className="text-sm font-medium" style={{ color: () => colors.foreground }}>
                {() => conversation().title || ""}
              </Text>
            </View>
            {() =>
              conversation().messages.length > 0 ? (
                <Button
                  label={() => (inspectorOpen() ? "Hide Panel" : "Show Panel")}
                  onPress={() => inspectorOpen.update((v) => !v)}
                />
              ) : null
            }
          </View>
        ) : null
      }

      {() =>
        conversation().messages.length === 0 ? (
          <View className="flex-1 flex-col items-center justify-center px-6">
            <View className="flex-col items-center w-full gap-6" style={{ maxWidth: 680 }}>
              <View className="flex-row items-center gap-3">
                <Text className="text-3xl font-bold" style={{ color: () => colors.accent }}>
                  ✳
                </Text>
                <Text className="text-3xl" style={{ color: () => colors.foreground }}>
                  {getGreeting()}
                </Text>
              </View>
              {renderComposer(false)}
            </View>
          </View>
        ) : (
          <View className="flex-1 flex-row">
            {/* Left chat thread */}
            <View className="flex-1 flex-col items-center px-6 pb-4">
              <View className="flex-1 flex-col w-full gap-3 py-3" style={{ maxWidth: 760 }}>
                {() =>
                  conversation().messages.map((m) => (
                    <View
                      className="p-3 rounded-xl gap-1"
                      style={{
                        backgroundColor: () =>
                          m.role === "user" ? colors.raised : colors.background,
                      }}
                    >
                      {m.steps && m.steps.length > 0 ? (
                        <View className="flex-col gap-1">
                          <Text className="text-xs" style={{ color: () => colors.dim }}>
                            {summarizeToolSteps(m.steps)} ›
                          </Text>
                          {m.steps.map((st) => (
                            <Text className="text-xs" style={{ color: () => colors.muted }}>
                              {st.label}
                              {st.target ? ` ${st.target}` : ""}
                              {st.meta ? (st.meta.startsWith("(") ? ` ${st.meta}` : ` · ${st.meta}`) : ""}
                              {st.status === "failed" ? " Failed" : st.status === "blocked" ? " Blocked" : ""}
                            </Text>
                          ))}
                        </View>
                      ) : null}
                      <Text className="text-sm" style={{ color: () => colors.foreground }}>
                        {m.content}
                      </Text>
                    </View>
                  ))
                }

                {() =>
                  conversation().pending_permissions.map((perm) => (
                    <View
                      className="p-3 rounded-xl border gap-2"
                      style={{
                        backgroundColor: () => colors.popover,
                        borderColor: () => colors.accent,
                      }}
                    >
                      <Text className="text-xs font-semibold" style={{ color: () => colors.foreground }}>
                        Permission required: {perm.summary}
                      </Text>
                      <View className="flex-row gap-2">
                        <Button label="Allow" onPress={() => approve(perm.request_id, true)} />
                        <Button label="Deny" onPress={() => approve(perm.request_id, false)} />
                      </View>
                    </View>
                  ))
                }
              </View>

              <View className="w-full" style={{ maxWidth: 760 }}>
                {renderComposer(true)}
              </View>
            </View>

            {/* Right Environment / Context / Changes inspector panel */}
            {() =>
              inspectorOpen() ? (
                <View
                  className="flex-col p-4 gap-4 border-l"
                  style={{
                    width: 268,
                    borderColor: () => colors.border,
                    backgroundColor: () => colors.background,
                  }}
                >
                  <View className="flex-col gap-1.5">
                    <Text className="text-xs font-semibold" style={{ color: () => colors.dim }}>
                      Environment
                    </Text>
                    <Text className="text-xs" style={{ color: () => colors.foreground }}>
                      This computer
                    </Text>
                    <Text className="text-xs" style={{ color: () => colors.muted }}>
                      Branch: {() => conversation().branch || "main"}
                    </Text>
                    <Button
                      label="Instructions (AGENTS.md)"
                      onPress={() => {
                        const proj = projects().find((p) => p.id === selectedProjectId());
                        instructionsDraft.set(proj?.instructions || "");
                        instructionsOpen.update((v) => !v);
                      }}
                    />
                    {() =>
                      instructionsOpen() ? (
                        <View
                          className="flex-col p-2.5 gap-2 rounded-lg border"
                          style={{
                            backgroundColor: () => colors.surface,
                            borderColor: () => colors.border,
                          }}
                        >
                          <Text className="text-xs font-semibold" style={{ color: () => colors.foreground }}>
                            Instructions · AGENTS.md
                          </Text>
                          <Input
                            multiline
                            value={() => instructionsDraft()}
                            placeholder="# AGENTS.md"
                            onChangeText={(t: string) => instructionsDraft.set(t)}
                          />
                          <Button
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
                      ) : null
                    }
                  </View>
                  <View className="flex-col gap-1 border-t pt-3" style={{ borderColor: () => colors.border }}>
                    <Text className="text-xs font-semibold" style={{ color: () => colors.dim }}>
                      Context
                    </Text>
                    <Text className="text-xs" style={{ color: () => colors.muted }}>
                      ~{() => conversation().context_tokens || 0} tokens · {() => conversation().messages.length} msgs
                    </Text>
                  </View>
                  <View className="flex-col gap-1.5 border-t pt-3" style={{ borderColor: () => colors.border }}>
                    <Text className="text-xs font-semibold" style={{ color: () => colors.dim }}>
                      Changes
                    </Text>
                    <Text className="text-xs" style={{ color: () => colors.muted }}>
                      +{() => conversation().diff_added || 0} / -{() => conversation().diff_removed || 0}
                    </Text>
                  </View>
                </View>
              ) : null
            }
          </View>
        )
      }
    </View>
  );
}

mount(ChatboxMod);
