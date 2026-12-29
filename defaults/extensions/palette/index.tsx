import { Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import { agent, call, theme, workspace } from "ewe";
import { Icon } from "ewe/ui";

const COMMANDS = [
  { label: "New Session", hint: "⌘N", action: "agent.new" as const },
  { label: "Search Conversations", hint: "⌘K", name: "frame.open", args: { screen: "search" } },
  { label: "Toggle Light / Dark Theme", hint: "Theme", name: "theme.toggle", args: {} },
  { label: "Open Settings", hint: "⌘,", name: "frame.open", args: { screen: "settings" } },
  { label: "Toggle Chat / Code Mode", hint: "⌘⇧L", name: "workspace.mode.toggle", args: {} },
  { label: "Switch to @ewe Studio", hint: "⌘3", name: "workspace.mode.set", args: { mode: "ewe" } },
  {
    label: "Switch to Chat Surface",
    hint: "Go",
    name: "stack.select",
    args: { stackId: "workspace-primary", blockId: "pane-chat" },
  },
  {
    label: "Switch to Inbox (Approvals)",
    hint: "Go",
    name: "stack.select",
    args: { stackId: "workspace-primary", blockId: "pane-review" },
  },
  {
    label: "Switch to Tasks",
    hint: "Go",
    name: "stack.select",
    args: { stackId: "workspace-primary", blockId: "pane-tasks" },
  },
  {
    label: "Switch to System / DevTools",
    hint: "Go",
    name: "stack.select",
    args: { stackId: "workspace-primary", blockId: "pane-system" },
  },
  { label: "Toggle Sidebar", hint: "⌘B", name: "layout.toggle", args: { id: "navigator" } },
  {
    label: "Toggle Details Drawer",
    hint: "⌘⇧D",
    name: "workspace.details.toggle",
    args: {},
  },
  {
    label: "Toggle Side Panel",
    hint: "⌘\\",
    name: "workspace.panel.toggle",
    args: { slot: "workspace-side" },
  },
  {
    label: "Expand / Restore Side Panel",
    hint: "⌘⇧↵",
    name: "workspace.panel.expand.toggle",
    args: { slot: "workspace-side" },
  },
  {
    label: "Open Subagents Panel",
    hint: "Panel",
    name: "workspace.panel.open",
    args: { slot: "workspace-side", panelId: "subagent-pane" },
  },
  { label: "Navigate Back", hint: "⌥←", name: "workspace.history.go", args: { delta: -1 } },
  { label: "Navigate Forward", hint: "⌥→", name: "workspace.history.go", args: { delta: 1 } },
  { label: "Reset Layout State", hint: "Layout", name: "layout.state.reset", args: {} },
];

export default function CommandPaletteFrame() {
  const colors = theme();
  const query = signal("");

  const exec = async (cmd: (typeof COMMANDS)[number]) => {
    if ("action" in cmd && cmd.action === "agent.new") {
      await call("v1.command.run", {
        name: "stack.select",
        args: { stackId: "workspace-primary", blockId: "pane-chat" },
      });
      await agent.setActive({ conversationId: null, scope: workspace.mode() });
      await call("v1.command.run", { name: "frame.close", args: {} });
      return;
    }
    if ("name" in cmd && cmd.name) {
      await call("v1.command.run", { name: cmd.name, args: cmd.args });
      if (cmd.name !== "frame.open") {
        await call("v1.command.run", { name: "frame.close", args: {} });
      }
    }
  };

  return (
    <View testID="palette-frame" class="flex-1 flex-col" style={{ backgroundColor: colors.popover }}>
      <View
        class="flex-row items-center justify-between px-4 py-3 border-b gap-2"
        style={{ borderColor: colors.border }}
      >
        <Input
          testID="palette-input"
          autoFocus
          value={query()}
          placeholder="Type a command..."
          onChange={(e) => query.set(e.value)}
          class="flex-1 text-sm py-0.5"
          style={{
            backgroundColor: "transparent",
            borderColor: "transparent",
            borderWidth: 0,
            color: colors.foreground,
            placeholderColor: colors.dim,
          }}
        />
        <Button
          testID="palette-close"
          class="w-7 h-7 rounded-md flex-row items-center justify-center"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => void call("v1.command.run", { name: "frame.close", args: {} })}
        >
          <Icon name="close" size={16} color={colors.muted} />
        </Button>
      </View>

      <Scroll class="flex-1">
        <View class="flex-col p-2 gap-0.5">
          {COMMANDS.filter((c) => c.label.toLowerCase().includes(query().toLowerCase())).map(
            (cmd) => (
              <Button
                class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => void exec(cmd)}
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
