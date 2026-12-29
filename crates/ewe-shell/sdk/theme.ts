import { host, signal } from "nsh";

export interface ThemeColors {
  background: string;
  canvas: string;
  chrome: string;
  surface: string;
  popover: string;
  raised: string;
  hover: string;
  selected: string;
  border: string;
  input: string;
  foreground: string;
  muted: string;
  dim: string;
  accent: string;
  accent_foreground: string;
  solid: string;
  solid_foreground: string;
  selection: string;
  working: string;
  blocked: string;
  done: string;
  idle: string;
  unknown: string;
  ansi0: string;
  ansi1: string;
  ansi2: string;
  ansi3: string;
  ansi4: string;
  ansi5: string;
  ansi6: string;
  ansi7: string;
  ansi8: string;
  ansi9: string;
  ansi10: string;
  ansi11: string;
  ansi12: string;
  ansi13: string;
  ansi14: string;
  ansi15: string;
  [key: string]: string;
}

export interface ThemeMeta {
  name: string;
  is_dark: boolean;
  source: string;
}

function normalizeThemeColors(raw: any): ThemeColors {
  const source = raw?.tokens ?? raw ?? {};
  const flat: Record<string, string> = {};
  for (const [key, value] of Object.entries(source)) {
    if (typeof value === "string") {
      flat[key] = value;
    }
  }
  if (Array.isArray(source.ansi)) {
    source.ansi.forEach((hex: unknown, idx: number) => {
      if (typeof hex === "string") {
        flat[`ansi${idx}`] = hex;
      }
    });
  }
  return flat as ThemeColors;
}

function normalizeThemeMeta(raw: any): ThemeMeta {
  return {
    name: typeof raw?.name === "string" ? raw.name : "light",
    is_dark: Boolean(raw?.is_dark),
    source: typeof raw?.source === "string" ? raw.source : "default",
  };
}

const launchParams = (host.params ?? {}) as Record<string, unknown>;
const initialColors = normalizeThemeColors(launchParams.__ewe_theme);
const initialMeta = normalizeThemeMeta(launchParams.__ewe_theme_meta);

const colorsSignal = signal<ThemeColors>(initialColors);
const metaSignal = signal<ThemeMeta>(initialMeta);

let subscribed = false;

function ensureSubscribed(): void {
  if (subscribed) return;
  subscribed = true;

  queueMicrotask(() => {
    host.on("v1.theme.changed", (payload: any) => {
      if (!payload) return;
      colorsSignal.set(normalizeThemeColors(payload));
      metaSignal.set(normalizeThemeMeta(payload));
    });
  });

  // 若宿主未通过启动参数预注入首帧主题，则兜底拉取一次当前主题
  if (Object.keys(colorsSignal()).length === 0) {
    host
      .call("v1.theme.get", {})
      .then((payload: any) => {
        if (!payload) return;
        colorsSignal.set(normalizeThemeColors(payload));
        metaSignal.set(normalizeThemeMeta(payload));
      })
      .catch(() => {});
  }
}

const reactiveColors = new Proxy({} as ThemeColors, {
  get(_target, prop) {
    if (typeof prop !== "string") return undefined;
    return colorsSignal()[prop];
  },
  ownKeys() {
    return Reflect.ownKeys(colorsSignal());
  },
  getOwnPropertyDescriptor(_target, prop) {
    if (typeof prop !== "string") return undefined;
    const value = colorsSignal()[prop];
    return value === undefined
      ? undefined
      : { enumerable: true, configurable: true, value };
  },
});

/**
 * 读取当前主题颜色表（23 个语义色 + `ansi0`..`ansi15`）。
 *
 * 返回的代理对象接入了 NSH `signal` 响应式追踪：
 * 即使在组件顶层写 `const colors = theme();`，
 * 在 JSX 响应式表达式中访问 `colors.foreground` / `colors.accent` 时仍会在主题切换后自动更新。
 */
export function theme(): ThemeColors {
  ensureSubscribed();
  return reactiveColors;
}

/**
 * 读取当前主题元信息（`name` / `is_dark` / `source`），随主题切换自动响应式更新。
 */
export function themeMeta(): ThemeMeta {
  ensureSubscribed();
  return metaSignal();
}

// The workbench host owns the shared NSH theme tokens; extensions read them via SdkMode::Shim.
export function __startTheme(setTheme: typeof import("nsh").setTheme) {
  if (subscribed) throw new Error("theme already initialized");
  subscribed = true;
  function apply(c: ThemeColors, meta: ThemeMeta) {
    const vars = {
      background: c.background, foreground: c.foreground,
      card: c.surface, "card-foreground": c.foreground,
      popover: c.popover, "popover-foreground": c.foreground,
      primary: c.accent, "primary-foreground": c.accent_foreground,
      secondary: c.raised, "secondary-foreground": c.foreground,
      muted: c.hover, "muted-foreground": c.muted,
      accent: c.hover, "accent-foreground": c.foreground,
      destructive: c.blocked, border: c.border, input: c.input, ring: c.accent,
      sidebar: c.chrome, "sidebar-foreground": c.foreground, "sidebar-border": c.border,
    };
    if (Object.values(vars).some(value => !value)) throw new Error("incomplete ewe theme");
    setTheme({ cssVars: { light: vars, dark: vars } });
    colorsSignal.set(c);
    metaSignal.set(meta);
  }
  apply(initialColors, initialMeta);
  host.on("v1.theme.changed", (payload: any) => {
    try { apply(normalizeThemeColors(payload), normalizeThemeMeta(payload)); }
    catch (error) { console.error("theme update rejected", error); }
  });
}
