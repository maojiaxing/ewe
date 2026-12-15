// NSH Tailwind 工具类子集解析 + 跨端 style 对象转换器

const UNITLESS_STYLES = new Set([
  "flex",
  "flexGrow",
  "flexShrink",
  "opacity",
  "zIndex",
  "fontWeight",
  "order",
]);

const TEXT_SIZES = {
  xs: { fontSize: "12px", lineHeight: "16px" },
  sm: { fontSize: "13.5px", lineHeight: "20px" },
  base: { fontSize: "15px", lineHeight: "22px" },
  lg: { fontSize: "17px", lineHeight: "24px" },
  xl: { fontSize: "20px", lineHeight: "28px" },
  "2xl": { fontSize: "24px", lineHeight: "32px" },
  "3xl": { fontSize: "28px", lineHeight: "36px" },
};

const RADII = {
  none: "0px",
  sm: "4px",
  DEFAULT: "6px",
  md: "7px",
  lg: "10px",
  xl: "12px",
  "2xl": "16px",
  "3xl": "24px",
  full: "9999px",
};

const FONT_WEIGHTS = {
  thin: "100",
  extralight: "200",
  light: "300",
  normal: "400",
  medium: "500",
  semibold: "600",
  bold: "700",
  extrabold: "800",
};

function parseSpace(token) {
  if (token === "px") return "1px";
  if (token === "auto") return "auto";
  if (token === "full") return "100%";
  if (token.startsWith("[") && token.endsWith("]")) {
    return token.slice(1, -1);
  }
  const n = Number(token);
  if (!Number.isNaN(n)) {
    return `${n * 4}px`;
  }
  return null;
}

const classCache = new Map();

