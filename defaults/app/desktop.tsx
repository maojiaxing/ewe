import { ErrorBoundary, host, PanResponder, platform, setColorScheme, signal, Text, windowSize } from "nsh";
import {
  Application,
  displays,
  FileDialog,
  GlobalShortcut,
  Menu,
  titleBar,
  Tray,
  Window,
  windowState,
  type WindowRef,
} from "nsh/desktop";
import { Extensions } from "nsh/extensions";
import { __component, __PanelContext as PanelContext, agent, call, theme, themeMeta, workspace } from "ewe";
import { effect, View } from "ewe/ui";
import {
  activeTitle,
  clearError,
  currentChrome,
  enterStudioMode,
  failure,
  getExtensionRevisions,
  getRecentErrors,
  setRevision,
  start,
} from "./index";

const DEFAULT_SIDE_SLOT = "workspace-side";
const PET_SIZE = 56;
const BUBBLE_W = 356;
const BUBBLE_H = 420;
const DRAG_THRESHOLD_PX = 4;

type CompanionLifecyclePolicy = "follow_main_window" | "resident_in_tray";

const lifecyclePolicy = signal<CompanionLifecyclePolicy>("follow_main_window");
const petOpen = signal<boolean>(true);
const petMuted = signal<boolean>(false);
const bubbleOpen = signal<boolean>(false);
const petBounds = signal<{ x: number; y: number; displayId?: string }>({ x: 80, y: 80 });
const companionRev = signal<number>(0);

let mainRef: WindowRef | null = null;
let l0Ref: WindowRef | null = null;
let l1Ref: WindowRef | null = null;

function keyOf(id: string): string {
  if (id.startsWith("frame.ewe.")) return "frame/" + id.slice("frame.ewe.".length);
  if (id.startsWith("mod.local.")) return id.slice("mod.local.".length);
  return id;
}

function runCmd(name: string, args: Record<string, unknown> = {}) {
  void call("v1.command.run", { name, args }).catch(() => {});
}

function getMainWindow(): WindowRef | null {
  try {
    return mainRef ?? Window.get("main") ?? null;
  } catch {
    return mainRef;
  }
}

function clampToVisibleDisplays(x: number, y: number, w: number, h: number) {
  try {
    const list = displays?.() ?? [];
    if (list.length === 0) return { x, y, displayId: undefined as string | undefined };
    const cx = x + w / 2;
    const cy = y + h / 2;
    let chosen = list.find((d: any) => {
      const vb = d.visibleBounds ?? d.bounds;
      return (
        vb &&
        cx >= vb.origin.x &&
        cx <= vb.origin.x + vb.size.width &&
        cy >= vb.origin.y &&
        cy <= vb.origin.y + vb.size.height
      );
    });
    if (!chosen) {
      chosen = list.find((d: any) => d.primary) ?? list[0];
    }
    const vb = chosen.visibleBounds ?? chosen.bounds;
    const minX = vb.origin.x;
    const minY = vb.origin.y;
    const maxX = Math.max(minX, vb.origin.x + vb.size.width - w);
    const maxY = Math.max(minY, vb.origin.y + vb.size.height - h);
    return {
      x: Math.round(Math.max(minX, Math.min(maxX, x))),
      y: Math.round(Math.max(minY, Math.min(maxY, y))),
      displayId: chosen.id ? String(chosen.id) : undefined,
      visibleBounds: vb,
    };
  } catch {
    return { x: Math.round(x), y: Math.round(y), displayId: undefined as string | undefined };
  }
}

function defaultPetOrigin() {
  try {
    const list = displays?.() ?? [];
    const primary = list.find((d: any) => d.primary) ?? list[0];
    const vb = primary?.visibleBounds ?? primary?.bounds;
    if (vb) {
      return {
        x: Math.round(vb.origin.x + vb.size.width - PET_SIZE - 28),
        y: Math.round(vb.origin.y + vb.size.height - PET_SIZE - 28),
        displayId: primary.id ? String(primary.id) : undefined,
      };
    }
  } catch {}
  return { x: 960, y: 640, displayId: undefined };
}

