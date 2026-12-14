import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";

function WorkspaceMod() {
  const docId = (host.params?.docId as string) || "welcome";
  const count = signal(0);
  const content = signal("点击下方按钮通过 Rust 内核读取文档...");

  const loadDoc = async () => {
    const res = await host.call<{ title: string; content: string }>("v1.doc.read", { docId });
    content.set(`${res.title}

${res.content}`);
  };

  return (
    <View className="@container flex-1 p-4 gap-3 bg-background">
      <Text className="text-base font-semibold text-foreground">
        Workspace Mod · docId={docId}
      </Text>
      <View className="flex flex-col @md:flex-row gap-3">
        <View className="flex-1 p-3 rounded-lg bg-card border border-border gap-2">
          <Text className="text-sm text-muted-foreground">
            跨布局保活计数：{() => count()}
          </Text>
          <Button label="+1（切到 focus 布局不归零）" onPress={() => count.update((n) => n + 1)} />
        </View>
        <View className="flex-1 p-3 rounded-lg bg-card border border-border gap-2">
          <Button label="从 Rust Core 读取文档" onPress={loadDoc} />
          <Text className="text-xs text-foreground">{() => content()}</Text>
        </View>
      </View>
    </View>
  );
}

mount(WorkspaceMod);
