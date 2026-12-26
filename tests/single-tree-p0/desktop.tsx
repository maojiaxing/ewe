import { host, Text, token, View } from "nsh";
import { Menu, titleBar } from "nsh/desktop";
import { Extensions } from "nsh/extensions";
import { api, changeTheme, snapshot, start } from "./app";

const id = "mod.local.probe";
async function run(action) {
  try {
    let result;
    if (action === "boot") result = await Extensions.activate(api);
    if (action === "v2" || action === "v3") {
      await host.call("stage", action);
      const installed = await Extensions.install(id);
      result = installed.ok ? "ok" : String(installed.error);
    }
    if (action === "remove") await Extensions.uninstall(id);
    if (["dark", "light", "invalid"].includes(action)) result = changeTheme(action);
    host.post("report", { action, result, ...snapshot() });
  } catch (error) {
    host.post("report", { action, failure: String(error) });
  }
}

Menu.setApplicationMenu([
  { label: "P0", submenu: [{ role: "quit" }] },
  { label: "Edit", submenu: ["undo", "redo", "cut", "copy", "paste", "selectAll"].map(role => ({ role })) },
  { label: "Window", submenu: [{ role: "minimize" }, { role: "zoom" }, { role: "toggleFullScreen" }, { role: "close" }] },
]);
start(() => <View class="flex-row" style={{ height: 40, paddingLeft: titleBar().left, paddingRight: titleBar().right }}>
  <View class="flex-1" desktop={{ windowDrag: true }}>
    <Text style={{ color: token("foreground") }}>P0 · drag</Text>
  </View>
  {["v2", "v3", "remove", "status"].map(action =>
    <View onPress={() => run(action)} style={{ padding: 8 }}><Text style={{ color: token("foreground") }}>{action}</Text></View>)}
</View>);
host.on("run", run);
run("boot");