function persistCompanionState(patch: Record<string, unknown>) {
  void call("v1.companion.state.set", patch).catch(() => {});
}

function positionL1BubbleNearPet() {
  const cur = petBounds();
  const clampedPet = clampToVisibleDisplays(cur.x, cur.y, PET_SIZE, PET_SIZE);
  const vb = (clampedPet as any).visibleBounds ?? {
    origin: { x: 0, y: 0 },
    size: { width: 1440, height: 900 },
  };
  const openLeft = clampedPet.x + PET_SIZE / 2 > vb.origin.x + vb.size.width / 2;
  const openUp = clampedPet.y + PET_SIZE / 2 > vb.origin.y + vb.size.height / 2;
  const rawX = openLeft ? clampedPet.x - BUBBLE_W - 10 : clampedPet.x + PET_SIZE + 10;
  const rawY = openUp ? clampedPet.y + PET_SIZE - BUBBLE_H : clampedPet.y;
  const placed = clampToVisibleDisplays(rawX, rawY, BUBBLE_W, BUBBLE_H);
  try {
    l1Ref?.setBounds({ origin: { x: placed.x, y: placed.y }, size: { width: BUBBLE_W, height: BUBBLE_H } });
  } catch {}
}

function isInEweView(): boolean {
  if (workspace.mode() === "ewe") return true;
  const conv = agent.conversation();
  if (!conv) return false;
  return (
    conv.scope === "ewe" ||
    conv.thread_type === "ewe" ||
    conv.active_bot_tag?.toLowerCase() === "ewe"
  );
}

function toggleCompanionBubble() {
  if (isInEweView()) {
    bubbleOpen.set(false);
    focusMainWindow();
    return;
  }
  if (!petOpen()) {
    petOpen.set(true);
    persistCompanionState({ hidden: false });
  }
  const next = !bubbleOpen();
  bubbleOpen.set(next);
  if (next) {
    queueMicrotask(() => {
      positionL1BubbleNearPet();
      try {
        l1Ref?.focus();
      } catch {}
    });
  }
}

function focusMainWindow() {
  try {
    const main = getMainWindow();
    main?.show();
    main?.focus();
  } catch {}
}

function openStudioInMainWindow(cid?: string | null) {
  bubbleOpen.set(false);
  focusMainWindow();
  void enterStudioMode(cid);
}

function resetCompanionPosition() {
  petOpen.set(true);
  const def = defaultPetOrigin();
  petBounds.set(def);
  try {
    l0Ref?.setBounds({ origin: { x: def.x, y: def.y }, size: { width: PET_SIZE, height: PET_SIZE } });
  } catch {}
  persistCompanionState({
    hidden: false,
    x: def.x,
    y: def.y,
    displayId: def.displayId ?? null,
  });
}

function quitApplicationCleanly() {
  bubbleOpen.set(false);
  petOpen.set(false);
  try {
    l1Ref?.close();
  } catch {}
  try {
    l0Ref?.close();
  } catch {}
  try {
    getMainWindow()?.close();
  } catch {}
  try {
    GlobalShortcut?.unregisterAll?.();
  } catch {}
  try {
    Application?.quit?.();
  } catch {}
}

function handleMainClosePress() {
  if (lifecyclePolicy() === "resident_in_tray") {
    try {
      getMainWindow()?.hide();
    } catch {}
  } else {
    quitApplicationCleanly();
  }
}

function setupLifecycleAndTray() {
  effect(() => {
    const policy = lifecyclePolicy();
    try {
      if (policy === "resident_in_tray") {
        Application?.setQuitMode?.("explicit");
        Tray?.set?.({
          tooltip: "ewe · pixelEwe Companion",
          onClick: () => focusMainWindow(),
          menu: [
            { label: "聚焦主工作台", onSelect: () => focusMainWindow() },
            { label: "打开 @ewe 气泡", onSelect: () => toggleCompanionBubble() },
            { label: "进入 @ewe Studio", onSelect: () => openStudioInMainWindow() },
            { type: "separator" },
            { label: "重置小羊位置", onSelect: () => resetCompanionPosition() },
            { type: "separator" },
            { label: "退出 ewe", onSelect: () => quitApplicationCleanly() },
          ],
        });
      } else {
        Application?.setQuitMode?.("lastWindowClosed");
        Tray?.set?.(null);
      }
    } catch {}
  });
}

