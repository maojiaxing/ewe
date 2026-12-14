import { host, mount, signal, Text, View } from "nsh";
import { theme } from "ewe";

function StatusBarMod() {
  const colors = theme();
  const left = signal("Layout: main · Theme: light (settings)");
  const right = signal("沙箱运行正常 · XDG state 已就绪");

  host.on("v1.state.changed", (s: any) => {
    const clickBadge = s?.has_click_state ? " · .state/ 已记录" : "";
    left.set(`Layout: ${s.active_layout} · Theme: ${s.theme_name} (${s.theme_source})${clickBadge}`);
    right.set(s.last_error ? `⚠ ${s.last_error}` : "沙箱运行正常 · last_good 已同步");
  });

  return (
    <View
      className="flex-1 flex-row items-center justify-between px-3 border-t"
      style={{
        backgroundColor: () => colors.chrome,
        borderColor: () => colors.border,
      }}
    >
      <Text className="text-xs" style={{ color: () => colors.muted }}>{() => left()}</Text>
      <Text className="text-xs" style={{ color: () => colors.muted }}>{() => right()}</Text>
    </View>
  );
}

mount(StatusBarMod);
