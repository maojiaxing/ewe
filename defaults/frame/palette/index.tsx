import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme } from "ewe";
import { Input } from "ewe/ui";

const COMMANDS = [
  { label: "New Session", action: "agent.new" as const },
  { label: "Search (⌘K)", name: "frame.open", args: { screen: "search" } },
  { label: "Toggle Sidebar (⌘B)", name: "layout.toggle", args: { id: "sidebar" } },
  { label: "Open Settings (⌘,)", name: "frame.open", args: { screen: "settings" } },
  { label: "Toggle Light / Dark Theme", name: "theme.toggle", args: {} },
  { label: "Reset Layout State", name: "layout.state.reset", args: {} },
];

function CommandPaletteFrame() {
  const colors = theme();
  const query = signal("");

  const exec = async (cmd: (typeof COMMANDS)[number]) => {
    if ("action" in cmd && cmd.action === "agent.new") {
      await host.call("v1.agent.active.set", { conversationId: null });
      await host.call("v1.command.run", { name: "frame.close", args: {} });
      return;
    }
    if ("name" in cmd && cmd.name) {
      await host.call("v1.command.run", { name: cmd.name, args: cmd.args });
      if (cmd.name !== "frame.open") {
        await host.call("v1.command.run", { name: "frame.close", args: {} });
      }
    }
  };

  return (
    <View
      className="flex-1 p-4 gap-2.5 rounded-xl border"
      style={{
        backgroundColor: () => colors.popover,
        borderColor: () => colors.border,
      }}
    >
      <Text className="text-sm font-semibold" style={{ color: () => colors.foreground }}>
        Command Palette
      </Text>
      <Input
        value={() => query()}
        placeholder="Type a command..."
        onChangeText={(t: string) => query.set(t)}
      />
      <View className="flex-col gap-1.5">
        {() =>
          COMMANDS.filter((c) => c.label.toLowerCase().includes(query().toLowerCase())).map((cmd) => (
            <Button label={cmd.label} onPress={() => exec(cmd)} />
          ))
        }
      </View>
      <Button
        label="Close (Esc)"
        onPress={() => host.call("v1.command.run", { name: "frame.close", args: {} })}
      />
    </View>
  );
}

mount(CommandPaletteFrame);
