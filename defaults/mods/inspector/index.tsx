import { host, mount, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme, themeMeta } from "ewe";

function InspectorMod() {
  const colors = theme();
  const state = signal<any>(null);

  host.on("v1.state.changed", (s: any) => state.set(s));
  host.call("v1.state.get", {}).then((s) => state.set(s)).catch(() => {});

  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  return (
    <View
      className="flex-1 p-3 gap-2 rounded-lg border"
      style={{
        backgroundColor: () => colors.popover,
        borderColor: () => colors.border,
      }}
    >
      <Text className="text-xs font-semibold" style={{ color: () => colors.foreground }}>
        Floating Inspector · {() => themeMeta().name} ({() => themeMeta().source})
      </Text>
      <Text className="text-xs" style={{ color: () => colors.muted }}>
        .state/ 已修改：{() => (state()?.has_click_state ? "是" : "否")}
      </Text>
      <Button label="重置当前布局 .state/" onPress={() => run("layout.state.reset", {})} />
    </View>
  );
}

mount(InspectorMod);
