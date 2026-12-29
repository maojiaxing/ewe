import {
  effect,
  ErrorBoundary,
  host,
  keymap,
  mount,
  Overlay,
  PanResponder,
  signal,
  Text,
  View,
  windowSize,
} from "nsh";
import { Button } from "nsh/base";
import {
  __component,
  __PanelContext as PanelContext,
  agent,
  call,
  theme,
  workspace,
  type TopChromeViewModel,
} from "ewe";
import { NavigatorTitleBar, PanelTabBar, WorkspaceTitleBar } from "./chrome";

interface SlotEntry {
  extKey: string;
  props: Record<string, any>;
  route: { extKey: string; copyKey: string; generation: number };
  shown: boolean;
}

interface LayoutDoc {
  name: string;
  title?: string;
  floating?: FloatingBlock[];
  root: LayoutNode;
}

interface FloatingBlock {
  id: string;
  edge: string;
  align: string;
  peek?: number;
  content: { mod?: string; extension?: string; props?: Record<string, any> };
}

interface PaneFrame {
  gap?: number;
  radius?: number;
  background?: string;
  border?: { width: number; color: string };
  focus?: { width: number; color: string };
  veil?: number;
}

type NodeSize = number | { px: number } | { weight: number };

interface LayoutNode {
  type: "row" | "column" | "stack" | "block" | "panel_slot";
  id: string;
  size?: NodeSize;
  flex?: number;
  gap?: number;
  padding?: number;
  background?: string;
  pane?: PaneFrame;
  resizable?: boolean;
  hidden?: boolean;
  active?: string;
  children?: LayoutNode[];
  content?: { mod?: string; extension?: string; props?: Record<string, any> };
}

interface ShellState {
  active_layout?: string;
  active_frame_screen?: string | null;
  active_frame_params?: Record<string, any> | null;
  focused_pane_id?: string | null;
  [key: string]: any;
}

interface KeysConfig {
  global?: Record<string, string | [string, Record<string, any>]>;
}

const DEFAULT_SIDE_SLOT = "workspace-side";

// Fine-grained signals so layout/state updates never remount unchanged panels or siblings.
const rootIdSignal = signal<string>("");
const hasWorkspaceSignal = signal<boolean>(true);
const floatingIdsSignal = signal<string[]>([]);
const titleSignal = signal<string>("ewe");
const activeFrameSignal = signal<string | null>(
  host.params.__ewe_state?.active_frame_screen ?? null,
);
const activeFrameParamsSignal = signal<Record<string, any>>(
  host.params.__ewe_state?.active_frame_params ?? {},
);
const focusedPaneSignal = signal<string | null>(
  host.params.__ewe_state?.focused_pane_id ?? null,
);
const keysSignal = signal<KeysConfig>(host.params.__ewe_keys ?? {});
let latestSlots: Record<string, SlotEntry> = { ...(host.params.__ewe_slots ?? {}) };

const nodeSignals = new Map<string, ReturnType<typeof signal<LayoutNode | null>>>();
const nodeTypeSignals = new Map<string, ReturnType<typeof signal<string>>>();
const extKeySignals = new Map<string, ReturnType<typeof signal<string | null>>>();
const childIdsSignals = new Map<string, ReturnType<typeof signal<string[]>>>();
const stackMountedSignals = new Map<string, ReturnType<typeof signal<string[]>>>();
const seenVisibleSignals = new Map<string, ReturnType<typeof signal<boolean>>>();
const floatingSignals = new Map<string, ReturnType<typeof signal<FloatingBlock | null>>>();
const errors = new Map<string, ReturnType<typeof signal<string>>>();
const recentErrorsLog: string[] = [];
const revisions = new Map<string, string>();
const revSignals = new Map<string, ReturnType<typeof signal<string>>>();
let reportSeq = 0;

interface WebCompanionController {
  toggleBubble: () => void;
  openConsole: () => void;
  resetPosition: () => void;
  closeTopLayer: () => boolean;
}
let webCompanionCtrl: WebCompanionController | null = null;

export function getRecentErrors(): string[] {
  return [...recentErrorsLog];
}

export function getExtensionRevisions(): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of revisions.entries()) {
    out[k] = v;
  }
  return out;
}

function getRevSignal(key: string) {
  let sig = revSignals.get(key);
  if (!sig) {
    sig = signal<string>(revisions.get(key) ?? "");
    revSignals.set(key, sig);
  }
  return sig;
}

