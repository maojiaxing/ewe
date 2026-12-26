import { host } from "nsh";
import { api, changeTheme, snapshot, start } from "./app";

start(() => null);
const installed = new Map();

async function install({ slot, name, code }) {
  const url = URL.createObjectURL(new Blob([code, "\n//# sourceURL=p0/" + name], { type: "text/javascript" }));
  try {
    const { default: activate } = await import(url);
    if (typeof activate !== "function") throw new Error("missing activate");
    const old = installed.get(slot);
    old?.dispose();
    installed.delete(slot);
    try {
      installed.set(slot, { activate, dispose: activate(api) });
    } catch (error) {
      if (old) installed.set(slot, { activate: old.activate, dispose: old.activate(api) });
      throw error;
    }
  } finally {
    URL.revokeObjectURL(url);
  }
}

host.on("run", async command => {
  let result;
  try {
    if (command.code) await install(command);
    if (command.remove) {
      installed.get(command.remove).dispose();
      installed.delete(command.remove);
    }
    if (command.theme) result = changeTheme(command.theme);
  } catch (error) {
    result = error.stack;
  }
  host.post("report", { ...snapshot(), result });
});
