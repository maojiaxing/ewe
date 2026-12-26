import { setTheme } from "nsh";
import * as sdk from "ewe";

// Imported before the App entry, outside every panel's reactive owner.
sdk.__startTheme(setTheme);
sdk.agent.state();
sdk.agent.profiles();
sdk.agent.onSubagentChange(() => {});
sdk.workspace.chrome();
Object.defineProperty(globalThis, Symbol.for("ewe.sdk.v1"), { value: Object.freeze({ ...sdk }) });