function sameIds(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

function getNodeSignal(id: string) {
  let sig = nodeSignals.get(id);
  if (!sig) {
    sig = signal<LayoutNode | null>(null);
    nodeSignals.set(id, sig);
  }
  return sig;
}

function getNodeTypeSignal(id: string) {
  let sig = nodeTypeSignals.get(id);
  if (!sig) {
    sig = signal<string>("");
    nodeTypeSignals.set(id, sig);
  }
  return sig;
}

function getExtKeySignal(id: string) {
  let sig = extKeySignals.get(id);
  if (!sig) {
    sig = signal<string | null>(null);
    extKeySignals.set(id, sig);
  }
  return sig;
}

function getChildIdsSignal(id: string) {
  let sig = childIdsSignals.get(id);
  if (!sig) {
    sig = signal<string[]>([]);
    childIdsSignals.set(id, sig);
  }
  return sig;
}

function getStackMountedSignal(id: string) {
  let sig = stackMountedSignals.get(id);
  if (!sig) {
    sig = signal<string[]>([]);
    stackMountedSignals.set(id, sig);
  }
  return sig;
}

function getSeenVisibleSignal(id: string) {
  let sig = seenVisibleSignals.get(id);
  if (!sig) {
    sig = signal<boolean>(false);
    seenVisibleSignals.set(id, sig);
  }
  return sig;
}

function getFloatingSignal(id: string) {
  let sig = floatingSignals.get(id);
  if (!sig) {
    sig = signal<FloatingBlock | null>(null);
    floatingSignals.set(id, sig);
  }
  return sig;
}

function errorSignal(key: string) {
  let sig = errors.get(key);
  if (!sig) {
    sig = signal("");
    errors.set(key, sig);
  }
  return sig;
}

export function clearError(key: string) {
  errorSignal(key).set("");
}

export function setRevision(key: string, revision: string) {
  revisions.set(key, revision);
  getRevSignal(key).set(revision);
}

export function failure(key: string, error: any) {
  const detail = String(error?.stack || error);
  errorSignal(key).set(detail);
  const firstLine = detail.split("\n")[0]?.trim().slice(0, 200) || "unknown error";
  recentErrorsLog.unshift(`${key}: ${firstLine}`);
  if (recentErrorsLog.length > 5) recentErrorsLog.length = 5;
  void call("v1.tree.error", { key, detail }).catch(() => {});
}

export function activeTitle(): string {
  return titleSignal() || "ewe";
}

export function currentChrome(): TopChromeViewModel {
  return (
    workspace.chrome() ??
    host.params.__ewe_chrome ?? {
      sidebarWidth: 264,
      sideWidth: 400,
      detailsWidth: 260,
      viewportWidth: 1280,
      chromeInsetLeft: 0,
      chromeInsetRight: 0,
      mergeSideTabsInHeader: false,
      sidebarHidden: false,
      detailsOpen: false,
      sideOpen: false,
      sideOverlay: false,
      expanded: false,
      canExpand: false,
      navDot: "none",
      mode: "chat",
      previousMode: "chat",
      activeSurface: "pane-chat",
      activeTitle: "ewe",
      activeConversationId: null,
      canGoBack: false,
      canGoForward: false,
      panels: [],
      openTabs: [],
      activePanelId: null,
      isDark: false,
      themeName: "light",
    }
  );
}

function applyLayoutDoc(doc: LayoutDoc | null | undefined, authored?: LayoutDoc | null) {
  const nextTitle = (authored?.title ?? doc?.title ?? "").trim() || "ewe";
  if (titleSignal() !== nextTitle) titleSignal.set(nextTitle);
  if (!doc?.root) return;

  const liveIds = new Set<string>();
  let foundWorkspace = false;

  const walk = (node: LayoutNode, parentVisible: boolean) => {
    liveIds.add(node.id);
    if (node.id === "workspace") foundWorkspace = true;
    const isVisible = parentVisible && !node.hidden;
    if (isVisible) {
      const seen = getSeenVisibleSignal(node.id);
      if (!seen()) seen.set(true);
    }
    getNodeSignal(node.id).set(node);
    const typeSig = getNodeTypeSignal(node.id);
    if (typeSig() !== node.type) typeSig.set(node.type);
    const extKey = slotExtKey(node);
    const extSig = getExtKeySignal(node.id);
    if (extSig() !== extKey) extSig.set(extKey);

    const children = node.children ?? [];
    const nextChildIds = children.map((c) => c.id);
    const childSig = getChildIdsSignal(node.id);
    if (!sameIds(childSig(), nextChildIds)) {
      childSig.set(nextChildIds);
    }

    if (node.type === "stack") {
      const activeId = node.active ?? nextChildIds[0] ?? "";
      const mountedSig = getStackMountedSignal(node.id);
      const current = mountedSig().filter((id) => nextChildIds.includes(id));
      if (isVisible && activeId && nextChildIds.includes(activeId) && !current.includes(activeId)) {
        current.push(activeId);
      }
      if (!sameIds(mountedSig(), current)) {
        mountedSig.set(current);
      }
      for (const child of children) {
        walk(child, isVisible && child.id === activeId);
      }
    } else {
      for (const child of children) {
        walk(child, isVisible);
      }
    }
  };

  walk(doc.root, true);
  if (hasWorkspaceSignal() !== foundWorkspace) hasWorkspaceSignal.set(foundWorkspace);
  if (rootIdSignal() !== doc.root.id) rootIdSignal.set(doc.root.id);

  // Floating layers
  const floats = doc.floating ?? [];
  const nextFloatIds = floats.map((f) => f.id);
  for (const fl of floats) {
    getFloatingSignal(fl.id).set(fl);
  }
  if (!sameIds(floatingIdsSignal(), nextFloatIds)) {
    floatingIdsSignal.set(nextFloatIds);
  }
}

function applyShellState(st: ShellState | null | undefined) {
  if (!st || typeof st !== "object") return;
  const nextFrame = st.active_frame_screen ?? null;
  if (activeFrameSignal() !== nextFrame) activeFrameSignal.set(nextFrame);
  activeFrameParamsSignal.set(st.active_frame_params ?? {});
  const nextFocused = st.focused_pane_id ?? null;
  if (focusedPaneSignal() !== nextFocused) focusedPaneSignal.set(nextFocused);
}

function reportSlot(
  blockId: string,
  extKey: string,
  phase: string,
  visible: boolean,
  error?: string,
) {
  const loadId = ++reportSeq;
  void call("v1.devtools.slot.report", {
    blockId,
    extKey,
    loadId,
    revision: revisions.get(extKey) ?? "",
    phase,
    visible,
    error: error ?? null,
  }).catch(() => {});
}

// Per-copyKey serialized storage client so an outgoing cleanup write settles before a replacement's read.
interface ClientHandle {
  value: {
    props: Record<string, any>;
    storage: {
      get: (key: string) => Promise<unknown>;
      set: (key: string, value: unknown) => Promise<{ ok: boolean }>;
      remove: (key: string) => Promise<{ ok: boolean; removed: boolean }>;
    };
  };
  update: (entry: SlotEntry) => void;
}

const clients = new Map<string, ClientHandle>();
let pickFolder: (() => Promise<string | null>) | undefined;

function clientFor(copyKey: string, extKey: string, fallbackProps: Record<string, any>) {
  const entry = latestSlots[copyKey];
  let handle = clients.get(copyKey);
  if (!handle) {
    let currentRoute: SlotEntry["route"] | null = entry?.route ?? null;
    let tail: Promise<unknown> = Promise.resolve();
    const request = (method: string, key: string, value?: unknown) => {
      const route = currentRoute ?? latestSlots[copyKey]?.route;
      const result = tail.then(() => {
        if (!route) throw new Error(`slot ${copyKey} route unavailable`);
        return call("v1.storage." + method, { route, key, value });
      });
      tail = result.then(
        () => {},
        (err) => failure(extKey, err),
      );
      return result as Promise<any>;
    };
    const hostProps = extKey === "conversation" ? { blockId: copyKey, pickFolder } : { blockId: copyKey };
    const propsObj: Record<string, any> = { ...(entry?.props ?? fallbackProps), ...hostProps };
    handle = {
      value: {
        props: propsObj,
        storage: {
          get: (key) => request("get", key),
          set: (key, value) => request("set", key, value),
          remove: (key) => request("remove", key),
        },
      },
      update(next: SlotEntry) {
        currentRoute = next.route;
        for (const k of Object.keys(propsObj)) delete propsObj[k];
        Object.assign(propsObj, next.props ?? {}, hostProps);
      },
    };
    clients.set(copyKey, handle);
  } else if (entry) {
    handle.update(entry);
  }
  return handle.value;
}

function sizePx(size?: NodeSize): number | null {
  if (typeof size === "number") return size;
  if (size && typeof size === "object" && "px" in size) return size.px;
  return null;
}

function hasWeight(size?: NodeSize): boolean {
  return Boolean(size && typeof size === "object" && "weight" in size);
}

function resolveColor(token?: string): string | undefined {
  if (!token) return undefined;
  const colors = theme() as Record<string, string>;
  return colors[token] ?? token;
}

function slotExtKey(node: LayoutNode | null | undefined): string | null {
  const content = node?.content;
  if (!content) return null;
  return content.extension ?? content.mod ?? null;
}

function SlotContent(props: {
  copyKey: string;
  extKey: () => string | null;
  visible: () => boolean;
}) {
  const colors = theme();
  function renderFallback(key: string, error?: any, reset?: () => void) {
    if (error) {
      failure(key, error);
      reportSlot(props.copyKey, key, "error", props.visible(), String(error));
    }
    return (
      <View class="flex-1 flex-col">
        <View class="p-4 gap-2" testID={`slot-status-${key}`}>
          <Text numberOfLines={3} style={{ color: colors.muted }}>
            {errorSignal(key)() || "正在加载…"}
          </Text>
          <If when={Boolean(reset)}>
            <Button
              testID={`slot-retry-${key}`}
              class="px-2.5 py-1.5 rounded-md border flex-row items-center justify-center gap-1.5"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
                color: colors.foreground,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => {
                clearError(key);
                reset?.();
              }}
            >
              <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                重试
              </Text>
            </Button>
          </If>
        </View>
      </View>
    );
  }

  effect(() => {
    const key = props.extKey();
    const vis = props.visible();
    if (!key) return;
    const Panel = __component(key);
    void getRevSignal(key)();
    if (Panel) {
      reportSlot(props.copyKey, key, "mounted", vis);
    } else {
      reportSlot(props.copyKey, key, "loading", vis);
    }
  });

  return (
    <View class="flex-1 flex-col min-w-0 min-h-0">
      {() => {
        const key = props.extKey();
        if (!key) {
          return (
            <View class="p-4">
              <Text style={{ color: colors.muted }}>{`未配置区块 ${props.copyKey}`}</Text>
            </View>
          );
        }
        const Panel = __component(key);
        if (!Panel) return renderFallback(key);
        const client = clientFor(props.copyKey, key, latestSlots[props.copyKey]?.props ?? {});
        return (
          <ErrorBoundary fallback={(error, reset) => renderFallback(key, error, reset)}>
            <PanelContext.Provider value={client}>
              <Panel />
            </PanelContext.Provider>
          </ErrorBoundary>
        );
      }}
    </View>
  );
}

