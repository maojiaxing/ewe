import { host, mount, Scroll, signal, Text } from "nsh";
import { theme } from "ewe";
import { Button, Icon, Input, Select, View } from "ewe/ui";
import { ModelFamiliesPanel } from "./model-families-panel";

type NavId =
  | "general"
  | "model-families"
  | "account"
  | "privacy"
  | "billing"
  | "capabilities"
  | "connectors"
  | "claude-code"
  | "desktop-general"
  | "extensions"
  | "developer";

const PRIMARY_NAV: { id: NavId; label: string }[] = [
  { id: "general", label: "General" },
  { id: "model-families", label: "Model Families" },
  { id: "account", label: "Account" },
  { id: "privacy", label: "Privacy" },
  { id: "billing", label: "Billing" },
  { id: "capabilities", label: "Capabilities" },
  { id: "connectors", label: "Connectors" },
  { id: "claude-code", label: "Claude Code" },
];

const DESKTOP_NAV: { id: NavId; label: string }[] = [
  { id: "desktop-general", label: "General" },
  { id: "extensions", label: "Extensions" },
  { id: "developer", label: "Developer" },
];

const WORK_FUNCTIONS = [
  { value: "engineering", title: "Software engineering" },
  { value: "product", title: "Product management" },
  { value: "design", title: "Design" },
  { value: "research", title: "Research & analysis" },
  { value: "data", title: "Data science" },
  { value: "operations", title: "Operations" },
  { value: "other", title: "Other" },
];

const COLOR_MODES: { value: "light" | "system" | "dark"; label: string }[] = [
  { value: "light", label: "Light" },
  { value: "system", label: "Auto" },
  { value: "dark", label: "Dark" },
];

const CHAT_FONTS: { id: string; label: string; value: string }[] = [
  { id: "default", label: "Default", value: "Georgia" },
  { id: "sans", label: "Sans", value: "Inter" },
  { id: "system", label: "System", value: "system-ui" },
  { id: "dyslexic", label: "Dyslexic friendly", value: "OpenDyslexic" },
];

const PLACEHOLDER_SECTIONS: Record<string, { title: string; description: string }> = {
  account: {
    title: "Account",
    description: "Manage your account profile, sign-in methods, and workspace membership.",
  },
  privacy: {
    title: "Privacy",
    description: "Control data retention, telemetry, and conversation privacy preferences.",
  },
  billing: {
    title: "Billing",
    description: "Review your current plan, usage limits, and payment history.",
  },
  capabilities: {
    title: "Capabilities",
    description: "Enable or disable artifacts, code execution, web search, and memory features.",
  },
  connectors: {
    title: "Connectors",
    description: "Connect external tools, repositories, and MCP servers to your workspace.",
  },
  "claude-code": {
    title: "Claude Code",
    description: "Configure local CLI integration, default models, and permission rules.",
  },
  extensions: {
    title: "Extensions",
    description: "Manage installed mods, frame overlays, and custom layout extensions.",
  },
  developer: {
    title: "Developer",
    description: "Inspect host RPC channels, hot-reload status, and diagnostic logs.",
  },
};

