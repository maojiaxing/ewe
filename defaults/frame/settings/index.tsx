import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";

function SettingsFrameMod() {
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
    <View className="flex-1 p-4 gap-3 bg-popover border border-border rounded-xl">
      <Text className="text-base font-semibold text-foreground">
        Settings（Frame Mod · 写入 settings.json）
      </Text>
      <Text className="text-xs text-muted-foreground">
        当前布局：{() => state().active_layout ?? "main"} · 主题：{() => state().theme_name ?? "-"} ({() => state().theme_source ?? "-"})
      </Text>
      <Button
        label={() => `选中即复制 (copy_on_select): ${settings().copy_on_select ? "开" : "关"}`}
        onPress={() => setGlobal("copy_on_select", !settings().copy_on_select)}
      />
      <Button
        label={() => `行高 (line_height): ${settings().line_height ?? 1.15}`}
        onPress={() => setGlobal("line_height", (settings().line_height ?? 1.15) >= 1.4 ? 1.15 : 1.45)}
      />
      <Button label="关闭 (Esc)" onPress={() => run("frame.close", {})} />
    </View>
  );
}

mount(SettingsFrameMod);
