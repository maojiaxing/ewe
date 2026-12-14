import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";

function SidebarMod() {
  const activeLayout = signal("main");

  host.on("v1.state.changed", (state: any) => {
    if (state?.activeLayout) activeLayout.set(state.activeLayout);
  });

  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  return (
    <View className="@container flex-1 p-3 gap-3 bg-card border-r border-border">
      <Text className="text-xs font-semibold text-muted-foreground">导航 (sidebar mod)</Text>
      <View className="flex-col gap-1.5">
        <Button label="文档：Welcome" onPress={() => run("stack.select", { stackId: "main-stack", blockId: "workspace-a" })} />
        <Button label="文档：Architecture" onPress={() => run("stack.select", { stackId: "main-stack", blockId: "workspace-b" })} />
      </View>

      <Text className="text-xs font-semibold text-muted-foreground mt-2">
        切换布局（当前：{() => activeLayout()}）
      </Text>
      <View className="flex-col gap-1.5">
        <Button label="默认工作台 (main)" onPress={() => run("layout.switch", { name: "main" })} />
        <Button label="专注双栏 (focus)" onPress={() => run("layout.switch", { name: "focus" })} />
        <Button label="折叠侧边栏" onPress={() => run("layout.toggle", { id: "sidebar" })} />
      </View>
    </View>
  );
}

mount(SidebarMod);