function MainWindowViewportBridge() {
  effect(() => {
    const { left, right } = titleBar();
    const st = windowState();
    const width =
      st?.contentBounds?.size?.width ||
      st?.bounds?.size?.width ||
      windowSize().width ||
      1280;
    host.post("v1.desktop.viewport", { width, left, right });
  });
  return null;
}

function renderCompanionContent(mode: "l0-pet" | "l1-bubble") {
  const colors = theme();
  const bridge = {
    getRecentErrors,
    getExtensionRevisions,
    onOpenConsole: (cid?: string | null) => openStudioInMainWindow(cid),
    onCloseBubble: () => bubbleOpen.set(false),
    onFocusMain: () => focusMainWindow(),
    onHidePet: () => {
      petOpen.set(false);
      bubbleOpen.set(false);
      persistCompanionState({ hidden: true });
    },
    onResetPosition: () => resetCompanionPosition(),
  };

  return (
    <View class="flex-1 flex-col min-w-0 min-h-0">
      {() => {
        void companionRev();
        const Companion = __component("frame/ewe-companion");
        if (!Companion) {
          return (
            <View class="flex-1 items-center justify-center p-2">
              <Text class="text-xs" style={{ color: colors.muted }}>
                pixelEwe
              </Text>
            </View>
          );
        }
        const client = {
          props: {
            mode,
            bridge,
            muted: petMuted(),
            active: bubbleOpen() || workspace.mode() === "ewe",
          },
          storage: {
            get: async () => null,
            set: async () => ({ ok: true }),
            remove: async () => ({ ok: true, removed: false }),
          },
        };
        return (
          <ErrorBoundary
            fallback={(err) => (
              <View class="p-2">
                <Text class="text-xs" style={{ color: colors.blocked }}>
                  {String(err?.message || err)}
                </Text>
              </View>
            )}
          >
            <PanelContext.Provider value={client}>
              <Companion />
            </PanelContext.Provider>
          </ErrorBoundary>
        );
      }}
    </View>
  );
}

