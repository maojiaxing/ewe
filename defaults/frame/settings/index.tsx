import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme } from "ewe";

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

  return (
    <View
      className="flex-1 p-4 gap-3 rounded-xl border"
      style={{
        backgroundColor: () => colors.popover,
        borderColor: () => colors.border,
      }}
    >
      <Text className="text-base font-semibold" style={{ color: () => colors.foreground }}>
        Settings
      </Text>
      <Text className="text-xs" style={{ color: () => colors.muted }}>
        Layout: {() => state().active_layout ?? "main"} · Theme: {() => state().theme_name ?? "night"}
      </Text>
      <Button
        label={() => `Appearance: ${settings().appearance ?? "dark"}`}
        onPress={() => run("theme.toggle", {})}
      />
      <Button
        label={() => `Copy on select: ${settings().copy_on_select ? "On" : "Off"}`}
        onPress={() => setGlobal("copy_on_select", !settings().copy_on_select)}
      />
      <Button
        label={() => `Line height: ${settings().line_height ?? 1.45}`}
        onPress={() =>
          setGlobal("line_height", (settings().line_height ?? 1.45) >= 1.4 ? 1.2 : 1.45)
        }
      />
      <Button label="Close (Esc)" onPress={() => run("frame.close", {})} />
    </View>
  );
}

mount(SettingsFrameMod);
