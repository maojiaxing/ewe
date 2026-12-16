import { split } from "nsh";
import { TextView as NshTextView } from "nsh/base";
import { theme } from "../theme";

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

/**
 * 主题化富文本 / Markdown 视图：基于 `nsh/base` 原生 `<TextView />`，
 * 自动注入 `ewe` 语义主题色，并允许通过 `styles` 按槽位覆盖。
 */
export function TextView(props: TextViewProps) {
  const colors = theme();
  const [local, rest] = split(props, ["styles"]);

  const mergedStyles = (): TextViewStyles => {
    const base: TextViewStyles = {
      root: { color: colors.foreground, fontSize: 14, lineHeight: 23 },
      paragraph: { color: colors.foreground },
      heading1: { color: colors.foreground, fontSize: 17, fontWeight: "600" },
      heading2: { color: colors.foreground, fontSize: 15.5, fontWeight: "600" },
      heading3: { color: colors.foreground, fontSize: 14.5, fontWeight: "600" },
      strong: { color: colors.foreground, fontWeight: "600" },
      blockquote: { borderColor: colors.input, color: colors.muted },
      listMarker: { color: colors.dim },
      link: { color: colors.accent },
      code: {
        backgroundColor: colors.raised,
        color: colors.foreground,
        borderRadius: 5,
        paddingHorizontal: 5,
        fontSize: 12.5,
      },
      codeBlock: {
        backgroundColor: colors.surface,
        borderColor: colors.border,
        borderWidth: 1,
        borderRadius: 10,
        padding: 12,
      },
      codeBlockCode: {
        color: colors.foreground,
        fontSize: 12.5,
        lineHeight: 20,
      },
    };
    const overrides = local.styles;
    if (!overrides) return base;
    const out: TextViewStyles = { ...base };
    for (const key of Object.keys(overrides)) {
      const ov = overrides[key];
      if (!ov) continue;
      out[key] = base[key] ? { ...base[key], ...ov } : ov;
    }
    return out;
  };

  return <NshTextView {...rest} styles={mergedStyles()} />;
}
