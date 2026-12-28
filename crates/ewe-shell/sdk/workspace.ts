import { host, signal } from "nsh";

export type WorkspaceMode = "chat" | "code" | "ewe";

export interface PanelMetadata {
  id: string;
  title: string;
  icon?: string | null;
  shortcut?: string | null;
  expandable: boolean;
}

export interface WorkspacePanelsSnapshot {
  slot: string;
  conversationId?: string | null;
  panels: PanelMetadata[];
  openTabs: string[];
  activePanelId?: string | null;
  open: boolean;
  expanded: boolean;
  canExpand: boolean;
  payload?: any;
}

export interface TopChromeViewModel {
  sidebarWidth: number;
  sideWidth: number;
  detailsWidth: number;
  viewportWidth: number;
  chromeInsetLeft: number;
  chromeInsetRight: number;
  mergeSideTabsInHeader: boolean;
  sidebarHidden: boolean;
  detailsOpen: boolean;
  sideOpen: boolean;
  sideOverlay: boolean;
  expanded: boolean;
  canExpand: boolean;
  navDot: "none" | "working" | "waiting" | string;
  mode: WorkspaceMode;
  previousMode?: "chat" | "code";
  activeSurface: string;
  activeTitle: string;
  activeConversationId?: string | null;
  canGoBack: boolean;
  canGoForward: boolean;
  panels: PanelMetadata[];
  openTabs: string[];
  activePanelId?: string | null;
  isDark: boolean;
  themeName: string;
}

export interface WorkspacePanelOpenParams {
  slot?: string;
  panelId?: string;
  payload?: any;
  expanded?: boolean;
}

export interface WorkspacePanelCloseParams {
  slot?: string;
  panelId?: string;
}

export interface WorkspacePanelExpandParams {
  slot?: string;
  expanded: boolean;
}

export interface WorkspacePanelContext {
  slot: string;
  conversationId: string | null;
  active: boolean;
  open: boolean;
  expanded: boolean;
  payload: any;
  panels: PanelMetadata[];
}

export interface WorkspaceClient {
  mode(): WorkspaceMode;
  panels(): WorkspacePanelsSnapshot;
  chrome(): TopChromeViewModel | null;

  onModeChange(listener: (mode: WorkspaceMode) => void): () => void;
  onPanelsChange(listener: (snap: WorkspacePanelsSnapshot) => void): () => void;

  setMode(mode: WorkspaceMode): Promise<{ mode: WorkspaceMode }>;
  setDetails(open: boolean): Promise<{ open: boolean; chrome?: TopChromeViewModel }>;
  toggleDetails(): Promise<{ open: boolean; chrome?: TopChromeViewModel }>;
  listPanels(slot?: string): Promise<WorkspacePanelsSnapshot>;
  openPanel(params?: WorkspacePanelOpenParams): Promise<WorkspacePanelsSnapshot>;
  closePanel(params?: WorkspacePanelCloseParams): Promise<WorkspacePanelsSnapshot>;
  expandPanel(params: WorkspacePanelExpandParams): Promise<WorkspacePanelsSnapshot>;
  goHistory(delta: -1 | 1): Promise<{ entry?: any; chrome?: TopChromeViewModel }>;
}

const modeSignal = signal<WorkspaceMode>("chat");
const panelsSignal = signal<WorkspacePanelsSnapshot>({
  slot: "workspace-side",
  conversationId: null,
  panels: [],
  openTabs: [],
  activePanelId: null,
  open: false,
  expanded: false,
  canExpand: false,
  payload: null,
});
const chromeSignal = signal<TopChromeViewModel | null>(null);

const modeListeners = new Set<(mode: WorkspaceMode) => void>();
const panelsListeners = new Set<(snap: WorkspacePanelsSnapshot) => void>();

let subscribed = false;
let fetchedMode = false;
let fetchedPanels = false;

function applyMode(raw: any): WorkspaceMode {
  const val = typeof raw === "string" ? raw : raw?.mode;
  const m: WorkspaceMode =
    val === "code" ? "code" : val === "ewe" || val === "studio" ? "ewe" : "chat";
  modeSignal.set(m);
  fetchedMode = true;
  for (const l of modeListeners) l(m);
  return m;
}

function applyPanels(raw: any): WorkspacePanelsSnapshot | null {
  if (!raw || typeof raw !== "object") return null;
  const snap: WorkspacePanelsSnapshot = {
    slot: typeof raw.slot === "string" ? raw.slot : "workspace-side",
    conversationId: typeof raw.conversationId === "string" ? raw.conversationId : null,
    panels: Array.isArray(raw.panels) ? raw.panels : [],
    openTabs: Array.isArray(raw.openTabs) ? raw.openTabs : [],
    activePanelId: typeof raw.activePanelId === "string" ? raw.activePanelId : null,
    open: Boolean(raw.open),
    expanded: Boolean(raw.expanded),
    canExpand: Boolean(raw.canExpand),
    payload: raw.payload ?? null,
  };
  panelsSignal.set(snap);
  fetchedPanels = true;
  for (const l of panelsListeners) l(snap);
  return snap;
}

