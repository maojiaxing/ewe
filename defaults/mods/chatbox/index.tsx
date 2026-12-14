import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme } from "ewe";
import { Input, Select } from "ewe/ui";

type ChatMessage = {
  id: string;
  role: "user" | "assistant" | "system";
  content: string;
  bot_tag?: string | null;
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
  turn_state?: string | null;
  messages: ChatMessage[];
  pending_permissions: PendingPermission[];
};

type ProjectItem = {
  id: string;
  name: string;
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
  const conversation = signal<Conversation>({
    id: (host.params?.conversationId as string) || "session-1",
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
      conversation.set(conv);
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

  const sendMessage = async () => {
    const raw = draft().trim();
    if (!raw || sending()) return;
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

  const renderComposer = () => (
    <View className="flex-col w-full gap-2">
      <View
        className="flex-col rounded-2xl border p-3 gap-2.5"
        style={{
          backgroundColor: () => colors.raised,
          borderColor: () => colors.border,
        }}
      >
        <Input
          multiline
          value={() => draft()}
          placeholder="How can I help you today? (@bot to mention)"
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
              if (!cur.startsWith("@")) draft.set(`@${cur}`);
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

      <View className="flex-row items-center justify-between px-1">
        <Select
          items={projectOptions}
          value={() => selectedProjectId() ?? ""}
          placeholder="Project or folder"
          onChange={(val: string | null) => selectedProjectId.set(val || null)}
        />
        <Select
          items={modelOptions}
          value={() => selectedBotTag() ?? ""}
          placeholder="Default model"
          onChange={(val: string | null) => selectedBotTag.set(val || null)}
        />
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
          <View className="flex-row items-center justify-between px-4 py-2.5">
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
              <Text className="text-sm font-medium" style={{ color: () => colors.muted }}>
                {() => conversation().title || ""}
              </Text>
            </View>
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
              {renderComposer()}
            </View>
          </View>
        ) : (
          <View className="flex-1 flex-col items-center px-6 pb-4">
            <View className="flex-1 flex-col w-full gap-3 py-3" style={{ maxWidth: 720 }}>
              {() =>
                conversation().messages.map((m) => (
                  <View
                    className="p-3 rounded-xl border gap-1"
                    style={{
                      backgroundColor: () =>
                        m.role === "user" ? colors.raised : colors.surface,
                      borderColor: () => colors.border,
                    }}
                  >
                    <Text className="text-xs" style={{ color: () => colors.dim }}>
                      {m.role === "user" ? "You" : "Assistant"}
                      {m.bot_tag ? ` · @${m.bot_tag}` : ""}
                    </Text>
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

            <View className="w-full" style={{ maxWidth: 720 }}>
              {renderComposer()}
            </View>
          </View>
        )
      }
    </View>
  );
}

mount(ChatboxMod);
