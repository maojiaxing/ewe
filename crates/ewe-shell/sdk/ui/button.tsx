import { split, Text } from "nsh";
import { Button as NshButton } from "nsh/base";
import { theme } from "../theme";

export interface ButtonProps {
  label?: string;
  children?: any;
  disabled?: boolean;
  selected?: boolean;
  busy?: boolean;
  class?: string;
  className?: string;
  style?: Record<string, any>;
  onPress?: () => void;
  [key: string]: any;
}

/**
 * 主题化按钮组件：基于 `nsh/base` 原生 `<Button />`，自动注入 `ewe` 语义表面色与文字色，
 * 同时兼容 `children` 与 `label` 属性。
 */
export function Button(props: ButtonProps) {
  const colors = theme();
  const [local, rest] = split(props, ["label", "children", "class", "className", "style"]);

  return (
    <NshButton
      {...rest}
      class={
        local.class ??
        local.className ??
        "px-2.5 py-1.5 rounded-md border flex-row items-center justify-center"
      }
      style={{
        backgroundColor: colors.surface,
        borderColor: colors.border,
        color: colors.foreground,
        ...local.style,
      }}
    >
      {local.children !== undefined ? (
        local.children
      ) : (
        <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
          {local.label ?? ""}
        </Text>
      )}
    </NshButton>
  );
}
