import { split, Text } from "nsh";
import { Button as NshButton } from "nsh/base";
import { theme } from "../theme";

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

/**
 * 主题化按钮组件：基于 `nsh/base` 原生 `<Button />`，支持 `ghost` / `icon` / `raised` / `surface` / `accent` 变体，
 * 自动接入 `ewe` 语义主题色与悬停反馈，同时兼容 `children` 与 `label`。
 */
export function Button(props: ButtonProps) {
  const colors = theme();
  const [local, rest] = split(props, [
    "label",
    "children",
    "variant",
    "class",
    "className",
    "style",
    "hoverStyle",
  ]);

  const variant = () => local.variant ?? "surface";

  const defaultClass = () => {
    switch (variant()) {
      case "icon":
        return "w-7 h-7 rounded-md flex-row items-center justify-center";
      case "ghost":
        return "px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2";
      case "raised":
        return "px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5";
      case "accent":
        return "px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5";
      case "surface":
      default:
        return "px-2.5 py-1.5 rounded-md border flex-row items-center justify-center gap-1.5";
    }
  };

  const baseStyle = () => {
    switch (variant()) {
      case "icon":
      case "ghost":
        return {
          backgroundColor: "transparent",
          color: colors.muted,
        };
      case "raised":
        return {
          backgroundColor: colors.raised,
          borderColor: colors.border,
          color: colors.foreground,
        };
      case "accent":
        return {
          backgroundColor: colors.accent,
          color: colors.accent_foreground,
        };
      case "surface":
      default:
        return {
          backgroundColor: colors.surface,
          borderColor: colors.border,
          color: colors.foreground,
        };
    }
  };

  const defaultHoverStyle = () => {
    switch (variant()) {
      case "accent":
        return { opacity: 0.9 };
      default:
        return { backgroundColor: colors.hover };
    }
  };

  const labelColor = () => {
    if (local.style && typeof local.style.color === "string") {
      return local.style.color;
    }
    switch (variant()) {
      case "accent":
        return colors.accent_foreground;
      case "ghost":
      case "icon":
        return colors.muted;
      default:
        return colors.foreground;
    }
  };

  return (
    <NshButton
      {...rest}
      class={local.class ?? local.className ?? defaultClass()}
      style={{
        ...baseStyle(),
        ...local.style,
      }}
      hoverStyle={{
        ...defaultHoverStyle(),
        ...local.hoverStyle,
      }}
    >
      {local.children !== undefined ? (
        local.children
      ) : (
        <Text class="text-xs font-medium" style={{ color: labelColor() }}>
          {local.label ?? ""}
        </Text>
      )}
    </NshButton>
  );
}