function ensureSubscribed(): void {
  if (subscribed) return;
  subscribed = true;
  queueMicrotask(() => {
    host.on("v1.workspace.mode.changed", (payload: any) => {
      applyMode(payload);
    });
    host.on("v1.workspace.panels.changed", (payload: any) => {
      applyPanels(payload);
    });
    host.on("v1.window.chrome.changed", (payload: any) => {
      if (payload && typeof payload === "object") {
        chromeSignal.set(payload as TopChromeViewModel);
        if (payload.mode === "chat" || payload.mode === "code" || payload.mode === "ewe") {
          modeSignal.set(payload.mode);
          fetchedMode = true;
        }
      }
    });
  });
}

function ensureModeFetched(): void {
  ensureSubscribed();
  if (fetchedMode) return;
  fetchedMode = true;
  host
    .call<any>("v1.workspace.mode.get", {})
    .then((res) => applyMode(res))
    .catch(() => {
      fetchedMode = false;
    });
}

function ensurePanelsFetched(): void {
  ensureSubscribed();
  if (fetchedPanels) return;
  fetchedPanels = true;
  host
    .call<any>("v1.workspace.panels.list", { slot: "workspace-side" })
    .then((res) => applyPanels(res))
    .catch(() => {
      fetchedPanels = false;
    });
}

export const workspace: WorkspaceClient = {
  mode(): WorkspaceMode {
    ensureModeFetched();
    return modeSignal();
  },

  panels(): WorkspacePanelsSnapshot {
    ensurePanelsFetched();
    return panelsSignal();
  },

  chrome(): TopChromeViewModel | null {
    ensureSubscribed();
    return chromeSignal();
  },

  onModeChange(listener: (mode: WorkspaceMode) => void): () => void {
    ensureSubscribed();
    modeListeners.add(listener);
    return () => modeListeners.delete(listener);
  },

  onPanelsChange(listener: (snap: WorkspacePanelsSnapshot) => void): () => void {
    ensureSubscribed();
    panelsListeners.add(listener);
    return () => panelsListeners.delete(listener);
  },

  async setMode(mode: WorkspaceMode): Promise<{ mode: WorkspaceMode }> {
    const res = await host.call<{ mode: WorkspaceMode }>("v1.workspace.mode.set", { mode });
    applyMode(res);
    return res;
  },

  setDetails(open: boolean): Promise<{ open: boolean; chrome?: TopChromeViewModel }> {
    return host.call("v1.workspace.details.set", { open });
  },

  toggleDetails(): Promise<{ open: boolean; chrome?: TopChromeViewModel }> {
    return host.call("v1.workspace.details.toggle", {});
  },

  async listPanels(slot = "workspace-side"): Promise<WorkspacePanelsSnapshot> {
    const res = await host.call<WorkspacePanelsSnapshot>("v1.workspace.panels.list", { slot });
    return applyPanels(res) ?? res;
  },

  async openPanel(params: WorkspacePanelOpenParams = {}): Promise<WorkspacePanelsSnapshot> {
    const res = await host.call<WorkspacePanelsSnapshot>("v1.workspace.panel.open", {
      slot: "workspace-side",
      ...params,
    });
    return applyPanels(res) ?? res;
  },

  async closePanel(params: WorkspacePanelCloseParams = {}): Promise<WorkspacePanelsSnapshot> {
    const res = await host.call<WorkspacePanelsSnapshot>("v1.workspace.panel.close", {
      slot: "workspace-side",
      ...params,
    });
    return applyPanels(res) ?? res;
  },

  async expandPanel(params: WorkspacePanelExpandParams): Promise<WorkspacePanelsSnapshot> {
    const res = await host.call<WorkspacePanelsSnapshot>("v1.workspace.panel.expand", {
      slot: "workspace-side",
      ...params,
    });
    return applyPanels(res) ?? res;
  },

  goHistory(delta: -1 | 1): Promise<{ entry?: any; chrome?: TopChromeViewModel }> {
    return host.call("v1.workspace.history.go", { delta });
  },
};

/**
 * Panel Mod 专用订阅 Hook：按 `(slotId, panelId)` 响应当前激活 Thread、动态 `payload` 与铺满态 `expanded`。
 */
export function useWorkspacePanel(
  slotId = "workspace-side",
  panelId?: string,
): () => WorkspacePanelContext {
  ensurePanelsFetched();
  return () => {
    const snap = panelsSignal();
    const isTargetSlot = !slotId || snap.slot === slotId;
    const active = isTargetSlot && (!panelId || snap.activePanelId === panelId);
    return {
      slot: snap.slot,
      conversationId: snap.conversationId ?? null,
      active,
      open: isTargetSlot && snap.open,
      expanded: active && snap.expanded,
      payload: active ? snap.payload ?? null : null,
      panels: snap.panels,
    };
  };
}
