import { host, setColorScheme, windowSize } from "nsh";
import { currentWindow, FileDialog, Menu, titleBar } from "nsh/desktop";
import { Extensions } from "nsh/extensions";
import { call, themeMeta, workspace } from "ewe";
import { effect } from "ewe/ui";
import { activeTitle, clearError, currentChrome, failure, setRevision, start } from "./index";

const DEFAULT_SIDE_SLOT = "workspace-side";

function keyOf(id: string): string {
  if (id.startsWith("frame.ewe.")) return "frame/" + id.slice("frame.ewe.".length);
  if (id.startsWith("mod.local.")) return id.slice("mod.local.".length);
  return id;
}

function runCmd(name: string, args: Record<string, unknown> = {}) {
  void call("v1.command.run", { name, args }).catch(() => {});
}

Menu.setApplicationMenu([
  { label: "ewe", submenu: [{ role: "quit" }] },
  {
    label: "File",
    submenu: [
      {
        label: "New Session",
        shortcut: "mod+n",
        onSelect: () => {
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
          void call("v1.agent.active.set", { scope: currentChrome().mode }).catch(() => {});
        },
      },
      {
        label: "New Project...",
        onSelect: () => runCmd("frame.open", { screen: "settings", tab: "projects" }),
      },
      { type: "separator" },
      {
        label: "Settings",
        shortcut: "mod+,",
        onSelect: () => runCmd("frame.open", { screen: "settings" }),
      },
      { type: "separator" },
      { role: "quit" },
    ],
  },
  {
    label: "Edit",
    submenu: [
      { role: "undo" },
      { role: "redo" },
      { type: "separator" },
      { role: "cut" },
      { role: "copy" },
      { role: "paste" },
      { role: "selectAll" },
      { type: "separator" },
      {
        label: "Search",
        shortcut: "mod+k",
        onSelect: () => runCmd("frame.open", { screen: "search" }),
      },
    ],
  },
  {
    label: "View",
    submenu: [
      {
        label: "Toggle Sidebar",
        shortcut: "mod+b",
        onSelect: () => runCmd("layout.toggle", { id: "navigator" }),
      },
      {
        label: "Toggle Details",
        shortcut: "mod+shift+d",
        onSelect: () => void workspace.toggleDetails().catch(() => {}),
      },
      {
        label: "Toggle Side Panel",
        shortcut: "mod+\\",
        onSelect: () => runCmd("workspace.panel.toggle", { slot: DEFAULT_SIDE_SLOT }),
      },
      {
        label: "Expand Side Panel",
        shortcut: "mod+shift+enter",
        onSelect: () => runCmd("workspace.panel.expand.toggle", { slot: DEFAULT_SIDE_SLOT }),
      },
      { type: "separator" },
      {
        label: "Command Palette",
        shortcut: "mod+shift+p",
        onSelect: () => runCmd("frame.open", { screen: "palette" }),
      },
      {
        label: "Toggle Theme",
        onSelect: () => runCmd("theme.toggle", {}),
      },
      {
        label: "System / DevTools",
        onSelect: () =>
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-system" }),
      },
    ],
  },
  {
    label: "Go",
    submenu: [
      {
        label: "Back",
        onSelect: () => void workspace.goHistory(-1).catch(() => {}),
      },
      {
        label: "Forward",
        onSelect: () => void workspace.goHistory(1).catch(() => {}),
      },
      { type: "separator" },
      {
        label: "Chat",
        onSelect: () => {
          void workspace.setMode("chat").catch(() => {});
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
        },
      },
      {
        label: "Studio",
        onSelect: () => {
          void workspace.setMode("studio").catch(() => {});
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
        },
      },
      {
        label: "Inbox",
        onSelect: () =>
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-review" }),
      },
      {
        label: "Tasks",
        onSelect: () =>
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-tasks" }),
      },
    ],
  },
  {
    label: "Window",
    submenu: [
      { role: "minimize" },
      { role: "zoom" },
      { role: "toggleFullScreen" },
      { role: "close" },
    ],
  },
]);

start(() => FileDialog.openFolder());
effect(() => setColorScheme(themeMeta().is_dark ? "dark" : "light"));
effect(() => {
  const title = activeTitle();
  try {
    currentWindow?.()?.set({ title });
  } catch {}
});
effect(() => {
  const { left, right } = titleBar();
  host.post("v1.desktop.viewport", { width: windowSize().width, left, right });
});

// The host waits for each acknowledgement before replacing the next staged package.
function applied(rev: number) {
  host.post("v1.extension.applied", { rev });
}

// QuickJS Error.stack contains the frames but not the message.
function failed(key: string, error: unknown) {
  failure(key, error instanceof Error ? `${error}\n${error.stack || ""}` : error);
}

async function update({ key, id, rev }: { key: string; id: string; rev: number }, remove: boolean) {
  try {
    if (remove) {
      await Extensions.uninstall(id);
      failure(key, `找不到扩展 ${key}`);
    } else {
      // NSH reactivates the previous module on setup failure. Never dispose it here.
      const result = await Extensions.install(id);
      if (!result.ok) {
        failed(key, result.error);
      } else {
        clearError(key);
        setRevision(key, String(rev));
      }
    }
  } catch (error) {
    failed(key, error);
  } finally {
    applied(rev);
  }
}

host.on("v1.extension.error", ({ key, error }) => failure(key, error));
host.on("v1.extension.hot_install", (item) => update(item, false));
host.on("v1.extension.hot_uninstall", (item) => update(item, true));

async function boot() {
  const results = await Extensions.activate(Object.freeze({}));
  for (const { id, ok, error } of results) {
    const key = keyOf(id);
    if (!ok) failed(key, error);
    else {
      clearError(key);
      setRevision(key, "boot");
    }
  }
  applied(0);
}
void boot().catch((error) => failed("app", error));
