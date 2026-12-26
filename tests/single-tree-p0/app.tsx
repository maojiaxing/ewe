import { host, mount, setTheme, signal, Text, token, View } from "nsh";
import { Button } from "nsh/base";

const slots = { probe: signal(null), peer: signal(null) };
const count = signal(0);
const active = {};
const retired = [];
const mode = signal("light");
let generation = 0;

function theme(next) {
  const dark = next === "dark";
  const vars = {
    background: next === "invalid" ? "#zz" : dark ? "#142434" : "#f2f4f6",
    foreground: dark ? "#ffffff" : "#111111",
  };
  setTheme({ cssVars: { light: vars, dark: vars } });
  mode.set(next);
}

export const api = Object.freeze({
  signal, Button, count,
  register(slot, Panel) {
    const entry = { Panel };
    slots[slot].set(entry);
    return () => { if (slots[slot]() === entry) slots[slot].set(null); };
  },
  open(slot, version) {
    if (active[slot]) throw new Error("duplicate panel: " + slot);
    return active[slot] = { slot, version, generation: ++generation, events: 0, ticks: 0, first: token("background") };
  },
  close(owner) {
    delete active[owner.slot];
    retired.push({ owner, events: owner.events, ticks: owner.ticks });
  },
});

function render(entry) {
  if (!entry) return null;
  const Panel = entry.Panel;
  return <Panel />;
}

export function start(header) {
  globalThis[Symbol.for("ewe.sdk.v1")] = api;
  theme("light");
  host.on("pulse", () => count.update(n => n + 1));
  mount(() => <View class="flex-1" style={{ backgroundColor: token("background") }}>
    {header()}
    <View testID="toggle" onPress={() => theme(mode() === "dark" ? "light" : "dark")} style={{ padding: 12 }}>
      <Text style={{ color: token("foreground") }}>{"Theme: " + mode()}</Text>
    </View>
    {render(slots.probe())}
    {render(slots.peer())}
  </View>);
}

export function snapshot() {
  return { count: count(), mode: mode(), color: token("background"), active,
    stale: retired.some(r => r.owner.events !== r.events || r.owner.ticks !== r.ticks), retired: retired.length };
}

export function changeTheme(next) {
  try { theme(next); } catch (error) {
    if (next !== "invalid") throw error;
    return String(error);
  }
}