function DesktopCompanionWindows() {
  let dragStartOrigin = { x: 0, y: 0 };
  let moved = false;
  let lastTapAt = 0;
  let lastBoundsPush = 0;

  const l0Responder = PanResponder.create({
    onStartShouldSetPanResponder: () => true,
    onMoveShouldSetPanResponder: () => true,
    onPanResponderGrant: () => {
      const st = l0Ref?.state?.();
      dragStartOrigin = st?.bounds?.origin
        ? { x: st.bounds.origin.x, y: st.bounds.origin.y }
        : { x: petBounds().x, y: petBounds().y };
      moved = false;
    },
    onPanResponderMove: (_ev: any, g: { dx: number; dy: number }) => {
      if (Math.hypot(g.dx, g.dy) > DRAG_THRESHOLD_PX) {
        moved = true;
      }
      if (moved) {
        const now = Date.now();
        if (now - lastBoundsPush < 16) return;
        lastBoundsPush = now;
        const nextX = dragStartOrigin.x + g.dx;
        const nextY = dragStartOrigin.y + g.dy;
        try {
          l0Ref?.setBounds({ origin: { x: Math.round(nextX), y: Math.round(nextY) } });
        } catch {}
      }
    },
    onPanResponderRelease: (_ev: any, g: { dx: number; dy: number }) => {
      if (moved) {
        const clamped = clampToVisibleDisplays(
          dragStartOrigin.x + g.dx,
          dragStartOrigin.y + g.dy,
          PET_SIZE,
          PET_SIZE,
        );
        petBounds.set({ x: clamped.x, y: clamped.y, displayId: clamped.displayId });
        try {
          l0Ref?.setBounds({ origin: { x: clamped.x, y: clamped.y } });
        } catch {}
        persistCompanionState({
          x: clamped.x,
          y: clamped.y,
          displayId: clamped.displayId ?? null,
        });
        return;
      }
      const now = Date.now();
      if (now - lastTapAt < 320) {
        lastTapAt = 0;
        openStudioInMainWindow();
      } else {
        lastTapAt = now;
        toggleCompanionBubble();
      }
    },
  });

  const showPetContextMenu = () => {
    try {
      void Menu.popup([
        { label: "进入 @ewe Studio", onSelect: () => openStudioInMainWindow() },
        { label: "聚焦主工作台（Chat / Code）", onSelect: () => focusMainWindow() },
        { type: "separator" },
        {
          label: petMuted() ? "开启状态提醒" : "静音状态提醒",
          onSelect: () => {
            const next = !petMuted();
            petMuted.set(next);
            persistCompanionState({ muted: next });
          },
        },
        { label: "重置小羊位置", onSelect: () => resetCompanionPosition() },
        {
          label: "隐藏小羊",
          onSelect: () => {
            petOpen.set(false);
            bubbleOpen.set(false);
            persistCompanionState({ hidden: true });
          },
        },
        { type: "separator" },
        { label: "退出 ewe", onSelect: () => quitApplicationCleanly() },
      ]);
    } catch {}
  };

  const petVisible = () => petOpen() && !isInEweView();
  const bubbleVisible = () => bubbleOpen() && !isInEweView();

  effect(() => {
    if (isInEweView() && bubbleOpen()) {
      bubbleOpen.set(false);
    }
  });

  return (
    <>
      {/* L0: Transparent frameless floating pixelEwe pet window */}
      <Window
        id="pixel-ewe-l0"
        kind="panel"
        frame="none"
        transparent={true}
        shadow={false}
        level="floating"
        taskbar={false}
        focusable={false}
        activate={false}
        workspaces="all"
        resizable={false}
        defaultSize={{ width: PET_SIZE, height: PET_SIZE }}
        open={petVisible()}
        onOpenChange={(ev) => {
          if (!ev.open && !isInEweView()) petOpen.set(false);
        }}
        ref={(node) => {
          l0Ref = node;
          const cur = petBounds();
          const clamped = clampToVisibleDisplays(cur.x, cur.y, PET_SIZE, PET_SIZE);
          try {
            node.setBounds({
              origin: { x: clamped.x, y: clamped.y },
              size: { width: PET_SIZE, height: PET_SIZE },
            });
          } catch {}
        }}
      >
        <View
          class="flex-1 items-center justify-center"
          style={{ backgroundColor: "transparent" }}
          {...l0Responder.panHandlers}
          onContextMenu={showPetContextMenu}
        >
          {renderCompanionContent("l0-pet")}
        </View>
      </Window>

      {/* L1: Quadrant-adaptive popup bubble */}
      <Window
        id="pixel-ewe-l1"
        kind="popup"
        frame="none"
        transparent={true}
        level="floating"
        taskbar={false}
        closeOnEscape={true}
        closeOnBlur={true}
        resizable={false}
        defaultSize={{ width: BUBBLE_W, height: BUBBLE_H }}
        open={bubbleVisible()}
        onOpenChange={(ev) => {
          bubbleOpen.set(ev.open);
        }}
        ref={(node) => {
          l1Ref = node;
          positionL1BubbleNearPet();
        }}
      >
        {renderCompanionContent("l1-bubble")}
      </Window>
    </>
  );
}

const IS_MACOS = platform.os === "macos";

