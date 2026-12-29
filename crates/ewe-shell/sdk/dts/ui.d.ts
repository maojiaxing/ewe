export type IconName =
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
  | "gitFork";

export interface IconProps {
  name: IconName;
  size?: number;
  color?: string;
  style?: Record<string, any>;
}

/** Crisp vector SVG icon tinted with the active theme color. */
export function Icon(props: IconProps): any;