// Draggable splitter between adjacent visible children of a Row or Column.
function SplitHandle(props: {
  axis: "row" | "column";
  targetId: () => string;
  initialPx: () => number;
  direction: () => 1 | -1;
}) {
  const colors = theme();
  const dragging = signal(false);
  let startPx = 264;
  let lastSent = 0;

  const commit = (px: number, force: boolean) => {
    const clamped = Math.round(Math.max(160, Math.min(900, px)));
    const now = Date.now();
    if (!force && now - lastSent < 40) return;
    lastSent = now;
    void call("v1.command.run", {
      name: "layout.resize",
      args: { id: props.targetId(), px: clamped },
    }).catch(() => {});
  };

  const responder = PanResponder.create({
    onStartShouldSetPanResponder: () => true,
    onMoveShouldSetPanResponder: () => true,
    onPanResponderGrant: () => {
      startPx = props.initialPx();
      dragging.set(true);
    },
    onPanResponderMove: (_ev: any, gesture: { dx: number; dy: number }) => {
      const delta = props.axis === "row" ? gesture.dx : gesture.dy;
      commit(startPx + delta * props.direction(), false);
    },
    onPanResponderRelease: (_ev: any, gesture: { dx: number; dy: number }) => {
      dragging.set(false);
      const delta = props.axis === "row" ? gesture.dx : gesture.dy;
      commit(startPx + delta * props.direction(), true);
    },
    onPanResponderTerminate: () => {
      dragging.set(false);
    },
  });

  const isRow = props.axis === "row";
  return (
    <View
      testID={`ewe-splitter:${props.targetId()}`}
      desktop={{ windowDrag: false }}
      {...responder.panHandlers}
      style={{
        width: isRow ? 4 : undefined,
        height: isRow ? undefined : 4,
        backgroundColor: dragging() ? colors.accent : colors.border,
        opacity: dragging() ? 0.9 : 0.45,
      }}
    />
  );
}

