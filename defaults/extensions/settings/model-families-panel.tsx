import { effect, host, signal, Text, View } from "nsh";
import { Button, Input, Select } from "nsh/base";
import { theme } from "ewe";
import type { ConversationFamilyOption, FallbackRule, ModelFamilySpec } from "ewe/agent";
import { Icon } from "ewe/ui";

let unsubscribeModelFamiliesChanged: (() => void) | null = null;

interface ProjectSummary {
  id: string;
  name: string;
  workspace_path?: string | null;
}

interface CatalogProfileSummary {
  profileId: string;
  displayName?: string | null;
  available?: boolean;
  authStatus?: string | null;
  availableModels?: Array<{ model_id: string; name: string }>;
}

const EFFORT_OPTIONS = [
  { value: "", title: "Auto (Harness default)" },
  { value: "low", title: "Low" },
  { value: "medium", title: "Medium" },
  { value: "high", title: "High" },
  { value: "max", title: "Max" },
];

const SELECT_STRATEGY_OPTIONS = [
  { value: "first", title: "First (Backend order)" },
  { value: "latest", title: "Latest (Version + date)" },
];

function formatFallbacksText(fallbacks?: FallbackRule[]): string {
  if (!Array.isArray(fallbacks) || fallbacks.length === 0) return "";
  return fallbacks
    .map((rule) => {
      if (typeof rule === "string") return rule;
      if (rule.profile) {
        return rule.effort
          ? `${rule.profile}:${rule.model}@${rule.effort}`
          : `${rule.profile}:${rule.model}`;
      }
      return rule.model;
    })
    .join("\n");
}

function parseFallbacksText(raw: string): FallbackRule[] {
  const lines = raw
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.length > 0);
  const out: FallbackRule[] = [];
  for (const line of lines) {
    // 支持 `profile:model` 或 `profile:model@effort` 跨 profile 简写（避免误拆 `/regex/` 中的冒号）
    if (!line.startsWith("/") && line.includes(":")) {
      const idx = line.indexOf(":");
      const profile = line.slice(0, idx).trim();
      const rest = line.slice(idx + 1).trim();
      if (profile && rest) {
        const atIdx = rest.lastIndexOf("@");
        if (atIdx > 0 && !rest.endsWith("/i") && !rest.endsWith("/")) {
          const model = rest.slice(0, atIdx).trim();
          const effort = rest.slice(atIdx + 1).trim();
          if (model) {
            out.push({ profile, model, ...(effort ? { effort } : {}) });
            continue;
          }
        }
        out.push({ profile, model: rest });
        continue;
      }
    }
    out.push(line);
  }
  return out;
}