export function resolveClassStyle(classStr) {
  if (!classStr || typeof classStr !== "string") return {};
  const cached = classCache.get(classStr);
  if (cached) return cached;

  const out = {};
  const tokens = classStr.trim().split(/\s+/);
  for (const raw of tokens) {
    if (!raw) continue;
    // 忽略平台前缀（保留 web: 前缀）
    let tok = raw;
    if (tok.includes(":")) {
      const idx = tok.lastIndexOf(":");
      const prefix = tok.slice(0, idx);
      if (prefix !== "web") continue;
      tok = tok.slice(idx + 1);
    }

    // Flex / Layout
    if (tok === "flex") {
      out.display = "flex";
    } else if (tok === "hidden") {
      out.display = "none";
    } else if (tok === "block") {
      out.display = "block";
    } else if (tok === "inline") {
      out.display = "inline";
    } else if (tok === "flex-row") {
      out.display = "flex";
      out.flexDirection = "row";
    } else if (tok === "flex-col") {
      out.display = "flex";
      out.flexDirection = "column";
    } else if (tok === "flex-row-reverse") {
      out.display = "flex";
      out.flexDirection = "row-reverse";
    } else if (tok === "flex-col-reverse") {
      out.display = "flex";
      out.flexDirection = "column-reverse";
    } else if (tok === "flex-1") {
      out.flex = "1 1 0%";
      out.minWidth = "0px";
      out.minHeight = "0px";
    } else if (tok === "flex-auto") {
      out.flex = "1 1 auto";
    } else if (tok === "flex-none") {
      out.flex = "none";
    } else if (tok === "flex-wrap") {
      out.flexWrap = "wrap";
    } else if (tok === "flex-nowrap") {
      out.flexWrap = "nowrap";
    } else if (tok === "grow" || tok === "flex-grow") {
      out.flexGrow = "1";
    } else if (tok === "grow-0") {
      out.flexGrow = "0";
    } else if (tok === "shrink" || tok === "flex-shrink") {
      out.flexShrink = "1";
    } else if (tok === "shrink-0" || tok === "flex-shrink-0") {
      out.flexShrink = "0";
    } else if (tok === "items-start") {
      out.alignItems = "flex-start";
    } else if (tok === "items-center") {
      out.alignItems = "center";
    } else if (tok === "items-end") {
      out.alignItems = "flex-end";
    } else if (tok === "items-stretch") {
      out.alignItems = "stretch";
    } else if (tok === "items-baseline") {
      out.alignItems = "baseline";
    } else if (tok === "justify-start") {
      out.justifyContent = "flex-start";
    } else if (tok === "justify-center") {
      out.justifyContent = "center";
    } else if (tok === "justify-end") {
      out.justifyContent = "flex-end";
    } else if (tok === "justify-between") {
      out.justifyContent = "space-between";
    } else if (tok === "justify-around") {
      out.justifyContent = "space-around";
    } else if (tok === "self-start") {
      out.alignSelf = "flex-start";
    } else if (tok === "self-center") {
      out.alignSelf = "center";
    } else if (tok === "self-end") {
      out.alignSelf = "flex-end";
    } else if (tok === "self-stretch") {
      out.alignSelf = "stretch";
    } else if (tok === "relative") {
      out.position = "relative";
    } else if (tok === "absolute") {
      out.position = "absolute";
    } else if (tok === "inset-0") {
      out.top = "0px";
      out.right = "0px";
      out.bottom = "0px";
      out.left = "0px";
    } else if (tok === "overflow-hidden") {
      out.overflow = "hidden";
    } else if (tok === "overflow-auto") {
      out.overflow = "auto";
    } else if (tok === "overflow-scroll") {
      out.overflow = "scroll";
    } else if (tok === "overflow-visible") {
      out.overflow = "visible";
    } else if (tok === "truncate") {
      out.overflow = "hidden";
      out.textOverflow = "ellipsis";
      out.whiteSpace = "nowrap";
    } else if (tok === "whitespace-nowrap") {
      out.whiteSpace = "nowrap";
    } else if (tok === "whitespace-pre-wrap") {
      out.whiteSpace = "pre-wrap";
    } else if (tok === "select-none") {
      out.userSelect = "none";
    } else if (tok === "select-text") {
      out.userSelect = "text";
    } else if (tok === "font-mono") {
      out.fontFamily = "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace";
    } else if (tok === "font-sans") {
      out.fontFamily = "system-ui, -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif";
    } else if (tok === "font-serif") {
      out.fontFamily = "Georgia, Cambria, 'Times New Roman', serif";
    } else if (tok === "italic") {
      out.fontStyle = "italic";
    } else if (tok === "underline") {
      out.textDecoration = "underline";
    } else if (tok === "text-left") {
      out.textAlign = "left";
    } else if (tok === "text-center") {
      out.textAlign = "center";
    } else if (tok === "text-right") {
      out.textAlign = "right";
    } else if (tok === "border") {
      out.borderStyle = "solid";
      out.borderWidth = "1px";
    } else if (tok === "border-0") {
      out.borderWidth = "0px";
    } else if (tok === "border-t") {
      out.borderTopStyle = "solid";
      out.borderTopWidth = "1px";
    } else if (tok === "border-r") {
      out.borderRightStyle = "solid";
      out.borderRightWidth = "1px";
    } else if (tok === "border-b") {
      out.borderBottomStyle = "solid";
      out.borderBottomWidth = "1px";
    } else if (tok === "border-l") {
      out.borderLeftStyle = "solid";
      out.borderLeftWidth = "1px";
    } else if (tok === "rounded") {
      out.borderRadius = RADII.DEFAULT;
    } else if (tok.startsWith("rounded-")) {
      const r = RADII[tok.slice(8)];
      if (r) out.borderRadius = r;
    } else if (tok.startsWith("text-")) {
      const sz = TEXT_SIZES[tok.slice(5)];
      if (sz) {
        out.fontSize = sz.fontSize;
        out.lineHeight = sz.lineHeight;
      }
    } else if (tok.startsWith("font-")) {
      const fw = FONT_WEIGHTS[tok.slice(5)];
      if (fw) out.fontWeight = fw;
    } else if (tok.startsWith("gap-")) {
      const v = parseSpace(tok.slice(4));
      if (v) out.gap = v;
    } else if (tok.startsWith("p-")) {
      const v = parseSpace(tok.slice(2));
      if (v) out.padding = v;
    } else if (tok.startsWith("px-")) {
      const v = parseSpace(tok.slice(3));
      if (v) {
        out.paddingLeft = v;
        out.paddingRight = v;
      }
    } else if (tok.startsWith("py-")) {
      const v = parseSpace(tok.slice(3));
      if (v) {
        out.paddingTop = v;
        out.paddingBottom = v;
      }
    } else if (tok.startsWith("pt-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.paddingTop = v;
    } else if (tok.startsWith("pr-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.paddingRight = v;
    } else if (tok.startsWith("pb-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.paddingBottom = v;
    } else if (tok.startsWith("pl-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.paddingLeft = v;
    } else if (tok.startsWith("m-")) {
      const v = parseSpace(tok.slice(2));
      if (v) out.margin = v;
    } else if (tok.startsWith("mx-")) {
      const v = parseSpace(tok.slice(3));
      if (v) {
        out.marginLeft = v;
        out.marginRight = v;
      }
    } else if (tok.startsWith("my-")) {
      const v = parseSpace(tok.slice(3));
      if (v) {
        out.marginTop = v;
        out.marginBottom = v;
      }
    } else if (tok.startsWith("mt-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.marginTop = v;
    } else if (tok.startsWith("mr-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.marginRight = v;
    } else if (tok.startsWith("mb-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.marginBottom = v;
    } else if (tok.startsWith("ml-")) {
      const v = parseSpace(tok.slice(3));
      if (v) out.marginLeft = v;
    } else if (tok.startsWith("w-")) {
      const v = parseSpace(tok.slice(2));
      if (v) out.width = v;
    } else if (tok.startsWith("h-")) {
      const v = parseSpace(tok.slice(2));
      if (v) out.height = v;
    } else if (tok.startsWith("min-w-")) {
      const v = parseSpace(tok.slice(6));
      if (v) out.minWidth = v;
    } else if (tok.startsWith("max-w-")) {
      const v = parseSpace(tok.slice(6));
      if (v) out.maxWidth = v;
    } else if (tok.startsWith("min-h-")) {
      const v = parseSpace(tok.slice(6));
      if (v) out.minHeight = v;
    } else if (tok.startsWith("max-h-")) {
      const v = parseSpace(tok.slice(6));
      if (v) out.maxHeight = v;
    } else if (tok.startsWith("opacity-")) {
      const n = Number(tok.slice(8));
      if (!Number.isNaN(n)) out.opacity = String(n / 100);
    } else if (tok.startsWith("z-")) {
      const n = Number(tok.slice(2));
      if (!Number.isNaN(n)) out.zIndex = String(n);
    } else if (tok.startsWith("leading-")) {
      const v = parseSpace(tok.slice(8));
      if (v) out.lineHeight = v;
    }
  }

  if (classCache.size > 1024) classCache.clear();
  classCache.set(classStr, out);
  return out;
}

export function normalizeStyleValue(key, val) {
  if (val === undefined || val === null) return "";
  if (typeof val === "number") {
    if (UNITLESS_STYLES.has(key)) return String(val);
    if (key === "lineHeight") {
      // NSH 样式里 lineHeight 常用像素值（如 18 / 23），<= 4 视为倍数
      return val <= 4 ? String(val) : `${val}px`;
    }
    return `${val}px`;
  }
  return String(val);
}

/**
 * 展开 NSH / RN 风格的简写样式属性（paddingHorizontal / marginVertical 等）
 */
export function expandNshStyle(styleObj) {
  if (!styleObj || typeof styleObj !== "object") return {};
  const out = {};
  for (const [k, v] of Object.entries(styleObj)) {
    if (v === undefined || v === null) continue;
    if (k === "paddingHorizontal") {
      const s = normalizeStyleValue("paddingLeft", v);
      out.paddingLeft = s;
      out.paddingRight = s;
    } else if (k === "paddingVertical") {
      const s = normalizeStyleValue("paddingTop", v);
      out.paddingTop = s;
      out.paddingBottom = s;
    } else if (k === "marginHorizontal") {
      const s = normalizeStyleValue("marginLeft", v);
      out.marginLeft = s;
      out.marginRight = s;
    } else if (k === "marginVertical") {
      const s = normalizeStyleValue("marginTop", v);
      out.marginTop = s;
      out.marginBottom = s;
    } else if (k === "borderWidth") {
      const s = normalizeStyleValue("borderWidth", v);
      out.borderWidth = s;
      if (v !== 0 && v !== "0" && v !== "0px" && !out.borderStyle) {
        out.borderStyle = "solid";
      }
    } else {
      out[k] = normalizeStyleValue(k, v);
    }
  }
  return out;
}