function layoutStyleFor(
  node: LayoutNode | null,
  parentAxis: "row" | "column",
  isRoot: boolean,
  extra?: Record<string, any>,
): Record<string, any> {
  if (!node || node.hidden) {
    return { display: "none", pointerEvents: "none" };
  }
  const style: Record<string, any> = { display: "flex", ...extra };
  if (isRoot) {
    style.flex = 1;
  } else {
    const px = sizePx(node.size);
    if (px != null) {
      if (parentAxis === "row") style.width = px;
      else style.height = px;
    }
    if (node.flex != null || hasWeight(node.size)) {
      style.flex = node.flex ?? 1;
    }
  }
  if (node.padding != null) style.padding = node.padding;
  const bg = resolveColor(node.background);
  if (bg) style.backgroundColor = bg;
  return style;
}

function ContainerNodeView(props: {
  id: string;
  axis: "row" | "column";
  parentAxis: "row" | "column";
  parentPane: () => PaneFrame | undefined;
  parentVisible: () => boolean;
  isRoot: boolean;
}) {
  const nodeSig = getNodeSignal(props.id);
  const childIdsSig = getChildIdsSignal(props.id);
  const isWorkspace = props.id === "workspace";

  const childPane = () => nodeSig()?.pane ?? props.parentPane();
  const isVisible = () => props.parentVisible() && !nodeSig()?.hidden;

  function splitterTargetFor(childId: string): { targetId: string; px: number; dir: 1 | -1 } | null {
    const container = nodeSig();
    if (!container || container.resizable === false) return null;
    const ids = childIdsSig();
    const visible = ids.filter((cid) => {
      const n = getNodeSignal(cid)();
      return n && !n.hidden;
    });
    const idx = visible.indexOf(childId);
    if (idx < 0 || idx >= visible.length - 1) return null;
    const leftNode = getNodeSignal(visible[idx])();
    const rightNode = getNodeSignal(visible[idx + 1])();
    const leftPx = sizePx(leftNode?.size);
    if (leftPx != null) return { targetId: visible[idx], px: leftPx, dir: 1 };
    const rightPx = sizePx(rightNode?.size);
    if (rightPx != null) return { targetId: visible[idx + 1], px: rightPx, dir: -1 };
    return null;
  }

  const innerStyle = () => {
    const n = nodeSig();
    const extra: Record<string, any> = {};
    const gap = n?.pane?.gap ?? n?.gap;
    if (gap != null) extra.gap = gap;
    if (isWorkspace) {
      return {
        flex: 1,
        display: "flex",
        ...extra,
        ...(n?.padding != null ? { padding: n.padding } : {}),
        ...(resolveColor(n?.background) ? { backgroundColor: resolveColor(n?.background) } : {}),
      };
    }
    return layoutStyleFor(n, props.parentAxis, props.isRoot, extra);
  };

  const inner = (
    <View
      testID={`ewe-container:${props.id}`}
      class={
        props.axis === "row"
          ? "flex-row min-w-0 min-h-0 relative"
          : "flex-col min-w-0 min-h-0 relative"
      }
      style={innerStyle()}
    >
      <Each of={childIdsSig()} key={(cid) => cid}>
        {(cid) => {
          const split = () => splitterTargetFor(cid());
          return (
            <>
              <LayoutNodeView
                id={cid()}
                parentAxis={props.axis}
                parentPane={childPane}
                parentVisible={isVisible}
                isRoot={false}
              />
              <If when={Boolean(split())}>
                <SplitHandle
                  axis={props.axis}
                  targetId={() => split()?.targetId ?? cid()}
                  initialPx={() => split()?.px ?? 264}
                  direction={() => split()?.dir ?? 1}
                />
              </If>
            </>
          );
        }}
      </Each>
    </View>
  );

  if (isWorkspace) {
    const chrome = () => currentChrome();
    return (
      <View
        class="flex-1 flex-col min-w-0 min-h-0"
        style={{
          backgroundColor: resolveColor(nodeSig()?.background) ?? theme().background,
          display: nodeSig()?.hidden ? "none" : "flex",
        }}
      >
        <WorkspaceTitleBar
          chrome={chrome}
          inset={() => (chrome().sidebarHidden ? "both" : "right")}
        />
        {inner}
      </View>
    );
  }
  return inner;
}