export function ModelFamiliesPanel() {
  const colors = theme();

  const scope = signal<"user" | "project">("user");
  const selectedProjectId = signal<string>("");
  const projects = signal<ProjectSummary[]>([]);
  const profiles = signal<CatalogProfileSummary[]>([]);
  const families = signal<ConversationFamilyOption[]>([]);
  const devDefaults = signal(false);
  const settingsPath = signal("");
  const selectedId = signal<string>("default");
  const statusNotice = signal<string | null>(null);
  const errorNotice = signal<string | null>(null);
  const saving = signal(false);

  // 新建自定义家族状态
  const creatingNew = signal(false);
  const newFamilyId = signal("");

  // 删除二次确认状态
  const pendingDeleteId = signal<string | null>(null);

  // 编辑器表单字段与脏标记（避免后台 v1.model_families.changed 冲掉未保存草稿）
  const draftDirty = signal(false);
  const draftProfile = signal<string>("");
  const draftModel = signal<string>("");
  const draftEffort = signal<string>("");
  const draftSelect = signal<"first" | "latest">("first");
  const draftFallbacks = signal<string>("");
  const draftDescription = signal<string>("");
  const draftColor = signal<string>("");
  const draftHidden = signal<boolean>(false);

  const hydrateDraft = (opt: ConversationFamilyOption | undefined) => {
    if (!opt) return;
    draftProfile.set(opt.spec.profile ?? "");
    draftModel.set(opt.spec.model ?? "");
    draftEffort.set(opt.spec.effort ?? "");
    draftSelect.set(opt.spec.select === "latest" ? "latest" : "first");
    draftFallbacks.set(formatFallbacksText(opt.spec.fallbacks));
    draftDescription.set(opt.spec.description ?? "");
    draftColor.set(opt.spec.color ?? "");
    draftHidden.set(Boolean(opt.spec.hidden));
    pendingDeleteId.set(null);
    draftDirty.set(false);
  };

  let disposed = false;

  const loadAll = async (preserveSelection = true, forceHydrate = true) => {
    try {
      const projList = await host.call<ProjectSummary[]>("v1.projects.list", {});
      if (disposed) return;
      if (Array.isArray(projList)) {
        projects.set(projList);
        if (!selectedProjectId() && projList.length > 0) {
          selectedProjectId.set(projList[0].id);
        }
      }
    } catch {}

    try {
      const res = await host.call<any>("v1.model_families.list", {
        ...(scope() === "project" && selectedProjectId()
          ? { projectId: selectedProjectId() }
          : {}),
      });
      if (disposed) return;
      if (Array.isArray(res?.items)) {
        families.set(res.items);
        const cur = preserveSelection
          ? res.items.find((it: ConversationFamilyOption) => it.familyId === selectedId())
          : undefined;
        const picked = cur ?? res.items[0];
        if (picked && !creatingNew()) {
          const selectionChanged = selectedId() !== picked.familyId;
          selectedId.set(picked.familyId);
          if (forceHydrate || selectionChanged || !draftDirty()) {
            hydrateDraft(picked);
          }
        }
      }
      if (Array.isArray(res?.profiles)) {
        profiles.set(res.profiles);
      }
      devDefaults.set(Boolean(res?.devDefaults));
      settingsPath.set(typeof res?.settingsPath === "string" ? res.settingsPath : "");
    } catch (err: any) {
      if (disposed) return;
      errorNotice.set(String(err?.message || err || "Failed to load model families"));
    }
  };

  effect(() => {
    if (unsubscribeModelFamiliesChanged) {
      unsubscribeModelFamiliesChanged();
      unsubscribeModelFamiliesChanged = null;
    }
    disposed = false;
    const off = host.on("v1.model_families.changed", () => {
      if (!disposed) {
        void loadAll(true, false);
      }
    });
    const cleanup = () => {
      disposed = true;
      if (typeof off === "function") off();
      if (unsubscribeModelFamiliesChanged === cleanup) {
        unsubscribeModelFamiliesChanged = null;
      }
    };
    unsubscribeModelFamiliesChanged = cleanup;
    void loadAll(false, true);
    return cleanup;
  });

  const activeItem = () => families().find((f) => f.familyId === selectedId());

  const profileOptions = () => [
    { value: "", title: "Follow current session profile" },
    ...profiles().map((p) => ({
      value: p.profileId,
      title: p.displayName ? `${p.displayName} (${p.profileId})` : p.profileId,
    })),
  ];

  const projectOptions = () =>
    projects().map((p) => ({
      value: p.id,
      title: p.workspace_path ? `${p.name} (${p.workspace_path})` : p.name,
    }));

  const candidateModelsForEditor = () => {
    const targetProf = draftProfile().trim();
    const list = profiles();
    const matched = targetProf
      ? list.find((p) => p.profileId === targetProf)
      : list.find((p) => p.available) ?? list[0];
    return Array.isArray(matched?.availableModels) ? matched.availableModels : [];
  };

  const handleSelectFamily = (opt: ConversationFamilyOption) => {
    creatingNew.set(false);
    errorNotice.set(null);
    statusNotice.set(null);
    selectedId.set(opt.familyId);
    hydrateDraft(opt);
  };

  const handleSave = async () => {
    const id = creatingNew() ? newFamilyId().trim().toLowerCase() : selectedId();
    if (!/^[a-z0-9][a-z0-9_-]{0,31}$/.test(id)) {
      errorNotice.set(
        "Family ID must match ^[a-z0-9][a-z0-9_-]{0,31}$ (lowercase, digits, - or _).",
      );
      return;
    }
    if (scope() === "project" && !selectedProjectId()) {
      errorNotice.set("Please select a project for project-scoped overrides.");
      return;
    }
    saving.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      const spec: ModelFamilySpec = {
        profile: draftProfile().trim() || null,
        model: draftModel().trim() || null,
        effort: draftEffort().trim() || null,
        select: draftSelect(),
        fallbacks: parseFallbacksText(draftFallbacks()),
        hidden: id === "default" ? false : draftHidden(),
        color: draftColor().trim() || null,
        description: draftDescription().trim() || null,
      };
      await host.call("v1.model_families.upsert", {
        scope: scope(),
        ...(scope() === "project" ? { projectId: selectedProjectId() } : {}),
        familyId: id,
        spec,
      });
      creatingNew.set(false);
      draftDirty.set(false);
      selectedId.set(id);
      statusNotice.set(`Saved "${id}" (${scope() === "project" ? "project override" : "global"}).`);
      await loadAll(true, true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Failed to save model family"));
    } finally {
      saving.set(false);
    }
  };

  const handleReset = async () => {
    const id = selectedId();
    saving.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      await host.call("v1.model_families.reset", {
        scope: scope(),
        ...(scope() === "project" ? { projectId: selectedProjectId() } : {}),
        familyId: id,
      });
      draftDirty.set(false);
      statusNotice.set(`Reset "${id}" override.`);
      await loadAll(true, true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Failed to reset model family"));
    } finally {
      saving.set(false);
    }
  };

  const handleConfirmDelete = async () => {
    const id = pendingDeleteId();
    if (!id) return;
    saving.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      const res = await host.call<any>("v1.model_families.delete", {
        scope: scope(),
        ...(scope() === "project" ? { projectId: selectedProjectId() } : {}),
        familyId: id,
      });
      pendingDeleteId.set(null);
      const affected = Array.isArray(res?.affectedBots) ? res.affectedBots : [];
      statusNotice.set(
        affected.length > 0
          ? `Deleted "${id}". Bots (${affected.join(", ")}) will fall back to default.`
          : `Deleted custom family "${id}".`,
      );
      draftDirty.set(false);
      selectedId.set("default");
      await loadAll(true, true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Failed to delete model family"));
    } finally {
      saving.set(false);
    }
  };

  return (
    <View testID="settings-model-families-panel" class="flex-col gap-5">
      <View class="flex-row items-center justify-between gap-3">
        <View class="flex-col gap-0.5">
          <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
            Model Families
          </Text>
          <Text class="text-xs" style={{ color: colors.dim }}>
            Map semantic roles (fast, coding, review…) to profile, exact/regex model, and effort.
          </Text>
        </View>
        <Button
          testID="settings-mf-add-button"
          class="px-3 py-1.5 rounded-lg border flex-row items-center gap-1.5"
          style={{
            backgroundColor: colors.surface,
            borderColor: colors.border,
            color: colors.foreground,
          }}
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => {
            creatingNew.set(true);
            draftDirty.set(true);
            newFamilyId.set("");
            draftProfile.set("");
            draftModel.set("");
            draftEffort.set("medium");
            draftSelect.set("first");
            draftFallbacks.set("");
            draftDescription.set("");
            draftColor.set("#3b82f6");
            draftHidden.set(false);
            errorNotice.set(null);
            statusNotice.set(null);
          }}
        >
          <Icon name="plus" size={13} color={colors.foreground} />
          <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
            Add family
          </Text>
        </Button>
      </View>

      <If when={devDefaults()}>
        <View
          testID="settings-mf-dev-banner"
          class="rounded-lg border px-3 py-2 flex-row items-center gap-2"
          style={{ backgroundColor: colors.surface, borderColor: colors.border }}
        >
          <Icon name="info" size={14} color={colors.accent} />
          <Text class="text-xs flex-1" style={{ color: colors.muted }}>
            {`Dev-defaults mode: edits are saved to ${settingsPath() || "state_dir/dev-settings.json"} and never modify repo defaults/settings.json.`}
          </Text>
        </View>
      </If>

      {/* Scope Switcher */}
      <View class="flex-row flex-wrap items-center gap-2">
        <Button
          testID="settings-mf-scope-user"
          class={
            scope() === "user"
              ? "px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
              : "px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
          }
          style={
            scope() === "user"
              ? {
                  backgroundColor: colors.raised,
                  borderColor: colors.border,
                  color: colors.foreground,
                }
              : { backgroundColor: "transparent", color: colors.muted }
          }
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => {
            scope.set("user");
            void loadAll(true);
          }}
        >
          <Text
            class="text-xs font-medium"
            style={{ color: scope() === "user" ? colors.foreground : colors.muted }}
          >
            Global (User)
          </Text>
        </Button>
        <Button
          testID="settings-mf-scope-project"
          class={
            scope() === "project"
              ? "px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
              : "px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
          }
          style={
            scope() === "project"
              ? {
                  backgroundColor: colors.raised,
                  borderColor: colors.border,
                  color: colors.foreground,
                }
              : { backgroundColor: "transparent", color: colors.muted }
          }
          hoverStyle={{ backgroundColor: colors.hover }}
          onPress={() => {
            scope.set("project");
            void loadAll(true);
          }}
        >
          <Text
            class="text-xs font-medium"
            style={{ color: scope() === "project" ? colors.foreground : colors.muted }}
          >
            Project Override
          </Text>
        </Button>
        <If when={scope() === "project"}>
          <If
            when={projectOptions().length > 0}
            else={
              <Text class="text-xs" style={{ color: colors.dim }}>
                No projects registered yet.
              </Text>
            }
          >
            <Select
              testID="settings-mf-project-select"
              items={projectOptions()}
              value={selectedProjectId()}
              placeholder="Choose project"
              onChange={(e) => {
                if (e.value) {
                  selectedProjectId.set(e.value);
                  void loadAll(true);
                }
              }}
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
                      color: selectedProjectId() ? colors.foreground : colors.muted,
                    }}
                  >
                    {projectOptions().find((item) => item.value === selectedProjectId())?.title ||
                      "Choose project"}
                  </Text>
                  <Icon name="chevronDown" size={13} color={colors.dim} />
                </View>
              }
            />
          </If>
        </If>
      </View>

      {/* Family Chips / Cards Selector */}
      <View class="flex-col gap-1.5" testID="settings-mf-list">
        <Each of={families()} key={(f) => f.familyId}>
          {(item) => {
            const isSelected = () => !creatingNew() && selectedId() === item().familyId;
            return (
              <Button
                testID={`settings-mf-row-${item().familyId}`}
                class="w-full rounded-lg border px-3 py-2 flex-row items-center justify-between gap-2"
                style={{
                  backgroundColor: isSelected() ? colors.hover : colors.surface,
                  borderColor: isSelected() ? colors.accent : colors.border,
                  color: colors.muted,
                  opacity: item().hidden ? 0.65 : 1,
                }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => handleSelectFamily(item())}
              >
                <View class="flex-1 flex-col gap-0.5" style={{ minWidth: 0 }}>
                  <View class="flex-row items-center gap-2">
                    <If when={Boolean(item().color)}>
                      <View
                        class="rounded-full"
                        style={{
                          width: 8,
                          height: 8,
                          backgroundColor: item().color || colors.accent,
                        }}
                      />
                    </If>
                    <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                      {item().name}
                    </Text>
                    <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                      {item().familyId}
                    </Text>
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.muted }}>
                      {`[${item().source}]`}
                    </Text>
                    <If when={item().hidden}>
                      <Text class="font-mono" style={{ fontSize: 10, color: colors.working }}>
                        hidden
                      </Text>
                    </If>
                  </View>
                  <Text
                    class="text-xs"
                    style={{
                      color: item().error ? colors.blocked : colors.muted,
                      numberOfLines: 1,
                    }}
                  >
                    {item().error
                      ? item().error || ""
                      : [
                          item().resolvedModelName || item().resolvedModelId || "Harness default",
                          item().resolvedProfileId || item().profile,
                          item().effort,
                          item().usedByBots.length > 0
                            ? `Bots: ${item().usedByBots.join(", ")}`
                            : null,
                        ]
                          .filter(Boolean)
                          .join(" · ")}
                  </Text>
                </View>
                <Icon
                  name={item().available ? "checkCircle" : "alertTriangle"}
                  size={14}
                  color={item().available ? colors.done : colors.blocked}
                />
              </Button>
            );
          }}
        </Each>
      </View>

      {/* Editor Card */}
      <View
        testID="settings-mf-editor"
        class="rounded-xl border p-4 flex-col gap-3.5"
        style={{ backgroundColor: colors.surface, borderColor: colors.border }}
      >
        <View class="flex-row items-center justify-between">
          <Text class="text-sm font-semibold" style={{ color: colors.foreground }}>
            {creatingNew() ? "New custom family" : `Edit "${selectedId()}"`}
          </Text>
          <If when={!creatingNew() && activeItem() && activeItem()!.usedByBots.length > 0}>
            <Text class="text-xs" style={{ color: colors.muted }}>
              {`Used by: ${activeItem()!.usedByBots.join(", ")}`}
            </Text>
          </If>
        </View>

        <If when={creatingNew()}>
          <View class="flex-col gap-1">
            <Text class="text-xs" style={{ color: colors.muted }}>
              Family ID (lowercase letters, digits, - or _)
            </Text>
            <Input
              testID="settings-mf-new-id"
              value={newFamilyId()}
              placeholder="e.g. deep-think"
              class="w-full px-3 py-2 rounded-lg border text-sm"
              style={{
                backgroundColor: colors.input,
                borderColor: colors.border,
                color: colors.foreground,
                placeholderColor: colors.dim,
              }}
              onChange={(e) => {
                draftDirty.set(true);
                newFamilyId.set(e.value);
              }}
            />
          </View>
        </If>

        <View class="flex-row gap-3">
          <View class="flex-1 flex-col gap-1">
            <Text class="text-xs" style={{ color: colors.muted }}>
              Target profile
            </Text>
            <Select
              testID="settings-mf-profile-select"
              items={profileOptions()}
              value={draftProfile()}
              onChange={(e) => {
                draftDirty.set(true);
                draftProfile.set(e.value ?? "");
              }}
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
                      color: draftProfile() ? colors.foreground : colors.muted,
                    }}
                  >
                    {profileOptions().find((item) => item.value === draftProfile())?.title ||
                      "Select"}
                  </Text>
                  <Icon name="chevronDown" size={13} color={colors.dim} />
                </View>
              }
            />
          </View>
          <View class="flex-1 flex-col gap-1">
            <Text class="text-xs" style={{ color: colors.muted }}>
              Effort
            </Text>
            <Select
              testID="settings-mf-effort-select"
              items={EFFORT_OPTIONS}
              value={draftEffort()}
              onChange={(e) => {
                draftDirty.set(true);
                draftEffort.set(e.value ?? "");
              }}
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
                      color: draftEffort() ? colors.foreground : colors.muted,
                    }}
                  >
                    {EFFORT_OPTIONS.find((item) => item.value === draftEffort())?.title ||
                      "Select"}
                  </Text>
                  <Icon name="chevronDown" size={13} color={colors.dim} />
                </View>
              }
            />
          </View>
        </View>

        <View class="flex-col gap-1.5">
          <Text class="text-xs" style={{ color: colors.muted }}>
            Model (exact model_id or /regex/i)
          </Text>
          <Input
            testID="settings-mf-model-input"
            value={draftModel()}
            placeholder="e.g. /claude-sonnet-4|gpt-5/i or gpt-5.3-codex"
            class="w-full px-3 py-2 rounded-lg border text-sm font-mono"
            style={{
              backgroundColor: colors.input,
              borderColor: colors.border,
              color: colors.foreground,
              placeholderColor: colors.dim,
            }}
            onChange={(e) => {
              draftDirty.set(true);
              draftModel.set(e.value);
            }}
          />
          <If when={candidateModelsForEditor().length > 0}>
            <View class="flex-row flex-wrap gap-1.5 pt-0.5">
              {candidateModelsForEditor()
                .slice(0, 6)
                .map((m) => (
                  <Button
                    class="px-2 py-0.5 rounded-md border"
                    style={{
                      backgroundColor: colors.background,
                      borderColor: colors.border,
                      color: colors.muted,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => {
                      draftDirty.set(true);
                      draftModel.set(m.model_id);
                    }}
                  >
                    <Text class="font-mono" style={{ fontSize: 10.5, color: colors.muted }}>
                      {m.model_id}
                    </Text>
                  </Button>
                ))}
            </View>
          </If>
        </View>

        <View class="flex-row gap-3">
          <View class="flex-1 flex-col gap-1">
            <Text class="text-xs" style={{ color: colors.muted }}>
              Multi-match selection
            </Text>
            <Select
              testID="settings-mf-select-strategy"
              items={SELECT_STRATEGY_OPTIONS}
              value={draftSelect()}
              onChange={(e) => {
                draftDirty.set(true);
                draftSelect.set(e.value === "latest" ? "latest" : "first");
              }}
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
                      color: draftSelect() ? colors.foreground : colors.muted,
                    }}
                  >
                    {SELECT_STRATEGY_OPTIONS.find((item) => item.value === draftSelect())?.title ||
                      "Select"}
                  </Text>
                  <Icon name="chevronDown" size={13} color={colors.dim} />
                </View>
              }
            />
          </View>
          <View class="flex-1 flex-col gap-1">
            <Text class="text-xs" style={{ color: colors.muted }}>
              Badge color (optional hex)
            </Text>
            <Input
              testID="settings-mf-color-input"
              value={draftColor()}
              placeholder="#3b82f6"
              class="w-full px-3 py-1.5 rounded-lg border text-xs font-mono"
              style={{
                backgroundColor: colors.input,
                borderColor: colors.border,
                color: colors.foreground,
                placeholderColor: colors.dim,
              }}
              onChange={(e) => {
                draftDirty.set(true);
                draftColor.set(e.value);
              }}
            />
          </View>
        </View>

        <View class="flex-col gap-1">
          <Text class="text-xs" style={{ color: colors.muted }}>
            Fallbacks (one per line; supports /regex/i or profile:model)
          </Text>
          <Input
            testID="settings-mf-fallbacks-input"
            multiline
            value={draftFallbacks()}
            placeholder={"/sonnet/i\nclaude-code-acp:/sonnet/i"}
            class="w-full px-3 py-2 rounded-lg border text-xs font-mono min-h-16"
            style={{
              backgroundColor: colors.input,
              borderColor: colors.border,
              color: colors.foreground,
              placeholderColor: colors.dim,
            }}
            onChange={(e) => {
              draftDirty.set(true);
              draftFallbacks.set(e.value);
            }}
          />
        </View>

        <View class="flex-col gap-1">
          <Text class="text-xs" style={{ color: colors.muted }}>
            Description (shown as subtitle in conversation picker)
          </Text>
          <Input
            testID="settings-mf-description-input"
            value={draftDescription()}
            placeholder="Most efficient for simpler tasks"
            class="w-full px-3 py-2 rounded-lg border text-xs"
            style={{
              backgroundColor: colors.input,
              borderColor: colors.border,
              color: colors.foreground,
              placeholderColor: colors.dim,
            }}
            onChange={(e) => {
              draftDirty.set(true);
              draftDescription.set(e.value);
            }}
          />
        </View>

        <If when={!creatingNew() && selectedId() !== "default"}>
          <View class="flex-row items-center justify-between pt-1">
            <View class="flex-col gap-0.5">
              <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                Hide from conversation dropdown
              </Text>
              <Text class="text-xs" style={{ color: colors.dim }}>
                Hidden families can still be resolved when referenced by Bots or subagents.
              </Text>
            </View>
            <Button
              testID="settings-mf-hidden-toggle"
              class={
                draftHidden()
                  ? "px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
                  : "px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
              }
              style={
                draftHidden()
                  ? { backgroundColor: colors.accent, color: colors.accent_foreground }
                  : {
                      backgroundColor: colors.raised,
                      borderColor: colors.border,
                      color: colors.foreground,
                    }
              }
              hoverStyle={
                draftHidden() ? { opacity: 0.9 } : { backgroundColor: colors.hover }
              }
              onPress={() => {
                draftDirty.set(true);
                draftHidden.update((v) => !v);
              }}
            >
              <Text
                class="text-xs font-medium"
                style={{
                  color: draftHidden() ? colors.accent_foreground : colors.foreground,
                }}
              >
                {draftHidden() ? "Hidden" : "Visible"}
              </Text>
            </Button>
          </View>
        </If>

        <If when={Boolean(errorNotice())}>
          <Text
            testID="settings-mf-error"
            class="text-xs"
            style={{ color: colors.blocked }}
          >
            {errorNotice() || ""}
          </Text>
        </If>

        <If when={Boolean(statusNotice())}>
          <Text
            testID="settings-mf-status"
            class="text-xs"
            style={{ color: colors.done }}
          >
            {statusNotice() || ""}
          </Text>
        </If>

        <If when={Boolean(pendingDeleteId())}>
          <View
            testID="settings-mf-delete-confirm"
            class="rounded-lg border p-3 flex-col gap-2"
            style={{ backgroundColor: colors.background, borderColor: colors.blocked }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              {activeItem()?.usedByBots?.length
                ? `Delete "${pendingDeleteId()}"? Bots (${activeItem()!.usedByBots.join(", ")}) still reference it and will fall back to default.`
                : `Confirm deleting custom family "${pendingDeleteId()}"?`}
            </Text>
            <View class="flex-row justify-end gap-2">
              <Button
                class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => pendingDeleteId.set(null)}
              >
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  Cancel
                </Text>
              </Button>
              <Button
                testID="settings-mf-confirm-delete"
                class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
                style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                hoverStyle={{ opacity: 0.9 }}
                onPress={handleConfirmDelete}
              >
                <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                  Confirm Delete
                </Text>
              </Button>
            </View>
          </View>
        </If>

        <View class="flex-row items-center justify-between pt-1">
          <View class="flex-row items-center gap-2">
            <If when={!creatingNew()}>
              <Button
                testID="settings-mf-reset"
                class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                disabled={saving()}
                onPress={handleReset}
              >
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  Reset layer
                </Text>
              </Button>
            </If>
            <If when={!creatingNew() && activeItem() && !activeItem()!.isBuiltin}>
              <Button
                testID="settings-mf-delete"
                class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                disabled={saving()}
                onPress={() => pendingDeleteId.set(selectedId())}
              >
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  Delete
                </Text>
              </Button>
            </If>
          </View>
          <View class="flex-row items-center gap-2">
            <If when={creatingNew()}>
              <Button
                class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => {
                  creatingNew.set(false);
                  hydrateDraft(activeItem());
                }}
              >
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  Cancel
                </Text>
              </Button>
            </If>
            <Button
              testID="settings-mf-save"
              class="px-3 py-1.5 rounded-lg flex-row items-center justify-center gap-1.5"
              style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
              hoverStyle={{ opacity: 0.9 }}
              disabled={saving()}
              onPress={handleSave}
            >
              <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                {saving() ? "Saving…" : "Save"}
              </Text>
            </Button>
          </View>
        </View>
      </View>
    </View>
  );
}
