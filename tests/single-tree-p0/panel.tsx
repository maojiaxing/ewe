// The builder supplies slot and version before bundling each independent module.
import { cleanup, host, signal, Text, token, View } from "nsh";
import { Button } from "nsh/base";

export default function activate(api) {
  if (version === 3) throw new Error("P0 activation v3");
  if (api !== globalThis[Symbol.for("ewe.sdk.v1")] || api.signal !== signal || api.Button !== Button)
    throw new Error("module identity mismatch");

  function Panel() {
    const owner = api.open(slot, version);
    host.on("pulse", () => owner.events++);
    const timer = setInterval(() => owner.ticks++, 20);
    cleanup(() => {
      clearInterval(timer);
      api.close(owner);
    });
    return <View testID={slot} style={{ backgroundColor: token("background"), padding: 16 }}>
      <Text style={{ color: token("foreground") }}>{slot + " v" + version + " / " + api.count()}</Text>
    </View>;
  }
  return api.register(slot, Panel);
}