function StackNodeView(props: {
  id: string;
  parentAxis: "row" | "column";
  parentPane: () => PaneFrame | undefined;
  parentVisible: () => boolean;
  isRoot: boolean;
}) {
  const colors = theme();
  const nodeSig = getNodeSignal(props.id);
  const mountedSig = getStackMountedSignal(props.id);
  const isSide = props.id === DEFAULT_SIDE_SLOT;
  const chrome = () => currentChrome();
  const isOverlay = () => isSide && chrome().sideOverlay && chrome().sideOpen;
  const isVisible = () => props.parentVisible() && !nodeSig()?.hidden;

  const boxStyle = () => {
    const n = nodeSig();
    if (!n || n.hidden) return { display: "none", pointerEvents: "none" };
    if (isOverlay()) {
      const vpW = windowSize().width || chrome().viewportWidth || 900;
      return {
        position: "absolute",
        top: 0,
        right: 0,
        bottom: 0,
        width: Math.min(chrome().sideWidth || 400, Math.max(300, vpW - 48)),
        zIndex: 45,
        display: "flex",
        backgroundColor: resolveColor(n.background) ?? colors.background,
        borderLeftWidth: 1,
        borderColor: colors.border,
      };
    }
    return layoutStyleFor(
      n,
      props.parentAxis,
      props.isRoot,
      isSide ? { borderLeftWidth: 1, borderColor: colors.border } : undefined,
    );
  };

  return (
    <>
      <If when={isOverlay()}>
        <View
          testID="ewe-side-overlay-backdrop"
          class="absolute inset-0"
          style={{ backgroundColor: "rgba(0,0,0,0.32)", zIndex: 40 }}
          onPress={() => {
            void workspace.closePanel({ slot: DEFAULT_SIDE_SLOT }).catch(() => {});
          }}
        />
      </If>
      <View
        testID={`ewe-stack:${props.id}`}
        class="flex-col min-w-0 min-h-0"
        style={boxStyle()}
      >
        <If when={isSide && chrome().sideOpen && !chrome().mergeSideTabsInHeader}>
          <PanelTabBar chrome={chrome} docked={true} />
        </If>
        <View class="flex-1 flex-col min-w-0 min-h-0 relative">
          <Each of={mountedSig()} key={(cid) => cid}>
            {(cid) => {
              const active = () => {
                const n = nodeSig();
                const activeId = n?.active ?? n?.children?.[0]?.id ?? "";
                return activeId === cid();
              };
              return (
                <View
                  testID={`ewe-stack-item:${cid()}`}
                  class="flex-col min-w-0 min-h-0"
                  style={
                    active()
                      ? { flex: 1, display: "flex" }
                      : { display: "none", pointerEvents: "none" }
                  }
                  accessibilityElementsHidden={!active()}
                  importantForAccessibility={active() ? "auto" : "no-hide-descendants"}
                >
                  <LayoutNodeView
                    id={cid()}
                    parentAxis="column"
                    parentPane={props.parentPane}
                    parentVisible={() => isVisible() && active()}
                    isRoot={false}
                  />
                </View>
              );
            }}
          </Each>
        </View>
      </View>
    </>
  );
}