function SettingsFrameMod() {
  const colors = theme();
  const settings = signal<any>({});
  const state = signal<any>({});
  const activeNav = signal<NavId>("general");

  // Local UI state for profile & notifications fields (not yet backed by settings.json)
  const fullName = signal("");
  const displayName = signal("");
  const workFunction = signal<string | null>(null);
  const preferences = signal("");
  const notifyCompletions = signal(false);
  const notifyEmails = signal(false);

  const applyStateWithParams = (s: any) => {
    state.set(s);
    const tab = s?.active_frame_params?.tab;
    if (
      typeof tab === "string" &&
      (PRIMARY_NAV.some((n) => n.id === tab) || DESKTOP_NAV.some((n) => n.id === tab))
    ) {
      activeNav.set(tab as NavId);
    }
  };

  host.on("v1.settings.changed", (s: any) => settings.set(s));
  host.on("v1.state.changed", applyStateWithParams);
  host.call("v1.settings.get", {}).then((s) => settings.set(s)).catch(() => {});
  host.call("v1.state.get", {}).then(applyStateWithParams).catch(() => {});

  const setGlobal = (key: string, value: unknown) =>
    host.call("v1.settings.set", { key, value });
  const run = (name: string, args: Record<string, unknown> = {}) =>
    host.call("v1.command.run", { name, args });

  const activeAppearance = (): "light" | "system" | "dark" => {
    const val = settings().appearance;
    if (val === "light" || val === "dark" || val === "system") return val;
    return "dark";
  };

  const activeFontId = () => {
    const f = String(settings().font ?? "").toLowerCase();
    if (f.includes("inter") || f === "sans") return "sans";
    if (f.includes("system")) return "system";
    if (f.includes("dyslexic")) return "dyslexic";
    return "default";
  };

  const avatarInitial = () => {
    const src = (fullName().trim() || displayName().trim() || "P").toUpperCase();
    return src.slice(0, 1);
  };

  const renderToggle = (checked: boolean, onToggle: () => void) => (
    <Button
      variant="ghost"
      class="flex-row items-center rounded-full"
      style={{
        width: 40,
        height: 22,
        padding: 3,
        justifyContent: checked ? "flex-end" : "flex-start",
        backgroundColor: checked ? colors.ansi4 : colors.input,
      }}
      hoverStyle={{ opacity: 0.92 }}
      onPress={onToggle}
    >
      <View
        class="rounded-full"
        style={{
          width: 16,
          height: 16,
          backgroundColor: "#ffffff",
        }}
      />
    </Button>
  );

  const renderToggleRow = (
    title: string,
    description: string,
    checked: boolean,
    onToggle: () => void,
  ) => (
    <View class="flex-row items-start justify-between gap-6">
      <View class="flex-1 flex-col gap-1">
        <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
          {title}
        </Text>
        <Text class="text-xs" style={{ color: colors.dim, lineHeight: 18 }}>
          {description}
        </Text>
      </View>
      <View class="pt-0.5">{renderToggle(checked, onToggle)}</View>
    </View>
  );

  const renderModePreview = (mode: "light" | "system" | "dark") => {
    const renderHalf = (isDark: boolean, halfWidth: boolean) => {
      const bg = isDark ? "#1e1e1c" : "#faf9f5";
      const bar = isDark ? "#2d2d2a" : "#eceae3";
      const line = isDark ? "#4a4945" : "#d4d1c7";
      const dot = isDark ? "#d97757" : "#c6613f";
      return (
        <View
          class="flex-1 flex-col justify-between p-2"
          style={{
            backgroundColor: bg,
            borderRightWidth: halfWidth ? 1 : 0,
            borderColor: isDark ? "#2c2c2a" : "#e3e1d8",
          }}
        >
          <View class="flex-col gap-1.5">
            <View class="rounded-sm" style={{ width: halfWidth ? 26 : 44, height: 5, backgroundColor: line }} />
            <View class="rounded-sm" style={{ width: halfWidth ? 36 : 68, height: 5, backgroundColor: bar }} />
          </View>
          <View
            class="rounded-md px-1.5 py-1 flex-row items-center justify-between"
            style={{ backgroundColor: bar }}
          >
            <View class="rounded-sm" style={{ width: halfWidth ? 20 : 40, height: 4, backgroundColor: line }} />
            <View class="rounded-full" style={{ width: 7, height: 7, backgroundColor: dot }} />
          </View>
        </View>
      );
    };

    if (mode === "system") {
      return (
        <View class="w-full flex-row overflow-hidden rounded-md" style={{ height: 68 }}>
          {renderHalf(false, true)}
          {renderHalf(true, false)}
        </View>
      );
    }
    return (
      <View class="w-full flex-row overflow-hidden rounded-md" style={{ height: 68 }}>
        {renderHalf(mode === "dark", false)}
      </View>
    );
  };

  const renderNavItem = (item: { id: NavId; label: string }) => {
    const isActive = activeNav() === item.id;
    return (
      <Button
        variant="ghost"
        class="w-full px-3 py-2 rounded-lg flex-row items-center justify-start"
        style={{
          backgroundColor: isActive ? colors.raised : "transparent",
        }}
        onPress={() => activeNav.set(item.id)}
      >
        <Text
          class={isActive ? "text-sm font-medium" : "text-sm"}
          style={{ color: isActive ? colors.foreground : colors.muted }}
        >
          {item.label}
        </Text>
      </Button>
    );
  };

  const renderGeneralSection = () => (
    <View class="flex-col gap-7">
      {/* Profile */}
      <View class="flex-col gap-4">
        <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
          Profile
        </Text>

        <View class="flex-row gap-4">
          <View class="flex-1 flex-col gap-1.5">
            <Text class="text-xs" style={{ color: colors.muted }}>
              Full name
            </Text>
            <View class="flex-row items-center gap-2.5">
              <View
                class="rounded-full items-center justify-center border"
                style={{
                  width: 34,
                  height: 34,
                  backgroundColor: colors.raised,
                  borderColor: colors.border,
                }}
              >
                <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                  {avatarInitial()}
                </Text>
              </View>
              <View class="flex-1">
                <Input
                  value={fullName()}
                  placeholder="Your full name"
                  onChangeText={(t: string) => fullName.set(t)}
                  class="w-full px-3 py-2 rounded-lg border text-sm"
                  style={{
                    backgroundColor: colors.surface,
                    borderColor: colors.border,
                    color: colors.foreground,
                  }}
                />
              </View>
            </View>
          </View>

          <View class="flex-1 flex-col gap-1.5">
            <Text class="text-xs" style={{ color: colors.muted }}>
              What should Claude call you?
            </Text>
            <Input
              value={displayName()}
              placeholder="Preferred name"
              onChangeText={(t: string) => displayName.set(t)}
              class="w-full px-3 py-2 rounded-lg border text-sm"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
                color: colors.foreground,
              }}
            />
          </View>
        </View>

        <View class="flex-col gap-1.5">
          <Text class="text-xs" style={{ color: colors.muted }}>
            What best describes your work?
          </Text>
          <Select
            items={WORK_FUNCTIONS}
            value={workFunction()}
            placeholder="Select your work function"
            onChange={(v: string | null) => workFunction.set(v)}
            class="w-full flex-row items-center justify-between px-3 py-2 rounded-lg border"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
            }}
          />
        </View>

        <View class="flex-col gap-1.5">
          <Text class="text-xs" style={{ color: colors.muted }}>
            What personal preferences should Claude consider in responses?
          </Text>
          <Text class="text-xs" style={{ color: colors.dim }}>
            Your preferences will apply to all conversations, within Claude's guidelines.
          </Text>
          <Input
            multiline
            value={preferences()}
            placeholder="e.g. ask clarifying questions before giving detailed answers"
            onChangeText={(t: string) => preferences.set(t)}
            class="w-full px-3 py-2.5 rounded-lg border text-sm"
            style={{
              minHeight: 84,
              backgroundColor: colors.surface,
              borderColor: colors.border,
              color: colors.foreground,
            }}
          />
        </View>
      </View>

      <View style={{ height: 1, backgroundColor: colors.border }} />

      {/* Notifications */}
      <View class="flex-col gap-4">
        <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
          Notifications
        </Text>
        {renderToggleRow(
          "Response completions",
          "Get notified when Claude has finished a response. Most useful for long-running tasks like tool calls and Research.",
          notifyCompletions(),
          () => notifyCompletions.set(!notifyCompletions()),
        )}
        {renderToggleRow(
          "Emails from Claude",
          "Get an email when Claude finishes responding if you're away or have notifications turned off.",
          notifyEmails(),
          () => notifyEmails.set(!notifyEmails()),
        )}
      </View>

      <View style={{ height: 1, backgroundColor: colors.border }} />

      {/* Appearance */}
      <View class="flex-col gap-4">
        <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
          Appearance
        </Text>

        <View class="flex-col gap-2">
          <Text class="text-xs" style={{ color: colors.muted }}>
            Color mode
          </Text>
          <View class="flex-row gap-3">
            {COLOR_MODES.map((mode) => {
              const selected = activeAppearance() === mode.value;
              return (
                <View class="flex-1 flex-col items-center gap-1.5">
                  <Button
                    variant="ghost"
                    class="w-full rounded-xl p-1 flex-col"
                    style={{
                      backgroundColor: colors.surface,
                      borderWidth: selected ? 2 : 1,
                      borderColor: selected ? colors.ansi4 : colors.border,
                    }}
                    onPress={() => setGlobal("appearance", mode.value)}
                  >
                    {renderModePreview(mode.value)}
                  </Button>
                  <Text
                    class="text-xs"
                    style={{ color: selected ? colors.foreground : colors.muted }}
                  >
                    {mode.label}
                  </Text>
                </View>
              );
            })}
          </View>
        </View>

        <View class="flex-col gap-2">
          <Text class="text-xs" style={{ color: colors.muted }}>
            Chat font
          </Text>
          <View class="flex-row gap-3">
            {CHAT_FONTS.map((font) => {
              const selected = activeFontId() === font.id;
              return (
                <View class="flex-1 flex-col items-center gap-1.5">
                  <Button
                    variant="ghost"
                    class="w-full rounded-xl items-center justify-center"
                    style={{
                      height: 60,
                      backgroundColor: colors.surface,
                      borderWidth: selected ? 2 : 1,
                      borderColor: selected ? colors.ansi4 : colors.border,
                    }}
                    onPress={() => setGlobal("font", font.value)}
                  >
                    <Text
                      class="text-lg font-medium"
                      style={{ color: colors.foreground }}
                    >
                      Aa
                    </Text>
                  </Button>
                  <Text
                    class="text-xs"
                    style={{ color: selected ? colors.foreground : colors.muted }}
                  >
                    {font.label}
                  </Text>
                </View>
              );
            })}
          </View>
        </View>
      </View>
    </View>
  );

  const renderDesktopGeneral = () => {
    const fontSize = Number(settings().font_size ?? 14);
    const lineHeight = Number(settings().line_height ?? 1.45);
    return (
      <View class="flex-col gap-6">
        <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
          Desktop app
        </Text>

        {renderToggleRow(
          "Copy on select",
          "Automatically copy selected text in terminal and chat panes to the clipboard.",
          Boolean(settings().copy_on_select),
          () => setGlobal("copy_on_select", !settings().copy_on_select),
        )}

        <View class="flex-row items-center justify-between gap-4">
          <View class="flex-col gap-0.5">
            <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
              Font size
            </Text>
            <Text class="text-xs" style={{ color: colors.dim }}>
              Base font size persisted to settings.json (10–28px).
            </Text>
          </View>
          <View class="flex-row items-center gap-2">
            <Button
              variant="raised"
              label="-"
              onPress={() => setGlobal("font_size", Math.max(10, fontSize - 1))}
            />
            <Text class="text-xs font-medium px-2" style={{ color: colors.foreground }}>
              {fontSize}px
            </Text>
            <Button
              variant="raised"
              label="+"
              onPress={() => setGlobal("font_size", Math.min(28, fontSize + 1))}
            />
          </View>
        </View>

        <View class="flex-row items-center justify-between gap-4">
          <View class="flex-col gap-0.5">
            <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
              Line height
            </Text>
            <Text class="text-xs" style={{ color: colors.dim }}>
              Toggle between compact (1.2) and relaxed (1.45) line spacing.
            </Text>
          </View>
          <Button
            variant="raised"
            label={String(lineHeight)}
            onPress={() => setGlobal("line_height", lineHeight >= 1.4 ? 1.2 : 1.45)}
          />
        </View>

        <View style={{ height: 1, backgroundColor: colors.border }} />

        <View class="flex-row items-center justify-between gap-4">
          <View class="flex-col gap-0.5">
            <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
              Layout state
            </Text>
            <Text class="text-xs" style={{ color: colors.dim }}>
              Active layout: {state().active_layout ?? "main"} · Theme: {state().theme_name ?? "night"}
            </Text>
          </View>
          <Button
            variant="raised"
            label="Reset layout"
            onPress={() => run("layout.state.reset", {})}
          />
        </View>
      </View>
    );
  };

  const renderContent = () => {
    const nav = activeNav();
    if (nav === "general") return renderGeneralSection();
    if (nav === "model-families") return <ModelFamiliesPanel />;
    if (nav === "desktop-general") return renderDesktopGeneral();
    const info = PLACEHOLDER_SECTIONS[nav] ?? {
      title: "Settings",
      description: "Configure preferences for this section.",
    };
    return (
      <View class="flex-col gap-2">
        <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
          {info.title}
        </Text>
        <Text class="text-sm" style={{ color: colors.muted }}>
          {info.description}
        </Text>
      </View>
    );
  };

  return (
    <View
      class="flex-1 flex-row"
      style={{ backgroundColor: colors.background }}
    >
      {/* Left Navigation Sidebar */}
      <View
        class="flex-col px-4 py-6 gap-0.5"
        style={{ width: 210 }}
      >
        <Text
          class="text-xl font-semibold px-3 pb-4"
          style={{ color: colors.foreground }}
        >
          Settings
        </Text>

        {PRIMARY_NAV.map(renderNavItem)}

        <View class="my-2.5 mx-2" style={{ height: 1, backgroundColor: colors.border }} />

        <Text class="text-xs px-3 py-1.5" style={{ color: colors.dim }}>
          Desktop app
        </Text>

        {DESKTOP_NAV.map(renderNavItem)}
      </View>

      {/* Right Scrollable Content */}
      <View class="flex-1 flex-col">
        <View class="flex-row items-center justify-end px-4 pt-3">
          <Button variant="icon" onPress={() => run("frame.close", {})}>
            <Icon name="close" size={16} color={colors.muted} />
          </Button>
        </View>

        <Scroll class="flex-1">
          <View class="flex-col px-8 pb-10" style={{ maxWidth: 660 }}>
            {renderContent()}
          </View>
        </Scroll>
      </View>
    </View>
  );
}

mount(SettingsFrameMod);
