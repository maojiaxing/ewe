import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";

const COMMANDS = [
  { label: "切换布局：默认工作台 (main)", name: "layout.switch", args: { name: "main" } },
  { label: "切换布局：专注双栏 (focus)", name: "layout.switch", args: { name: "focus" } },
  { label: "打开全局设置 (Settings)", name: "frame.open", args: { screen: "settings" } },
  { label: "切换亮/暗外观", name: "theme.toggle", args: {} },
  { label: "重置当前布局 .state/", name: "layout.state.reset", args: {} },
];

function CommandPaletteFrame() {
  const query = signal("");

  const exec = async (name: string, args: Record<string, unknown>) => {
    await host.call("v1.command.run", { name, args });
    if (name !== "frame.open") {
      await host.call("v1.command.run", { name: "frame.close", args: {} });
    }
  };

  return (
    <View className="flex-1 p-4 gap-2 bg-popover border border-border rounded-xl">
      <Text className="text-sm font-semibold text-foreground">
        Command Palette（独立于 Layout 的 Frame Screen）
      </Text>
      {COMMANDS.filter((c) => c.label.toLowerCase().includes(query().toLowerCase())).map((cmd) => (
        <Button key={cmd.label} label={cmd.label} onPress={() => exec(cmd.name, cmd.args)} />
      ))}
      <Button label="关闭 (Esc)" onPress={() => host.call("v1.command.run", { name: "frame.close", args: {} })} />
    </View>
  );
}

mount(CommandPaletteFrame);
