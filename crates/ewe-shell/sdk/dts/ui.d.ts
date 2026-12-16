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
  | "spark";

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

/** Themed button wrapping `nsh/base` `<Button />`. */
export function Button(props: ButtonProps): any;

/** Crisp vector SVG icon tinted with the active theme color. */
export function Icon(props: IconProps): any;

/** Themed text input wrapping `nsh/base` `<Input />`. */
export function Input(props: InputProps): any;

/** Themed hyperlink wrapping `nsh/base` `<Link />`. */
export function Link(props: LinkProps): any;

/** Themed dropdown select wrapping `nsh/base` `<Select />`. */
export function Select(props: SelectProps): any;
