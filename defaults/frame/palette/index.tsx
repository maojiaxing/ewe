import { host, mount, Scroll, signal, Text } from "nsh";
import { agent, theme } from "ewe";
import { Button, Icon, Input, View } from "ewe/ui";

const COMMANDS = [
  { label: "New Session", hint: "Agent", action: "agent.new" as const },
  { label: "Search Conversations", hint: "⌘⇧F", name: "frame.open", args: { screen: "search" } },
  { label: "Toggle Light / Dark Theme", hint: "Theme", name: "theme.toggle", args: {} },
  { label: "Open Settings", hint: "⌘,", name: "frame.open", args: { screen: "settings" } },
  {
    label: "Toggle Main / Studio Layout",
    hint: "⌘⇧L",
    name: "layout.toggle_between",
    args: { layouts: ["main", "studio"] },
  },
  { label: "Switch to Studio Layout", hint: "Layout", name: "layout.switch", args: { name: "studio" } },
  { label: "Switch to Main Layout", hint: "Layout", name: "layout.switch", args: { name: "main" } },
  { label: "Studio: Agent Surface", hint: "Surface", name: "stack.select", args: { stackId: "studio-surface", blockId: "surface-agent" } },
  { label: "Studio: Tasks Surface", hint: "Surface", name: "stack.select", args: { stackId: "studio-surface", blockId: "surface-tasks" } },
  { label: "Studio: System Surface", hint: "Surface", name: "stack.select", args: { stackId: "studio-surface", blockId: "surface-system" } },
  { label: "Studio: Review Surface", hint: "Surface", name: "stack.select", args: { stackId: "studio-surface", blockId: "surface-review" } },
  { label: "Toggle Navigator", hint: "⌘B", name: "layout.toggle", args: { id: "navigator" } },
  { label: "Toggle Right Panel", hint: "Panel", name: "layout.toggle", args: { id: "toolbox" } },
  { label: "Open DevTools", hint: "Inspect", name: "frame.open", args: { screen: "devtools" } },
  { label: "Reset Layout State", hint: "Layout", name: "layout.state.reset", args: {} },
];

function CommandPaletteFrame() {
  const colors = theme();
  const query = signal("");

  const exec = async (cmd: (typeof COMMANDS)[number]) => {
    if ("action" in cmd && cmd.action === "agent.new") {
      await agent.setActive({ conversationId: null });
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
      class="flex-1 flex-col"
      style={{ backgroundColor: colors.popover }}
    >
      <View
        class="flex-row items-center justify-between px-4 py-3 border-b gap-2"
        style={{ borderColor: colors.border }}
      >
        <Input
          autoFocus
          value={query()}
          placeholder="Type a command..."
          onChangeText={(t: string) => query.set(t)}
          class="flex-1 text-sm py-0.5"
          style={{
            backgroundColor: "transparent",
            borderColor: "transparent",
            borderWidth: 0,
            color: colors.foreground,
          }}
        />
        <Button
          variant="icon"
          onPress={() => host.call("v1.command.run", { name: "frame.close", args: {} })}
        >
          <Icon name="close" size={16} color={colors.muted} />
        </Button>
      </View>

      <Scroll class="flex-1">
        <View class="flex-col p-2 gap-0.5">
          {COMMANDS.filter((c) => c.label.toLowerCase().includes(query().toLowerCase())).map(
            (cmd) => (
              <Button
                variant="ghost"
                class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
                onPress={() => exec(cmd)}
              >
                <Text class="text-sm" style={{ color: colors.foreground }}>
                  {cmd.label}
                </Text>
                <Text class="text-xs" style={{ color: colors.dim }}>
                  {cmd.hint}
                </Text>
              </Button>
            ),
          )}
        </View>
      </Scroll>

      <View
        class="flex-row items-center justify-between px-4 py-2 border-t"
        style={{ borderColor: colors.border }}
      >
        <Text class="text-xs" style={{ color: colors.dim }}>
          Command Palette · Esc to close
        </Text>
      </View>
    </View>
  );
}

mount(CommandPaletteFrame);
