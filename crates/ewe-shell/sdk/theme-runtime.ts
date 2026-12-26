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
