import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";

function TabBarMod() {
  const layoutName = signal("main");
  const themeName = signal("light");
  const themes = signal<string[]>(["light", "night"]);

  host.on("v1.state.changed", (state: any) => {
    if (state?.active_layout) layoutName.set(state.active_layout);
    if (state?.theme_name) themeName.set(state.theme_name);
    if (Array.isArray(state?.available_themes)) themes.set(state.available_themes);
  });

  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  const cycleTheme = () => {
    const list = themes();
    const idx = list.indexOf(themeName());
    const next = list[(idx + 1) % list.length] || "night";
    run("theme.pick", { name: next });
  };

  return (
    <View className="flex-1 flex-row items-center px-3 gap-2 bg-chrome border-b border-border">
      <Text className="text-sm font-semibold text-foreground">NSH Shell</Text>
      <Button label="侧边栏" onPress={() => run("layout.toggle", { id: "sidebar" })} />
      <Button label="Welcome" onPress={() => run("stack.select", { stackId: "main-stack", blockId: "workspace-a" })} />
      <Button label="Architecture" onPress={() => run("stack.select", { stackId: "main-stack", blockId: "workspace-b" })} />
      <View className="flex-1" />
      <Button
        label={() => (layoutName() === "main" ? "切到 Focus" : "切回 Main")}
        onPress={() => run("layout.switch", { name: layoutName() === "main" ? "focus" : "main" })}
      />
      <Button label={() => `主题: ${themeName()}`} onPress={cycleTheme} />
      <Button label="亮/暗" onPress={() => run("theme.toggle", {})} />
    </View>
  );
}

mount(TabBarMod);
