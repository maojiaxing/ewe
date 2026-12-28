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

/**
 * Typed client for ewe's workspace shell capabilities (`v1.workspace.*`).
 */
export const workspace: WorkspaceClient;

/**
 * Subscribe a Panel Mod to its `PanelSlot` dynamic payload, active conversation, and expanded state.
 */
export function useWorkspacePanel(
  slotId?: string,
  panelId?: string,
): () => WorkspacePanelContext;