function BlockNodeView(props: {
  id: string;
  parentAxis: "row" | "column";
  parentPane: () => PaneFrame | undefined;
  parentVisible: () => boolean;
  isRoot: boolean;
}) {
  const colors = theme();
  const nodeSig = getNodeSignal(props.id);
  const seenSig = getSeenVisibleSignal(props.id);
  const isVisible = () => props.parentVisible() && !nodeSig()?.hidden;

  const boxStyle = () => {
    const n = nodeSig();
    const extra: Record<string, any> = {};
    const pf = props.parentPane();
    if (pf) {
      const focused = focusedPaneSignal() === props.id;
      const borderSpec = focused ? pf.focus : pf.border;
      extra.borderWidth = borderSpec?.width ?? 1;
      extra.borderColor =
        resolveColor(borderSpec?.color) ?? (focused ? colors.accent : colors.border);
      if (pf.radius) {
        extra.borderRadius = pf.radius;
        extra.overflow = "hidden";
      }
    }
    return layoutStyleFor(n, props.parentAxis, props.isRoot, extra);
  };

  const focusPane = () => {
    if (focusedPaneSignal() !== props.id) {
      void call("v1.command.run", { name: "pane.focus", args: { id: props.id } }).catch(() => {});
    }
  };

  return (
    <View
      testID={`ewe-slot:${props.id}`}
      class="flex-col min-w-0 min-h-0"
      style={boxStyle()}
      accessibilityElementsHidden={!isVisible()}
      importantForAccessibility={isVisible() ? "auto" : "no-hide-descendants"}
      onFocusIn={focusPane}
    >
      <If when={props.id === "navigator" && hasWorkspaceSignal() && isVisible()}>
        <NavigatorTitleBar chrome={currentChrome} />
      </If>
      <If when={seenSig()}>
        <SlotContent
          copyKey={props.id}
          extKey={() => getExtKeySignal(props.id)()}
          visible={isVisible}
        />
      </If>
    </View>
  );
}

function LayoutNodeView(props: {
  id: string;
  parentAxis: "row" | "column";
  parentPane: () => PaneFrame | undefined;
  parentVisible: () => boolean;
  isRoot: boolean;
}) {
  const nodeType = getNodeTypeSignal(props.id);
  return (
    <>
      {() => {
        const t = nodeType();
        if (t === "row" || t === "column") {
          return (
            <ContainerNodeView
              id={props.id}
              axis={t}
              parentAxis={props.parentAxis}
              parentPane={props.parentPane}
              parentVisible={props.parentVisible}
              isRoot={props.isRoot}
            />
          );
        }
        if (t === "stack") {
          return (
            <StackNodeView
              id={props.id}
              parentAxis={props.parentAxis}
              parentPane={props.parentPane}
              parentVisible={props.parentVisible}
              isRoot={props.isRoot}
            />
          );
        }
        if (t === "block") {
          return (
            <BlockNodeView
              id={props.id}
              parentAxis={props.parentAxis}
              parentPane={props.parentPane}
              parentVisible={props.parentVisible}
              isRoot={props.isRoot}
            />
          );
        }
        return null;
      }}
    </>
  );
}

