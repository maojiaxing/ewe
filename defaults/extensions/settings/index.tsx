import { Scroll, signal, Text, View } from "nsh";
import { Button, Select } from "nsh/base";
import { agent, call, onCleanup, onHostEvent, theme, usePanelProps } from "ewe";
import { Icon } from "ewe/ui";
import { ModelFamiliesPanel } from "./model-families-panel";
import { SkillsPanel } from "./skills-panel";

type NavId =
  | "general"
  | "model-families"
  | "skills"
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
  { id: "skills", label: "Skills" },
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
    description: "Manage installed extensions, frame overlays, and custom layout extensions.",
  },
  developer: {
    title: "Developer",
    description: "Inspect host RPC channels, hot-reload status, and diagnostic logs.",
  },
};

export default function SettingsFrame() {
  const colors = theme();
  const params = usePanelProps<{ tab?: string }>();
  const settings = signal<any>({});
  const state = signal<any>({});
  const companionResident = signal<boolean>(false);
  const eweProfiles = signal<
    Array<{ profileId: string; displayName?: string | null; available?: boolean; authStatus?: string | null }>
  >([]);
  const eweFamilySpec = signal<any>({
    profile: null,
    model: null,
    effort: "medium",
    fallbacks: [],
    select: "first",
    hidden: false,
  });
  const eweBackendSaving = signal<boolean>(false);
  const initialTab =
    typeof params.tab === "string" &&
    (PRIMARY_NAV.some((n) => n.id === params.tab) || DESKTOP_NAV.some((n) => n.id === params.tab))
      ? (params.tab as NavId)
      : "general";
  const activeNav = signal<NavId>(initialTab);
  let disposed = false;

  const loadEweBackendConfig = async () => {
    try {
      const res = await call<any>("v1.model_families.list", {});
      if (disposed || !res) return;
      if (Array.isArray(res.profiles)) {
        eweProfiles.set(res.profiles);
      }
      if (Array.isArray(res.items)) {
        const eweItem = res.items.find((it: any) => it?.familyId === "ewe");
        if (eweItem?.spec) {
          eweFamilySpec.set(eweItem.spec);
        }
      }
    } catch {}
  };

  const applyStateWithParams = (s: any) => {
    if (disposed) return;
    state.set(s);
    const tab = s?.active_frame_params?.tab;
    if (
      typeof tab === "string" &&
      (PRIMARY_NAV.some((n) => n.id === tab) || DESKTOP_NAV.some((n) => n.id === tab))
    ) {
      activeNav.set(tab as NavId);
    }
  };

  onHostEvent("v1.settings.changed", (s: any) => {
    if (!disposed) settings.set(s);
  });
  onHostEvent("v1.state.changed", applyStateWithParams);
  onHostEvent("v1.model_families.changed", () => {
    if (!disposed) void loadEweBackendConfig();
  });
  onCleanup(() => {
    disposed = true;
  });

  void call("v1.settings.get", {})
    .then((s) => {
      if (!disposed) settings.set(s);
    })
    .catch(() => {});
  void call("v1.state.get", {})
    .then(applyStateWithParams)
    .catch(() => {});
  void call<any>("v1.companion.state.get", {})
    .then((cs) => {
      if (!disposed && cs) {
        companionResident.set(cs.lifecyclePolicy === "resident_in_tray");
      }
    })
    .catch(() => {});
  void loadEweBackendConfig();

  const setGlobal = (key: string, value: unknown) => call("v1.settings.set", { key, value });
  const run = (name: string, args: Record<string, unknown> = {}) =>
    call("v1.command.run", { name, args });

  const eweBackendOptions = () => {
    const cur = String(eweFamilySpec()?.profile ?? "").trim();
    const list = eweProfiles();
    const items = [
      { value: "", title: "Auto (default ready backend)" },
      ...list.map((p) => {
        const base = p.displayName ? `${p.displayName} (${p.profileId})` : p.profileId;
        const suffix = p.available === false ? " (unavailable)" : "";
        return { value: p.profileId, title: `${base}${suffix}` };
      }),
    ];
    if (cur && !items.some((it) => it.value === cur)) {
      items.push({ value: cur, title: cur });
    }
    return items;
  };

  const setDefaultEweBackend = async (nextVal: string | null | undefined) => {
    const nextProfile = String(nextVal ?? "").trim() || null;
    const prevSpec = eweFamilySpec() ?? {};
    const nextSpec = {
      profile: nextProfile,
      model: prevSpec.model ?? null,
      effort: prevSpec.effort ?? "medium",
      fallbacks: Array.isArray(prevSpec.fallbacks) ? prevSpec.fallbacks : [],
      select: prevSpec.select === "latest" ? "latest" : "first",
      hidden: Boolean(prevSpec.hidden),
      ...(prevSpec.color ? { color: prevSpec.color } : {}),
      ...(prevSpec.description ? { description: prevSpec.description } : {}),
    };
    eweFamilySpec.set(nextSpec);
    eweBackendSaving.set(true);
    try {
      await call("v1.model_families.upsert", {
        scope: "user",
        familyId: "ewe",
        spec: nextSpec,
      });
      const mainEwe = agent
        .sessions()
        .find(
          (s) =>
            (s.scope === "ewe" || s.thread_type === "ewe") &&
            (s.thread_type === "ewe" || s.active_bot_tag?.toLowerCase() === "ewe"),
        );
      if (
        mainEwe &&
        mainEwe.turn_state !== "running" &&
        mainEwe.turn_state !== "waiting_permission"
      ) {
        await agent
          .update({
            conversationId: mainEwe.id,
            profileId: nextProfile,
          })
          .catch(() => {});
      }
      await loadEweBackendConfig();
    } catch {
      await loadEweBackendConfig();
    } finally {
      if (!disposed) eweBackendSaving.set(false);
    }
  };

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

  const renderToggle = (checked: boolean, onToggle: () => void) => (
    <Button
      class="flex-row items-center rounded-full"
      style={{
        color: colors.muted,
        width: 40,
        height: 22,
        padding: 3,
        justifyContent: checked ? "flex-end" : "flex-start",
        backgroundColor: checked ? colors.ansi4 : colors.input,
      }}
      hoverStyle={{ backgroundColor: colors.hover, opacity: 0.92 }}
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
            <View
              class="rounded-sm"
              style={{ width: halfWidth ? 26 : 44, height: 5, backgroundColor: line }}
            />
            <View
              class="rounded-sm"
              style={{ width: halfWidth ? 36 : 68, height: 5, backgroundColor: bar }}
            />
          </View>
          <View
            class="rounded-md px-1.5 py-1 flex-row items-center justify-between"
            style={{ backgroundColor: bar }}
          >
            <View
              class="rounded-sm"
              style={{ width: halfWidth ? 20 : 40, height: 4, backgroundColor: line }}
            />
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
        testID={`settings-nav-${item.id}`}
        class="w-full px-3 py-2 rounded-lg flex-row items-center justify-start"
        style={{
          backgroundColor: isActive ? colors.raised : "transparent",
          color: colors.muted,
        }}
        hoverStyle={{ backgroundColor: colors.hover }}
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
    <View testID="settings-general-panel" class="flex-col gap-7">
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
                    class="w-full rounded-xl p-1 flex-col"
                    style={{
                      backgroundColor: colors.surface,
                      borderWidth: selected ? 2 : 1,
                      borderColor: selected ? colors.ansi4 : colors.border,
                      color: colors.muted,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => void setGlobal("appearance", mode.value)}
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
                    class="w-full rounded-xl items-center justify-center"
                    style={{
                      height: 60,
                      backgroundColor: colors.surface,
                      borderWidth: selected ? 2 : 1,
                      borderColor: selected ? colors.ansi4 : colors.border,
                      color: colors.muted,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => void setGlobal("font", font.value)}
                  >
                    <Text class="text-lg font-medium" style={{ color: colors.foreground }}>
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

      <View style={{ height: 1, backgroundColor: colors.border }} />

      <View testID="settings-ewe-backend-section" class="flex-col gap-3">
        <View class="flex-row items-center justify-between gap-2">
          <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
            @ewe Studio
          </Text>
          <Button
            testID="settings-ewe-open-model-families"
            class="px-2 py-1 rounded-md"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => activeNav.set("model-families")}
          >
            <Text class="text-xs" style={{ color: colors.muted }}>
              Model Families →
            </Text>
          </Button>
        </View>

        <View class="flex-col gap-1.5">
          <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
            Default @ewe agent backend
          </Text>
          <Text class="text-xs" style={{ color: colors.dim, lineHeight: 18 }}>
            Select the default ACP agent backend for @ewe (saved to modelFamilies.ewe.profile in
            settings.json; also supports top-level default_ewe_profile).
          </Text>
          <Select
            testID="settings-ewe-backend-select"
            items={eweBackendOptions()}
            value={String(eweFamilySpec()?.profile ?? "")}
            disabled={eweBackendSaving()}
            onChange={(e) => void setDefaultEweBackend(e.value)}
            popupClass="rounded-lg border p-1"
            popupStyle={{
              width: 240,
              backgroundColor: colors.popover,
              borderColor: colors.border,
            }}
            itemClass="px-2.5 py-1.5 rounded-md"
            itemStyle={{ color: colors.foreground, fontSize: 13 }}
            trigger={
              <View
                class="flex-row items-center gap-1.5 px-2 py-1 rounded-md"
                style={{ backgroundColor: "transparent" }}
              >
                <Text
                  class="text-xs"
                  style={{
                    color: String(eweFamilySpec()?.profile ?? "")
                      ? colors.foreground
                      : colors.muted,
                  }}
                >
                  {eweBackendOptions().find(
                    (item) => item.value === String(eweFamilySpec()?.profile ?? ""),
                  )?.title || "Select"}
                </Text>
                <Icon name="chevronDown" size={13} color={colors.dim} />
              </View>
            }
          />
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
          () => void setGlobal("copy_on_select", !settings().copy_on_select),
        )}

        {renderToggleRow(
          "pixelEwe 后台托盘常驻 (ResidentInTray)",
          "关闭主工作台窗口后保留 pixelEwe 悬浮小羊与 L1/L2 独立运行，点击托盘图标或小羊右键可随时重新唤起主窗。",
          companionResident(),
          () => {
            const next = !companionResident();
            companionResident.set(next);
            void call("v1.companion.state.set", {
              lifecyclePolicy: next ? "resident_in_tray" : "follow_main_window",
            }).catch(() => {});
          },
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
              class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
              style={{
                backgroundColor: colors.raised,
                borderColor: colors.border,
                color: colors.foreground,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => void setGlobal("font_size", Math.max(10, fontSize - 1))}
            >
              <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                -
              </Text>
            </Button>
            <Text class="text-xs font-medium px-2" style={{ color: colors.foreground }}>
              {`${fontSize}px`}
            </Text>
            <Button
              class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
              style={{
                backgroundColor: colors.raised,
                borderColor: colors.border,
                color: colors.foreground,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => void setGlobal("font_size", Math.min(28, fontSize + 1))}
            >
              <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                +
              </Text>
            </Button>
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
            class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
            style={{
              backgroundColor: colors.raised,
              borderColor: colors.border,
              color: colors.foreground,
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => void setGlobal("line_height", lineHeight >= 1.4 ? 1.2 : 1.45)}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              {String(lineHeight)}
            </Text>
          </Button>
        </View>

        <View style={{ height: 1, backgroundColor: colors.border }} />

        <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
          Orchestration &amp; @lonewolf
        </Text>

        {(() => {
          const orch = (settings().orchestration ?? {}) as Record<string, any>;
          const lw = (orch.loneWolf ?? {}) as Record<string, any>;
          const defaultTaskBot =
            orch.defaultTaskBot === "lonewolf" ? "lonewolf" : "coordinator";
          const maxCtxK = Math.round(Number(lw.maxContextTokens ?? 200_000) / 1000);
          const maxTurns = Number(lw.maxTurnsPerEpoch ?? 50);
          const maxAuto = Number(lw.maxAutoHandoffsPerRun ?? 5);
          const patchOrch = (nextOrch: Record<string, any>) =>
            void setGlobal("orchestration", { ...orch, ...nextOrch });
          const patchLw = (nextLw: Record<string, any>) =>
            patchOrch({ loneWolf: { ...lw, ...nextLw } });
          return (
            <View testID="settings-lonewolf-section" class="flex-col gap-4">
              <View class="flex-row items-center justify-between gap-4">
                <View class="flex-col gap-0.5 flex-1">
                  <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                    Default task bot
                  </Text>
                  <Text class="text-xs" style={{ color: colors.dim }}>
                    @ewe 派发任务时默认选用 @coordinator（多 Agent 编排）或平级 @lonewolf（独狼单线程）。
                  </Text>
                </View>
                <View class="flex-row items-center gap-1.5">
                  <Button
                    testID="settings-default-bot-coordinator"
                    class={
                      defaultTaskBot === "coordinator"
                        ? "px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
                        : "px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    }
                    style={
                      defaultTaskBot === "coordinator"
                        ? {
                            backgroundColor: colors.accent,
                            color: colors.accent_foreground,
                          }
                        : {
                            backgroundColor: colors.raised,
                            borderColor: colors.border,
                            color: colors.foreground,
                          }
                    }
                    hoverStyle={
                      defaultTaskBot === "coordinator"
                        ? { opacity: 0.9 }
                        : { backgroundColor: colors.hover }
                    }
                    onPress={() => patchOrch({ defaultTaskBot: "coordinator" })}
                  >
                    <Text
                      class="text-xs font-medium"
                      style={{
                        color:
                          defaultTaskBot === "coordinator"
                            ? colors.accent_foreground
                            : colors.foreground,
                      }}
                    >
                      @coordinator
                    </Text>
                  </Button>
                  <Button
                    testID="settings-default-bot-lonewolf"
                    class={
                      defaultTaskBot === "lonewolf"
                        ? "px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
                        : "px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    }
                    style={
                      defaultTaskBot === "lonewolf"
                        ? {
                            backgroundColor: colors.accent,
                            color: colors.accent_foreground,
                          }
                        : {
                            backgroundColor: colors.raised,
                            borderColor: colors.border,
                            color: colors.foreground,
                          }
                    }
                    hoverStyle={
                      defaultTaskBot === "lonewolf"
                        ? { opacity: 0.9 }
                        : { backgroundColor: colors.hover }
                    }
                    onPress={() => patchOrch({ defaultTaskBot: "lonewolf" })}
                  >
                    <Text
                      class="text-xs font-medium"
                      style={{
                        color:
                          defaultTaskBot === "lonewolf"
                            ? colors.accent_foreground
                            : colors.foreground,
                      }}
                    >
                      @lonewolf
                    </Text>
                  </Button>
                </View>
              </View>

              <View class="flex-row items-center justify-between gap-4">
                <View class="flex-col gap-0.5 flex-1">
                  <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                    @lonewolf context threshold
                  </Text>
                  <Text class="text-xs" style={{ color: colors.dim }}>
                    单周期上下文达到此阈值时严格触发 Handoff（默认 200k tokens）。
                  </Text>
                </View>
                <View class="flex-row items-center gap-2">
                  <Button
                    class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    style={{
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() =>
                      patchLw({ maxContextTokens: Math.max(50, maxCtxK - 25) * 1000 })
                    }
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      -
                    </Text>
                  </Button>
                  <Text class="text-xs font-mono px-2" style={{ color: colors.foreground }}>
                    {`${maxCtxK}k`}
                  </Text>
                  <Button
                    class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    style={{
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() =>
                      patchLw({ maxContextTokens: Math.min(1000, maxCtxK + 25) * 1000 })
                    }
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      +
                    </Text>
                  </Button>
                </View>
              </View>

              <View class="flex-row items-center justify-between gap-4">
                <View class="flex-col gap-0.5 flex-1">
                  <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                    @lonewolf turn threshold
                  </Text>
                  <Text class="text-xs" style={{ color: colors.dim }}>
                    单周期对话轮次（含 assistant 输出与工具调用）上限（默认 50 轮）。
                  </Text>
                </View>
                <View class="flex-row items-center gap-2">
                  <Button
                    class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    style={{
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => patchLw({ maxTurnsPerEpoch: Math.max(10, maxTurns - 10) })}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      -
                    </Text>
                  </Button>
                  <Text class="text-xs font-mono px-2" style={{ color: colors.foreground }}>
                    {`${maxTurns}`}
                  </Text>
                  <Button
                    class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    style={{
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => patchLw({ maxTurnsPerEpoch: Math.min(200, maxTurns + 10) })}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      +
                    </Text>
                  </Button>
                </View>
              </View>

              <View class="flex-row items-center justify-between gap-4">
                <View class="flex-col gap-0.5 flex-1">
                  <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                    Max consecutive auto-handoffs
                  </Text>
                  <Text class="text-xs" style={{ color: colors.dim }}>
                    连续自动交接熔断上限（默认 5 次；连续两次无进展也会提前暂停）。
                  </Text>
                </View>
                <View class="flex-row items-center gap-2">
                  <Button
                    class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    style={{
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() =>
                      patchLw({ maxAutoHandoffsPerRun: Math.max(1, maxAuto - 1) })
                    }
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      -
                    </Text>
                  </Button>
                  <Text class="text-xs font-mono px-2" style={{ color: colors.foreground }}>
                    {`${maxAuto}`}
                  </Text>
                  <Button
                    class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                    style={{
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() =>
                      patchLw({ maxAutoHandoffsPerRun: Math.min(20, maxAuto + 1) })
                    }
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      +
                    </Text>
                  </Button>
                </View>
              </View>
            </View>
          );
        })()}

        <View style={{ height: 1, backgroundColor: colors.border }} />

        <View class="flex-row items-center justify-between gap-4">
          <View class="flex-col gap-0.5">
            <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
              Layout state
            </Text>
            <Text class="text-xs" style={{ color: colors.dim }}>
              {`Active layout: ${state().active_layout ?? "main"} · Theme: ${state().theme_name ?? "night"}`}
            </Text>
          </View>
          <Button
            class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
            style={{
              backgroundColor: colors.raised,
              borderColor: colors.border,
              color: colors.foreground,
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => void run("layout.state.reset", {})}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Reset layout
            </Text>
          </Button>
        </View>
      </View>
    );
  };

  const renderContent = () => {
    const nav = activeNav();
    if (nav === "general") return renderGeneralSection();
    if (nav === "model-families") return <ModelFamiliesPanel />;
    if (nav === "skills") return <SkillsPanel />;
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
      testID="settings-frame"
      class="flex-1 flex-row"
      style={{ backgroundColor: colors.background }}
    >
      <View class="flex-col px-4 py-6 gap-0.5" style={{ width: 210 }}>
        <Text class="text-xl font-semibold px-3 pb-4" style={{ color: colors.foreground }}>
          Settings
        </Text>

        {PRIMARY_NAV.map(renderNavItem)}

        <View class="my-2.5 mx-2" style={{ height: 1, backgroundColor: colors.border }} />

        <Text class="text-xs px-3 py-1.5" style={{ color: colors.dim }}>
          Desktop app
        </Text>

        {DESKTOP_NAV.map(renderNavItem)}
      </View>

      <View class="flex-1 flex-col">
        <View class="flex-row items-center justify-end px-4 pt-3">
          <Button
            testID="settings-close"
            class="w-7 h-7 rounded-md flex-row items-center justify-center"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => void run("frame.close", {})}
          >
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
