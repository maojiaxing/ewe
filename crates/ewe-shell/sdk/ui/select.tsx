import { split } from "nsh";
import { Select as NshSelect } from "nsh/base";
import { theme } from "../theme";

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

/**
 * 主题化下拉选择框：基于 `nsh/base` 原生 `<Select />`，自动应用 `ewe` 表面色与边框色。
 */
export function Select(props: SelectProps) {
  const colors = theme();
  const [local, rest] = split(props, ["className", "style"]);

  return (
    <NshSelect
      {...rest}
      className={local.className ?? "rounded-md border text-sm"}
      style={{
        backgroundColor: () => colors.surface,
        color: () => colors.foreground,
        borderColor: () => colors.border,
        ...local.style,
      }}
    />
  );
}
