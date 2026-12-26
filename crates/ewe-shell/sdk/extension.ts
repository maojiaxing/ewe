import { cleanup, context, host, signal } from "nsh";

export function call<T = unknown>(method: string, data: unknown = {}): Promise<T> {
  return host.call<T>(method, data);
}

// NSH propagates the provider through descendants and overlays. Never infer a copy from host.params.
export const __PanelContext = context(null);
function panel() {
  const value = __PanelContext();
  if (!value) throw new Error("panel API requires a mounted panel");
  return value;
}
export function usePanelProps() { return panel().props; }
export function useStorage() { return panel().storage; }

// Only synchronous setup uses this scope. Components use their native NSH owner.
let setupScope: Array<() => void> | undefined;
export function onCleanup(fn: () => void) {
  if (setupScope) setupScope.push(fn);
  else cleanup(fn);
}
export function onHostEvent(name: string, fn: (data: any) => void) {
  const off = host.on(name, fn);
  if (setupScope) setupScope.push(off);
  return off;
}
export function useInterval(fn: () => void, ms: number) {
  const id = setInterval(fn, ms);
  const cancel = () => clearInterval(id);
  onCleanup(cancel);
  return cancel;
}
export function useTimeout(fn: () => void, ms: number) {
  const id = setTimeout(fn, ms);
  const cancel = () => clearTimeout(id);
  onCleanup(cancel);
  return cancel;
}

// One signal per key: replacing a sibling must not remount unrelated panels.
const slots = new Map();
function slot(key: string) {
  if (!slots.has(key)) slots.set(key, signal(null));
  return slots.get(key);
}
export function __component(key: string) { return slot(key)()?.component; }

export function __createExtension(key: string, mod: any) {
  return function activate() {
    if (typeof mod.default !== "function") throw new TypeError(key + ": export default a component");
    const entry = { component: mod.default };
    const scope: Array<() => void> = [];
    function dispose() {
      while (scope.length) {
        try { scope.pop()!(); } catch (error) { console.error(key, error); }
      }
    }
    try {
      const previous = setupScope;
      setupScope = scope;
      try {
        const result = mod.setup?.();
        if (result?.then) throw new TypeError(key + ": setup must be synchronous");
      } finally { setupScope = previous; }
      const current = slot(key);
      scope.push(() => { if (current() === entry) current.set(null); });
      current.set(entry);
      return dispose;
    } catch (error) {
      dispose();
      throw error;
    }
  };
}
