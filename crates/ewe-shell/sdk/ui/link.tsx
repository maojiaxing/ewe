import { split } from "nsh";
import { Link as NshLink } from "nsh/base";
import { theme } from "../theme";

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

/**
 * 主题化链接组件：基于 `nsh/base` 原生 `<Link />`，自动应用 `theme().accent`。
 */
export function Link(props: LinkProps) {
  const colors = theme();
  const [local, rest] = split(props, ["className", "style"]);

  return (
    <NshLink
      {...rest}
      className={local.className ?? "text-sm"}
      style={{
        color: () => colors.accent,
        ...local.style,
      }}
    />
  );
}
