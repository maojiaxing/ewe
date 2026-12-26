import { host } from "nsh";
import { clearError, failure, setRevision, start } from "./index";

const installed = new Map<string, { activate: (api: unknown) => () => void; dispose: () => void }>();
const desired = new Map<string, any>();
const api = Object.freeze({});

async function install(item: { key: string; id: string; rev: string; code: string }) {
  const { key, id, rev, code } = item;
  const url = URL.createObjectURL(
    new Blob([code, `\n//# sourceURL=ewe/${id}/${rev}.js`], { type: "text/javascript" }),
  );
  try {
    const { default: activate } = await import(url);
    if (desired.get(id) !== item) return;
    if (typeof activate !== "function") throw Error(`${id}: missing activate`);
    const old = installed.get(id);
    old?.dispose();
    installed.delete(id);
    try {
      setRevision(key, rev);
      installed.set(id, { activate, dispose: activate(api) });
      clearError(key);
    } catch (error) {
      if (old) installed.set(id, { activate: old.activate, dispose: old.activate(api) });
      throw error;
    }
  } catch (error) {
    if (desired.get(id) === item) failure(key, error);
  } finally {
    URL.revokeObjectURL(url);
  }
}

start();
let queue = Promise.resolve();
host.on("v1.extension.reloaded", (item) => {
  desired.set(item.id, item);
  queue = queue.then(() => install(item)).catch((error) => failure(item.key, error));
});
host.on("v1.extension.removed", ({ id, key, error }) => {
  desired.delete(id);
  installed.get(id)?.dispose();
  installed.delete(id);
  failure(key, error || `找不到扩展 ${key}`);
});
