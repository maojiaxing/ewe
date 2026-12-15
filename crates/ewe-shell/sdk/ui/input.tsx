import { split } from "nsh";
import { Input as NshInput } from "nsh/base";
import { theme } from "../theme";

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

/**
 * 主题化文本输入框：基于 `nsh/base` 原生 `<Input />`，自动接入 `ewe` 语义主题色。
 */
export function Input(props: InputProps) {
  const colors = theme();
  const [local, rest] = split(props, ["class", "className", "style", "onChange", "onChangeText"]);

  const handleChange =
    local.onChange || local.onChangeText
      ? (event: any) => {
          const text = typeof event === "string" ? event : (event?.value ?? event?.text ?? "");
          local.onChangeText?.(text);
          local.onChange?.(event);
        }
      : undefined;

  return (
    <NshInput
      {...rest}
      onChange={handleChange}
      class={local.class ?? local.className ?? "px-2.5 py-1.5 rounded-md border text-sm"}
      style={{
        backgroundColor: colors.input,
        color: colors.foreground,
        borderColor: colors.border,
        placeholderColor: colors.dim,
        ...local.style,
      }}
    />
  );
}
