export type UiIconName =
  | "menu"
  | "sidebar"
  | "panelRight"
  | "list"
  | "back"
  | "forward"
  | "chatMode"
  | "codeMode"
  | "plus"
  | "search"
  | "projects"
  | "artifacts"
  | "scheduled"
  | "plugins"
  | "chevronDown"
  | "chevronRight"
  | "arrowUp"
  | "arrowDown"
  | "stop"
  | "close"
  | "dots"
  | "monitor"
  | "folder"
  | "gitBranch"
  | "fileText"
  | "sun"
  | "moon"
  | "pencil"
  | "trash"
  | "check"
  | "info"
  | "alertTriangle"
  | "alertCircle"
  | "spark"
  | "brain"
  | "activity"
  | "squarePen"
  | "layers"
  | "checkCircle"
  | "xCircle"
  | "pause"
  | "cloud"
  | "externalLink"
  | "sliders"
  | "cpu"
  | "terminal"
  | "maximize"
  | "minimize"
  | "inbox"
  | "chevronLeft"
  | "gitFork"
  | "settings";

// __GENERATED_EXTENSION_ICON_NAME__

export type IconName = UiIconName | ExtensionIconName;

export interface IconProps {
  name: IconName;
  size?: number;
  color?: string;
  style?: Record<string, any>;
}

/** Returns whether `name` is a built-in UI or extension icon. */
export function hasIcon(name: string): name is IconName;

/** Crisp vector SVG icon; monochrome icons tint with the active theme color while brand icons preserve their colors unless `color` is passed. */
export function Icon(props: IconProps): any;
