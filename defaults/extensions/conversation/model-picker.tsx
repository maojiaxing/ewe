import { Scroll, signal, Text, View } from "nsh";
import { Button, Input, Popover } from "nsh/base";
import { theme } from "ewe";
import { Icon } from "ewe/ui";
import type { ConversationStore } from "./store";
import type { ConversationFamilyOption } from "./types";

export interface ModelFamilyPickerProps {
  store: ConversationStore;
  compact?: boolean;
}

type MenuView = "main" | "effort" | "models";

function formatEffortTitle(raw: string | null | undefined): string {
  const v = (raw || "").trim();
  if (!v) return "Auto";
  return v.charAt(0).toUpperCase() + v.slice(1);
}

/**
 * 家族化模型选择器浮层：
 * - 主视图：双行家族卡片（名称 + 描述/命中模型）+ 右侧勾选，底部通过分割线衔接 `Effort High >`、`More models >` 与配置入口；
 * - 子视图：`Effort` 档位切换与 `More models` 裸模型逃生舱（支持 Pin 与恢复家族模式）。
 */
export function ModelFamilyPicker(props: ModelFamilyPickerProps) {
  const colors = theme();
  const s = props.store;
  const open = signal(false);
  const menuView = signal<MenuView>("main");
  const modelSearch = signal("");

  const handleOpenChange = (next: boolean) => {
    open.set(next);
    if (!next) {
      menuView.set("main");
      modelSearch.set("");
    }
  };

  const closeMenu = () => {
    open.set(false);
    menuView.set("main");
    modelSearch.set("");
  };

  const activeFamily = (): ConversationFamilyOption | null => {
    const fid = s.effectiveFamilyId();
    if (!fid) return null;
    return s.modelFamilies().find((f) => f.familyId === fid) ?? null;
  };

  const effectiveEffortDisplay = (): string => {
    const ov = s.effortOverride();
    if (ov) {
      const matched = s.availableEfforts().find((e) => e.value === ov);
      return matched?.name || formatEffortTitle(ov);
    }
    const fam = activeFamily();
    if (fam?.effort) {
      const matched = s.availableEfforts().find((e) => e.value === fam.effort);
      return matched?.name || formatEffortTitle(fam.effort);
    }
    const cur = s.selectedEffort();
    if (cur) {
      const matched = s.availableEfforts().find((e) => e.value === cur);
      return matched?.name || formatEffortTitle(cur);
    }
    return "Auto";
  };

  const triggerLabel = (): string => {
    const pin = s.pinnedModel();
    if (pin) {
      const matched = s.availableModels().find((m) => m.model_id === pin);
      const name = matched?.name || pin;
      const eff = s.effortOverride();
      return eff ? `Pinned · ${name} · ${formatEffortTitle(eff)}` : `Pinned · ${name}`;
    }
    const fam = activeFamily();
    const baseName = fam
      ? fam.resolvedModelName
        ? `${fam.name} · ${fam.resolvedModelName}`
        : fam.name
      : s.selectedModel() || "Default";
    const eff = s.effortOverride() || fam?.effort || null;
    return eff ? `${baseName} · ${formatEffortTitle(eff)}` : baseName;
  };

  const familyResolvedHint = (f: ConversationFamilyOption): string => {
    if (!f.available) return "";
    if (f.resolvedModelName) return f.resolvedModelName;
    if (f.resolvedModelId) return f.resolvedModelId;
    if (f.familyId === "default") return "Auto";
    return "";
  };

  const familySubtitle = (f: ConversationFamilyOption): string => {
    if (!f.available) {
      return f.error || "No matching model on current profile";
    }
    if (f.description) return f.description;
    if (f.profile) return `Profile · ${f.profile}`;
    return f.resolvedModelId || "Harness default model";
  };

  const filteredRawModels = () => {
    const q = modelSearch().trim().toLowerCase();
    const list = s.availableModels();
    if (!q) return list;
    return list.filter(
      (m) =>
        m.model_id.toLowerCase().includes(q) ||
        (m.name || "").toLowerCase().includes(q) ||
        (m.description || "").toLowerCase().includes(q),
    );
  };

  const trigger = props.compact ? (
    <View
      testID="conversation-model-picker-trigger"
      class="flex-row items-center gap-1 px-1.5 py-0.5 rounded-md"
    >
      <Icon name="cpu" size={12} color={colors.dim} />
      <Text
        class="font-mono"
        style={{ fontSize: 11.5, color: colors.muted, numberOfLines: 1 }}
      >
        {triggerLabel()}
      </Text>
      <Icon name="chevronDown" size={11} color={colors.dim} />
    </View>
  ) : (
    <View
      testID="conversation-model-picker-trigger"
      class="flex-row items-center gap-1.5 px-2 py-1 rounded-md"
    >
      <Text
        class="text-xs"
        style={{
          color:
            s.pinnedModel() || s.selectedModelFamily() || s.effortOverride()
              ? colors.foreground
              : colors.muted,
          numberOfLines: 1,
        }}
      >
        {triggerLabel()}
      </Text>
      <Icon name="chevronDown" size={13} color={colors.dim} />
    </View>
  );

  const renderMainView = () => {
    const families = s.visibleModelFamilies();
    const curFamId = s.effectiveFamilyId();
    const curPin = s.pinnedModel();

    return (
      <View class="flex-col" testID="conversation-model-picker-main">
        <If when={Boolean(curPin)}>
          <View
            testID="conversation-model-picker-pinned-row"
            class="flex-row items-center justify-between px-3 py-2 rounded-lg"
            style={{ backgroundColor: colors.hover }}
          >
            <View class="flex-1 flex-col gap-0.5 pr-2" style={{ minWidth: 0 }}>
              <Text
                class="text-sm font-medium"
                style={{ color: colors.foreground, numberOfLines: 1 }}
              >
                {`Pinned · ${curPin}`}
              </Text>
              <Text
                class="text-xs"
                style={{ color: colors.muted, numberOfLines: 1 }}
              >
                Explicit raw model override · pick any family to resume
              </Text>
            </View>
            <Icon name="check" size={16} color={colors.accent} />
          </View>
        </If>

        <Scroll style={{ maxHeight: 280 }}>
          <View class="flex-col gap-0.5">
            <Each of={families} key={(f) => f.familyId}>
              {(item) => {
                const isSelected = () => !curPin && curFamId === item().familyId;
                const isDisabled = () => !item().available;
                return (
                  <Button
                    testID={`conversation-family-item-${item().familyId}`}
                    disabled={isDisabled()}
                    class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
                    style={{
                      backgroundColor: isSelected() ? colors.hover : "transparent",
                      color: colors.muted,
                      opacity: isDisabled() ? 0.5 : 1,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => {
                      if (isDisabled()) return;
                      void s.selectModelFamily(item().familyId);
                      closeMenu();
                    }}
                  >
                    <View class="flex-1 flex-col gap-0.5 pr-2" style={{ minWidth: 0 }}>
                      <View class="flex-row items-center gap-1.5" style={{ minWidth: 0 }}>
                        <If when={Boolean(item().color)}>
                          <View
                            class="rounded-full"
                            style={{
                              width: 7,
                              height: 7,
                              backgroundColor: item().color || colors.accent,
                            }}
                          />
                        </If>
                        <Text
                          class="text-sm font-medium"
                          style={{ color: colors.foreground, numberOfLines: 1 }}
                        >
                          {item().name}
                        </Text>
                        <If when={Boolean(familyResolvedHint(item()))}>
                          <Text
                            class="font-mono"
                            style={{
                              fontSize: 11,
                              color: colors.dim,
                              numberOfLines: 1,
                              flexShrink: 1,
                            }}
                          >
                            {familyResolvedHint(item())}
                          </Text>
                        </If>
                      </View>
                      <Text
                        class="text-xs"
                        style={{
                          color: isDisabled() ? colors.blocked : colors.muted,
                          numberOfLines: 1,
                        }}
                      >
                        {familySubtitle(item())}
                      </Text>
                    </View>
                    <If when={isSelected()}>
                      <Icon name="check" size={16} color={colors.accent} />
                    </If>
                  </Button>
                );
              }}
            </Each>
          </View>
        </Scroll>

        <View
          class="my-1.5 mx-2"
          style={{ height: 1, backgroundColor: colors.border }}
        />

        {/* Effort drill-down row (aligned with reference screenshot) */}
        <Button
          testID="conversation-effort-row"
          class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => menuView.set("effort")}
        >
          <Text class="text-sm" style={{ color: colors.foreground }}>
            Effort
          </Text>
          <View class="flex-row items-center gap-1">
            <Text class="text-xs" style={{ color: colors.muted }}>
              {effectiveEffortDisplay()}
            </Text>
            <Icon name="chevronRight" size={14} color={colors.dim} />
          </View>
        </Button>

        {/* Raw model escape hatch row */}
        <Button
          testID="conversation-more-models-row"
          class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => menuView.set("models")}
        >
          <Text class="text-sm" style={{ color: colors.foreground }}>
            More models
          </Text>
          <View class="flex-row items-center gap-1">
            <Text
              class="text-xs"
              style={{ color: colors.muted, numberOfLines: 1 }}
            >
              {curPin ? "Pinned" : `${s.availableModels().length}`}
            </Text>
            <Icon name="chevronRight" size={14} color={colors.dim} />
          </View>
        </Button>

        <View
          class="my-1.5 mx-2"
          style={{ height: 1, backgroundColor: colors.border }}
        />

        <Button
          testID="conversation-configure-families"
          class="w-full px-3 py-1.5 rounded-lg flex-row items-center gap-2"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => {
            closeMenu();
            s.openModelFamiliesSettings();
          }}
        >
          <Icon name="sliders" size={13} color={colors.muted} />
          <Text class="text-xs" style={{ color: colors.muted }}>
            Configure Model Families…
          </Text>
        </Button>
      </View>
    );
  };

  const renderEffortView = () => {
    const efforts = s.availableEfforts();
    const curOv = s.effortOverride();
    const fallbackLevels =
      efforts.length > 0
        ? efforts
        : [
            { value: "low", name: "Low", description: "Fastest responses" },
            { value: "medium", name: "Medium", description: "Balanced reasoning" },
            { value: "high", name: "High", description: "Deeper multi-step reasoning" },
            { value: "max", name: "Max", description: "Maximum reasoning budget" },
          ];

    return (
      <View class="flex-col gap-0.5" testID="conversation-model-picker-effort">
        <Button
          testID="conversation-effort-back"
          class="w-full px-2 py-1.5 rounded-lg flex-row items-center gap-1.5"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => menuView.set("main")}
        >
          <Icon name="back" size={14} color={colors.muted} />
          <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
            Effort
          </Text>
        </Button>

        <View
          class="my-1 mx-2"
          style={{ height: 1, backgroundColor: colors.border }}
        />

        <Button
          testID="conversation-effort-auto"
          class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
          style={{ backgroundColor: !curOv ? colors.hover : "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => {
            void s.selectEffortOverride(null);
            closeMenu();
          }}
        >
          <View class="flex-1 flex-col gap-0.5 pr-2">
            <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
              Auto
            </Text>
            <Text class="text-xs" style={{ color: colors.muted }}>
              Follow selected family default
            </Text>
          </View>
          <If when={!curOv}>
            <Icon name="check" size={16} color={colors.accent} />
          </If>
        </Button>

        <Each of={fallbackLevels} key={(e) => e.value}>
          {(opt) => {
            const selected = () => curOv === opt().value;
            return (
              <Button
                testID={`conversation-effort-item-${opt().value}`}
                class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
                style={{
                  backgroundColor: selected() ? colors.hover : "transparent",
                  color: colors.muted,
                }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => {
                  void s.selectEffortOverride(opt().value);
                  closeMenu();
                }}
              >
                <View class="flex-1 flex-col gap-0.5 pr-2">
                  <Text
                    class="text-sm font-medium"
                    style={{ color: colors.foreground }}
                  >
                    {opt().name || formatEffortTitle(opt().value)}
                  </Text>
                  <If when={Boolean(opt().description)}>
                    <Text
                      class="text-xs"
                      style={{ color: colors.muted, numberOfLines: 1 }}
                    >
                      {opt().description || ""}
                    </Text>
                  </If>
                </View>
                <If when={selected()}>
                  <Icon name="check" size={16} color={colors.accent} />
                </If>
              </Button>
            );
          }}
        </Each>
      </View>
    );
  };

  const renderRawModelsView = () => {
    const models = filteredRawModels();
    const curPin = s.pinnedModel();

    return (
      <View class="flex-col gap-1" testID="conversation-model-picker-raw">
        <Button
          testID="conversation-more-models-back"
          class="w-full px-2 py-1.5 rounded-lg flex-row items-center gap-1.5"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => menuView.set("main")}
        >
          <Icon name="back" size={14} color={colors.muted} />
          <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
            More models (Pin raw ID)
          </Text>
        </Button>

        <If when={s.availableModels().length > 6}>
          <View class="px-2 pb-1">
            <Input
              testID="conversation-raw-model-search"
              value={modelSearch()}
              placeholder="Filter models..."
              class="w-full px-2.5 py-1.5 rounded-lg border text-xs"
              style={{
                backgroundColor: colors.input,
                borderColor: colors.border,
                color: colors.foreground,
                placeholderColor: colors.dim,
              }}
              onChange={(e) => modelSearch.set(e.value)}
            />
          </View>
        </If>

        <If when={Boolean(curPin)}>
          <Button
            testID="conversation-unpin-model"
            class="w-full px-3 py-1.5 rounded-lg flex-row items-center justify-between"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => {
              void s.selectPinnedModel(null);
              closeMenu();
            }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.accent }}>
              Clear pin & return to Model Family
            </Text>
          </Button>
        </If>

        <Scroll style={{ maxHeight: 260 }}>
          <View class="flex-col gap-0.5">
            <If
              when={models.length > 0}
              else={
                <View class="px-3 py-3">
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    No probed models available for this profile yet.
                  </Text>
                </View>
              }
            >
              <Each of={models} key={(m) => m.model_id}>
                {(opt) => {
                  const selected = () => curPin === opt().model_id;
                  return (
                    <Button
                      testID={`conversation-raw-model-${opt().model_id}`}
                      class="w-full px-3 py-2 rounded-lg flex-row items-center justify-between"
                      style={{
                        backgroundColor: selected() ? colors.hover : "transparent",
                        color: colors.muted,
                      }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => {
                        void s.selectPinnedModel(opt().model_id);
                        closeMenu();
                      }}
                    >
                      <View class="flex-1 flex-col gap-0.5 pr-2" style={{ minWidth: 0 }}>
                        <Text
                          class="text-sm font-medium"
                          style={{ color: colors.foreground, numberOfLines: 1 }}
                        >
                          {opt().name || opt().model_id}
                        </Text>
                        <Text
                          class="text-xs"
                          style={{ color: colors.muted, numberOfLines: 1 }}
                        >
                          {opt().description || opt().model_id}
                        </Text>
                      </View>
                      <If when={selected()}>
                        <Icon name="check" size={16} color={colors.accent} />
                      </If>
                    </Button>
                  );
                }}
              </Each>
            </If>
          </View>
        </Scroll>
      </View>
    );
  };

  return (
    <Popover
      open={open()}
      onOpenChange={(e) => handleOpenChange(e.open)}
      placement="top"
      align="end"
      offset={6}
      trigger={trigger}
      popupClass="rounded-xl border p-1.5"
      popupStyle={{
        width: 316,
        backgroundColor: colors.popover,
        borderColor: colors.border,
      }}
    >
      <View testID="conversation-model-picker-popover" class="flex-col">
        {menuView() === "effort"
          ? renderEffortView()
          : menuView() === "models"
            ? renderRawModelsView()
            : renderMainView()}
      </View>
    </Popover>
  );
}