Menu.setApplicationMenu([
  {
    label: "ewe",
    submenu: [
      { role: "about" },
      { type: "separator" },
      IS_MACOS && {
        label: "Settings…",
        shortcut: "mod+,",
        onSelect: () => runCmd("frame.open", { screen: "settings" }),
      },
      IS_MACOS && { type: "separator" },
      { role: "hide" },
      { role: "hideOthers" },
      { role: "showAll" },
      { type: "separator" },
      { label: "Quit ewe", shortcut: "mod+q", onSelect: () => quitApplicationCleanly() },
    ],
  },
  {
    label: "File",
    submenu: [
      {
        label: "New Session",
        shortcut: "mod+n",
        onSelect: () => {
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
          void call("v1.agent.active.set", {
            scope: currentChrome().mode,
            threadType: currentChrome().mode === "ewe" ? "ewe" : "chat",
          }).catch(() => {});
        },
      },
      {
        label: "New Project…",
        onSelect: () => runCmd("frame.open", { screen: "settings", tab: "projects" }),
      },
      !IS_MACOS && { type: "separator" },
      !IS_MACOS && {
        label: "Settings",
        shortcut: "mod+,",
        onSelect: () => runCmd("frame.open", { screen: "settings" }),
      },
      !IS_MACOS && { type: "separator" },
      !IS_MACOS && { label: "Quit", shortcut: "mod+q", onSelect: () => quitApplicationCleanly() },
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
      {
        label: "安全重载界面",
        onSelect: () => {
          void boot().catch((err) => failed("app", err));
        },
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
        shortcut: "mod+1",
        onSelect: () => {
          void workspace.setMode("chat").catch(() => {});
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
        },
      },
      {
        label: "Code",
        shortcut: "mod+2",
        onSelect: () => {
          void workspace.setMode("code").catch(() => {});
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
        },
      },
      {
        label: "Studio (@ewe)",
        shortcut: "mod+3",
        onSelect: () => openStudioInMainWindow(),
      },
      { type: "separator" },
      {
        label: "Library",
        onSelect: () =>
          runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-library" }),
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
      { label: "显示 / 重置 pixelEwe", onSelect: () => resetCompanionPosition() },
      { label: "进入 @ewe Studio", onSelect: () => openStudioInMainWindow() },
      { type: "separator" },
      { role: "minimize" },
      { role: "zoom" },
      { role: "toggleFullScreen" },
      { role: "close" },
    ],
  },
]);

// Restore persisted companion position & lifecycle policy before mounting native windows
void (async () => {
  const def = defaultPetOrigin();
  petBounds.set(def);
  try {
    const saved = await call<any>("v1.companion.state.get", {}).catch(() => null);
    if (saved && typeof saved.x === "number" && typeof saved.y === "number") {
      const clamped = clampToVisibleDisplays(saved.x, saved.y, PET_SIZE, PET_SIZE);
      petBounds.set({ x: clamped.x, y: clamped.y, displayId: clamped.displayId });
      l0Ref?.setBounds({ origin: { x: clamped.x, y: clamped.y } });
    }
    if (saved?.hidden === true) petOpen.set(false);
    if (saved?.muted === true) petMuted.set(true);
    if (saved?.lifecyclePolicy === "resident_in_tray") {
      lifecyclePolicy.set("resident_in_tray");
    }
  } catch {}
})();

try {
  void GlobalShortcut?.register?.("alt+shift+e", () => {
    toggleCompanionBubble();
  })?.catch?.(() => {});
} catch {}

// In NSH Window Model v2, declaring companion <Window> elements disables the implicit
// first window, so the main workbench MUST be explicitly wrapped in the first <Window id="main">.
start(() => FileDialog.openFolder(), {
  nativeCompanion: true,
  onCompanionToggle: () => toggleCompanionBubble(),
  onCompanionConsole: (cid) => openStudioInMainWindow(cid),
  wrapMainWindow: (renderMain) => (
    <Window
      id="main"
      kind="normal"
      title={activeTitle()}
      defaultSize={{ width: 1280, height: 820 }}
      restoreBounds={true}
      titleBar={{ style: "hidden", height: 40, controls: "system" }}
      closeOnPress={false}
      onClosePress={handleMainClosePress}
      ref={(node) => {
        mainRef = node;
      }}
    >
      <MainWindowViewportBridge />
      {renderMain()}
    </Window>
  ),
  extraRootChildren: () => <DesktopCompanionWindows />,
});

setupLifecycleAndTray();

effect(() => setColorScheme(themeMeta().is_dark ? "dark" : "light"));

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
        if (key === "frame/ewe-companion") companionRev.update((n) => n + 1);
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
      if (key === "frame/ewe-companion") companionRev.update((n) => n + 1);
    }
  }
  applied(0);
}
void boot().catch((error) => failed("app", error));