function FloatingBlockView(props: { id: string }) {
  const colors = theme();
  const flSig = getFloatingSignal(props.id);

  const posStyle = () => {
    const fl = flSig();
    const pos: Record<string, any> = {
      position: "absolute",
      width: 320,
      height: 420,
      borderRadius: 10,
      overflow: "hidden",
      backgroundColor: colors.popover,
      borderWidth: 1,
      borderColor: colors.border,
      zIndex: 30,
    };
    if (fl?.edge === "left") {
      pos.left = 12;
      pos.top = 12;
    } else if (fl?.edge === "right") {
      pos.right = 12;
      pos.top = 12;
    } else if (fl?.edge === "top") {
      pos.top = 12;
      pos.left = 12;
    } else {
      pos.bottom = 12;
      pos.right = 12;
    }
    return pos;
  };

  return (
    <View testID={`ewe-slot:${props.id}`} style={posStyle()}>
      <SlotContent
        copyKey={props.id}
        extKey={() => flSig()?.content?.extension ?? flSig()?.content?.mod ?? null}
        visible={() => true}
      />
    </View>
  );
}

function FrameModalOverlay() {
  const colors = theme();
  const close = () =>
    void call("v1.command.run", { name: "frame.close", args: {} }).catch(() => {});

  return (
    <If when={Boolean(activeFrameSignal())}>
      {() => {
        const s = activeFrameSignal();
        if (!s) return null;
        const vp = windowSize();
        const rawW = s === "devtools" ? 960 : s === "settings" ? 900 : 640;
        const rawH = s === "devtools" ? 660 : s === "settings" ? 640 : 480;
        const cardW = vp.width > 0 ? Math.min(rawW, Math.max(320, vp.width - 32)) : rawW;
        const cardH = vp.height > 0 ? Math.min(rawH, Math.max(280, vp.height - 32)) : rawH;
        const copyKey = `frame:${s}`;
        const extKey = s;
        return (
          <Overlay class="inset-0" style={{ top: 0, left: 0, right: 0, bottom: 0 }}>
            <View
              testID={`ewe-frame-backdrop:${s}`}
              class="flex-1 w-full h-full items-center justify-center"
              style={{ backgroundColor: "rgba(0,0,0,0.42)", zIndex: 60 }}
              onPress={close}
            >
              <View
                testID={`ewe-slot:${copyKey}`}
                class="flex-col overflow-hidden"
                style={{
                  width: cardW,
                  height: cardH,
                  borderRadius: 12,
                  backgroundColor: colors.popover,
                  borderWidth: 1,
                  borderColor: colors.border,
                }}
                onPress={() => {}}
              >
                <SlotContent
                  copyKey={copyKey}
                  extKey={() => extKey}
                  visible={() => true}
                />
              </View>
            </View>
          </Overlay>
        );
      }}
    </If>
  );
}

function bindGlobalKeys() {
  let unbinds: Array<() => void> = [];

  const clearBindings = () => {
    for (const off of unbinds) {
      try {
        off();
      } catch {}
    }
    unbinds = [];
  };

  effect(() => {
    clearBindings();
    const globalKeys = keysSignal().global ?? {};
    for (const [chord, target] of Object.entries(globalKeys)) {
      const name = Array.isArray(target) ? target[0] : target;
      const args = Array.isArray(target) ? (target[1] ?? {}) : {};
      if (typeof name !== "string" || !name) continue;
      try {
        const off = keymap.bind(
          chord,
          () => {
            if (name === "companion.toggle") {
              if (companionToggleHandler) {
                companionToggleHandler();
              } else {
                webCompanionCtrl?.toggleBubble();
              }
              return;
            }
            if (name === "companion.console.open") {
              if (companionConsoleHandler) {
                companionConsoleHandler();
              } else {
                webCompanionCtrl?.openConsole();
              }
              return;
            }
            void call("v1.command.run", { name, args }).catch(() => {});
          },
          { when: "always" },
        );
        if (typeof off === "function") unbinds.push(off);
      } catch {
        // Ignore reserved or unsupported chords on current OS.
      }
    }
    try {
      const offEsc = keymap.bind(
        "escape",
        () => {
          if (webCompanionCtrl?.closeTopLayer()) {
            return;
          }
          if (activeFrameSignal()) {
            void call("v1.command.run", { name: "frame.close", args: {} }).catch(() => {});
            return;
          }
          const ch = currentChrome();
          if (ch.expanded) {
            void workspace
              .expandPanel({ slot: DEFAULT_SIDE_SLOT, expanded: false })
              .catch(() => {});
          } else if (ch.sideOverlay && ch.sideOpen) {
            void workspace.closePanel({ slot: DEFAULT_SIDE_SLOT }).catch(() => {});
          }
        },
        { when: "always", passThrough: true },
      );
      if (typeof offEsc === "function") unbinds.push(offEsc);
    } catch {}
  });
}

let companionToggleHandler: (() => void) | undefined;
let companionConsoleHandler: ((conversationId?: string | null) => void) | undefined;

export async function enterStudioMode(conversationId?: string | null) {
  try {
    if (conversationId) {
      await agent.setActive({ conversationId, scope: "ewe" });
    }
    await workspace.setMode("ewe");
    await call("v1.command.run", {
      name: "stack.select",
      args: { stackId: "workspace-primary", blockId: "pane-chat" },
    });
  } catch {}
}

