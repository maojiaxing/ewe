import { host, mount, signal, Text, View } from "nsh";
import { theme } from "ewe";
import { Button, Icon } from "ewe/ui";

function SettingsFrameMod() {
  const colors = theme();
  const settings = signal<any>({});
  const state = signal<any>({});

  host.on("v1.settings.changed", (s: any) => settings.set(s));
  host.on("v1.state.changed", (s: any) => state.set(s));
  host.call("v1.settings.get", {}).then((s) => settings.set(s)).catch(() => {});
  host.call("v1.state.get", {}).then((s) => state.set(s)).catch(() => {});

  const setGlobal = (key: string, value: unknown) =>
    host.call("v1.settings.set", { key, value });
  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  const renderSettingRow = (label: string, value: string, onPress: () => void) => (
    <Button
      variant="ghost"
      class="w-full px-3 py-2.5 rounded-lg flex-row items-center justify-between"
      style={{ backgroundColor: colors.surface }}
      onPress={onPress}
    >
      <Text class="text-sm" style={{ color: colors.foreground }}>
        {label}
      </Text>
      <Text class="text-xs font-medium" style={{ color: colors.accent }}>
        {value}
      </Text>
    </Button>
  );

  return (
    <View
      class="flex-1 flex-col p-5 gap-4"
      style={{ backgroundColor: colors.popover }}
    >
      <View class="flex-row items-center justify-between">
        <View class="flex-col gap-0.5">
          <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
            Settings
          </Text>
          <Text class="text-xs" style={{ color: colors.dim }}>
            Layout: {state().active_layout ?? "main"} · Theme: {state().theme_name ?? "night"}
          </Text>
        </View>
        <Button variant="icon" onPress={() => run("frame.close", {})}>
          <Icon name="close" size={16} color={colors.muted} />
        </Button>
      </View>

      <View class="flex-1 flex-col gap-2">
        {renderSettingRow(
          "Appearance",
          settings().appearance ?? "dark",
          () => run("theme.toggle", {}),
        )}
        {renderSettingRow(
          "Copy on select",
          settings().copy_on_select ? "On" : "Off",
          () => setGlobal("copy_on_select", !settings().copy_on_select),
        )}
        {renderSettingRow(
          "Line height",
          String(settings().line_height ?? 1.45),
          () =>
            setGlobal("line_height", (settings().line_height ?? 1.45) >= 1.4 ? 1.2 : 1.45),
        )}
      </View>

      <View class="flex-row justify-end">
        <Button variant="raised" label="Done" onPress={() => run("frame.close", {})} />
      </View>
    </View>
  );
}

mount(SettingsFrameMod);
