export type ButtonVariant = "ghost" | "surface" | "raised" | "accent" | "icon";

export interface ButtonProps {
  label?: string;
  children?: any;
  variant?: ButtonVariant;
  disabled?: boolean;
  selected?: boolean;
  busy?: boolean;
  class?: string;
  className?: string;
  style?: Record<string, any>;
  hoverStyle?: Record<string, any>;
  onPress?: () => void;
  [key: string]: any;
}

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

export interface InputProps {
  value?: string;
  defaultValue?: string;
  placeholder?: string;
  disabled?: boolean;
  multiline?: boolean;
  autoFocus?: boolean;
  class?: string;
  className?: string;
  style?: Record<string, any>;
  onChange?: (event: { value: string }) => void;
  onChangeText?: (text: string) => void;
  onSubmit?: (event?: { text: string }) => void;
  [key: string]: any;
}

export interface LinkProps {
  href?: string;
  title?: string;
  openWith?: "system" | "app";
  disabled?: boolean;
  current?: boolean;
  accessibilityLabel?: string;
  accessibilityHint?: string;
  class?: string;
  className?: string;
  style?: Record<string, any>;
  onOpen?: (event: any) => void;
  children?: any;
  [key: string]: any;
}

export type PopoverPlacement = "top" | "bottom" | "left" | "right";
export type PopoverAlign = "start" | "center" | "end";

export interface PopoverProps {
  open?: boolean;
  defaultOpen?: boolean;
  placement?: PopoverPlacement;
  align?: PopoverAlign;
  offset?: number;
  margin?: number;
  closeOnEscape?: boolean;
  closeOnPressOutside?: boolean;
  popupClass?: string;
  popupStyle?: Record<string, any>;
  trigger?: any;
  children?: any;
  onOpenChange?: (open: boolean, reason?: string) => void;
  onOpen?: () => void;
  onClose?: () => void;
  onCancel?: () => void;
  [key: string]: any;
}

export interface SelectItem {
  value: string;
  title: string;
  disabled?: boolean;
  group?: string;
}

export interface SelectProps {
  items: SelectItem[];
  value?: string | null;
  defaultValue?: string;
  placeholder?: string;
  searchable?: boolean;
  searchPlaceholder?: string;
  cleanable?: boolean;
  disabled?: boolean;
  trigger?: any;
  class?: string;
  className?: string;
  style?: Record<string, any>;
  onChange?: (value: string | null) => void;
  [key: string]: any;
}

export interface TextViewStyles {
  root?: Record<string, any>;
  paragraph?: Record<string, any>;
  heading1?: Record<string, any>;
  heading2?: Record<string, any>;
  heading3?: Record<string, any>;
  strong?: Record<string, any>;
  blockquote?: Record<string, any>;
  listMarker?: Record<string, any>;
  link?: Record<string, any>;
  code?: Record<string, any>;
  codeBlock?: Record<string, any>;
  codeBlockCode?: Record<string, any>;
  [key: string]: Record<string, any> | undefined;
}

export interface TextViewProps {
  markdown?: string;
  text?: string;
  selectable?: boolean;
  styles?: TextViewStyles;
  class?: string;
  className?: string;
  style?: Record<string, any>;
  [key: string]: any;
}

/** Themed button wrapping `nsh/base` `<Button />`. */
export function Button(props: ButtonProps): any;

/** Crisp vector SVG icon tinted with the active theme color. */
export function Icon(props: IconProps): any;

export type ViewTone = "transparent" | "background" | "surface";

export type ViewProps = import("nsh").ViewProps & { tone?: ViewTone };
export type ImageProps = import("nsh").ImageProps;

/** Themed native View / Image primitives. */
export function View(props: ViewProps): any;
export function Image(props: ImageProps): any;

/** Motion primitives re-exported from nsh for Mod animations. */
export { Animated, createMotion, Easing, effect } from "nsh";

/** Themed text input wrapping `nsh/base` `<Input />`. */
export function Input(props: InputProps): any;

/** Themed hyperlink wrapping `nsh/base` `<Link />`. */
export function Link(props: LinkProps): any;

/** Themed popover overlay wrapping `nsh/base` `<Popover />`. */
export function Popover(props: PopoverProps): any;

/** Themed dropdown select wrapping `nsh/base` `<Select />`. */
export function Select(props: SelectProps): any;

/** Themed markdown / rich text view wrapping `nsh/base` `<TextView />`. */
export function TextView(props: TextViewProps): any;

export interface TitleBarRegionProps {
  inset?: "both" | "left" | "right" | "none";
  class?: string;
  style?: Record<string, any>;
  testID?: string;
  children?: any;
}

/** Cross-platform 40px integrated title bar region respecting macOS traffic lights / Windows system controls. */
export function TitleBarRegion(props: TitleBarRegionProps): any;
