import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";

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
  project_id?: string | null;
  active_bot_tag?: string | null;
  turn_state?: string | null;
  messages: ChatMessage[];
  pending_permissions: PendingPermission[];
};

function ChatboxMod() {
  const conversationId = (host.params?.conversationId as string) || "default";
  const projectId = (host.params?.projectId as string) || undefined;
  const conversation = signal<Conversation>({
    id: conversationId,
    messages: [],
    pending_permissions: [],
  });
  const draft = signal("");

  const refresh = async () => {
    const res = await host.call<Conversation>("v1.agent.history", { conversationId });
    if (res) conversation.set(res);
  };

  const sendMessage = async () => {
    const raw = draft().trim();
    if (!raw) return;
    const tagMatch = raw.match(/^@([a-zA-Z0-9_-]+)\s+/);
    const botTag = tagMatch ? tagMatch[1] : undefined;
    const text = tagMatch ? raw.slice(tagMatch[0].length) : raw;
    draft.set("");
    await host.call("v1.agent.send", { conversationId, projectId, botTag, text });
    await refresh();
  };

  const approve = async (requestId: string, allow: boolean) => {
    await host.call("v1.agent.approve", { conversationId, requestId, allow });
    await refresh();
  };

  const cancelTurn = async () => {
    await host.call("v1.agent.cancel", { conversationId });
    await refresh();
  };

  refresh();

  return (
    <View className="flex-1 flex-col p-3 gap-2 bg-background">
      <View className="flex-row items-center justify-between">
        <Text className="text-sm font-semibold text-foreground">
          助手对话 · {conversationId}
        </Text>
        <Button label="刷新" onPress={refresh} />
      </View>

      <View className="flex-1 flex-col gap-2">
        {() =>
          conversation().messages.map((m) => (
            <View className="p-2 rounded-md bg-card border border-border">
              <Text className="text-xs text-muted-foreground">
                {m.role}
                {m.bot_tag ? ` · @${m.bot_tag}` : ""}
              </Text>
              <Text className="text-sm text-foreground">{m.content}</Text>
            </View>
          ))
        }
      </View>

      {() =>
        conversation().pending_permissions.map((perm) => (
          <View className="p-2 rounded-md bg-card border border-border gap-2">
            <Text className="text-xs text-foreground">权限确认：{perm.summary}</Text>
            <View className="flex-row gap-2">
              <Button label="允许" onPress={() => approve(perm.request_id, true)} />
              <Button label="拒绝" onPress={() => approve(perm.request_id, false)} />
            </View>
          </View>
        ))
      }

      <View className="flex-row gap-2">
        <Button label="发送" onPress={sendMessage} />
        <Button label="停止" onPress={cancelTurn} />
      </View>
    </View>
  );
}

mount(ChatboxMod);
