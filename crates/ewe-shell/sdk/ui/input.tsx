import { Input as NshInput, split } from "nsh";
import { theme } from "../theme";

export interface InputProps {
  value?: string | (() => string);
  defaultValue?: string;
  placeholder?: string;
  disabled?: boolean | (() => boolean);
  multiline?: boolean;
  className?: string;
  style?: Record<string, any>;
  onChangeText?: (text: string) => void;
  onSubmit?: () => void;
  [key: string]: any;
}

/**
 * 主题化文本输入框：基于 `nsh` 原生 `<Input />`，自动接入 `ewe` 语义主题色。
 */
export function Input(props: InputProps) {
  const colors = theme();
  const [local, rest] = split(props, ["className", "style"]);

  return (
    <NshInput
      {...rest}
      className={local.className ?? "px-2.5 py-1.5 rounded-md border text-sm"}
      style={{
        backgroundColor: () => colors.input,
        color: () => colors.foreground,
        borderColor: () => colors.border,
        ...local.style,
      }}
    />
  );
}