export interface StartOptions {
  nativeCompanion?: boolean;
  onCompanionToggle?: () => void;
  onCompanionConsole?: (conversationId?: string | null) => void;
  wrapMainWindow?: (children: () => any) => any;
  extraRootChildren?: () => any;
}

function WebCompanionLayer() {
  const colors = theme();
  const bridge = {
    getRecentErrors,
    getExtensionRevisions,
    onOpenConsole: (cid?: string | null) => {
      void enterStudioMode(cid);
    },
    __registerWebController: (ctrl: WebCompanionController) => {
      webCompanionCtrl = ctrl;
    },
  };
  const companionClient = {
    props: { mode: "web-floating", bridge },
    storage: {
      get: async () => null,
      set: async () => ({ ok: true }),
      remove: async () => ({ ok: true, removed: false }),
    },
  };

  return (
    <View
      testID="ewe-companion-layer"
      class="absolute inset-0"
      style={{ pointerEvents: "box-none", zIndex: 75 }}
    >
      {() => {
        void getRevSignal("ewe-companion")();
        const Companion = __component("ewe-companion");
        if (!Companion) return null;
        return (
          <ErrorBoundary
            fallback={(err) => (
              <View
                testID="pixel-ewe-error-fallback"
                class="absolute right-4 bottom-4 px-2.5 py-1.5 rounded-lg border"
                style={{
                  backgroundColor: colors.popover,
                  borderColor: colors.blocked,
                }}
              >
                <Text class="text-xs" style={{ color: colors.blocked }}>
                  {`pixelEwe 恢复中: ${String(err?.message || err)}`}
                </Text>
              </View>
            )}
          >
            <PanelContext.Provider value={companionClient}>
              <Companion />
            </PanelContext.Provider>
          </ErrorBoundary>
        );
      }}
    </View>
  );
}

export function start(
  openFolder?: () => Promise<string | null>,
  options: StartOptions = {},
) {
  pickFolder = openFolder;
  companionToggleHandler = options.onCompanionToggle;
  companionConsoleHandler = options.onCompanionConsole;
  applyLayoutDoc(host.params.__ewe_layout?.effective, host.params.__ewe_layout?.authored);
  applyShellState(host.params.__ewe_state);

  host.on("v1.tree.slots", (next: Record<string, SlotEntry>) => {
    if (!next || typeof next !== "object") return;
    latestSlots = next;
    for (const [copyKey, entry] of Object.entries(next)) {
      clients.get(copyKey)?.update(entry);
    }
  });
  host.on("v1.layout.changed", (payload: any) => {
    if (payload?.effective) applyLayoutDoc(payload.effective, payload.authored);
  });
  host.on("v1.state.changed", (payload: any) => {
    applyShellState(payload);
  });
  host.on("v1.keys.changed", (payload: any) => {
    if (payload && typeof payload === "object") keysSignal.set(payload);
  });

  bindGlobalKeys();

  const renderMainContent = () => {
    const colors = theme();
    const chrome = () => currentChrome();
    return (
      <View class="flex-1 flex-col relative" style={{ backgroundColor: colors.background }}>
        <If when={!rootIdSignal()}>
          <WorkspaceTitleBar chrome={chrome} inset={() => "both"} />
          <View class="flex-1 items-center justify-center">
            <Text style={{ color: colors.muted }}>正在加载布局…</Text>
          </View>
        </If>
        <If when={Boolean(rootIdSignal())}>
          <If when={!hasWorkspaceSignal()}>
            <WorkspaceTitleBar chrome={chrome} inset={() => "both"} />
          </If>
          <View class="flex-1 flex-col min-w-0 min-h-0">
            <LayoutNodeView
              id={rootIdSignal()}
              parentAxis="column"
              parentPane={() => undefined}
              parentVisible={() => true}
              isRoot={true}
            />
          </View>
        </If>
        <If when={floatingIdsSignal().length > 0}>
          <View class="absolute inset-0" style={{ pointerEvents: "box-none", zIndex: 30 }}>
            <Each of={floatingIdsSignal()} key={(fid) => fid}>
              {(fid) => <FloatingBlockView id={fid()} />}
            </Each>
          </View>
        </If>
        <FrameModalOverlay />
        <If when={!options.nativeCompanion}>
          <WebCompanionLayer />
        </If>
      </View>
    );
  };

  mount(() => {
    if (options.wrapMainWindow) {
      return (
        <>
          {options.wrapMainWindow(renderMainContent)}
          {options.extraRootChildren ? options.extraRootChildren() : null}
        </>
      );
    }
    return (
      <>
        {renderMainContent()}
        {options.extraRootChildren ? options.extraRootChildren() : null}
      </>
    );
  });
}
