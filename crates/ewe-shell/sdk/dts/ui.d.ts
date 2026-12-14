export interface InputProps {
  value?: string | (() => string);
  defaultValue?: string;
  placeholder?: string;
  disabled?: boolean | (() => boolean);
  multiline?: boolean;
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
  disabled?: boolean | (() => boolean);
  current?: boolean | (() => boolean);
  accessibilityLabel?: string;
  accessibilityHint?: string;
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
  items: SelectItem[] | (() => SelectItem[]);
  value?: string | null | (() => string | null);
  defaultValue?: string;
  placeholder?: string;
  searchable?: boolean;
  searchPlaceholder?: string;
  cleanable?: boolean;
  disabled?: boolean | (() => boolean);
  className?: string;
  style?: Record<string, any>;
  onChange?: (value: string | null) => void;
  [key: string]: any;
}

/** Themed text input wrapping `nsh/base` `<Input />`. */
export function Input(props: InputProps): any;

/** Themed hyperlink wrapping `nsh/base` `<Link />`. */
export function Link(props: LinkProps): any;

/** Themed dropdown select wrapping `nsh/base` `<Select />`. */
export function Select(props: SelectProps): any;
