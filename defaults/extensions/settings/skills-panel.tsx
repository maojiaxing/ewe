import { effect, host, signal, Text, View } from "nsh";
import { Button, Input, Select } from "nsh/base";
import { theme } from "ewe";
import { Icon } from "ewe/ui";

let unsubscribeSkillsChanged: (() => void) | null = null;

interface ProjectSummary {
  id: string;
  name: string;
  workspace_path?: string | null;
}

interface SkillCapabilities {
  hasScripts: boolean;
  hasReferences: boolean;
  hasAssets: boolean;
  allowedTools?: string[];
}

interface SkillRecord {
  id: string;
  name: string;
  description: string;
  version?: string | null;
  license?: string | null;
  compatibility?: string | null;
  argumentHint?: string | null;
  userInvocable: boolean;
  disableModelInvocation: boolean;
  origin: "hub" | "ewe_user" | "agents_user" | "claude_user" | "workspace";
  packageId?: string | null;
  enabled: boolean;
  shadowedBy?: string | null;
  dirPath?: string | null;
  skillMdPath?: string | null;
  capabilities: SkillCapabilities;
  diagnostics?: string[];
  deletable: boolean;
  hubSynced: boolean;
  hubVersion?: number | null;
  scopes?: Array<"chat" | "code" | "ewe">;
}

interface SkillPolicy {
  claudeCompatEnabled: boolean;
  autoCatalogEnabled: boolean;
}

interface SkillInspectResult {
  record: SkillRecord;
  rawContent: string;
  body: string;
  files: string[];
}

type OriginFilter = "all" | "enabled" | "hub" | "ewe_user" | "claude_user" | "workspace";
type ImportMode = "zip_path" | "dir" | "inline";

const ORIGIN_FILTERS: { id: OriginFilter; label: string }[] = [
  { id: "all", label: "All" },
  { id: "enabled", label: "Enabled" },
  { id: "hub", label: "Hub" },
  { id: "ewe_user", label: "Managed" },
  { id: "claude_user", label: "Claude" },
  { id: "workspace", label: "Workspace" },
];

const IMPORT_MODES: { id: ImportMode; label: string }[] = [
  { id: "zip_path", label: "ZIP / .skill" },
  { id: "dir", label: "Folder" },
  { id: "inline", label: "Create New" },
];

function originLabel(origin: SkillRecord["origin"]): string {
  switch (origin) {
    case "hub":
      return "Hub";
    case "ewe_user":
      return "Managed";
    case "agents_user":
      return "User (.agents)";
    case "claude_user":
      return "Claude";
    case "workspace":
      return "Workspace";
  }
}

export function SkillsPanel() {
  const colors = theme();

  const scope = signal<"global" | "project">("global");
  const selectedProjectId = signal<string>("");
  const projects = signal<ProjectSummary[]>([]);
  const skills = signal<SkillRecord[]>([]);
  const policy = signal<SkillPolicy>({
    claudeCompatEnabled: true,
    autoCatalogEnabled: true,
  });
  const managedDir = signal("");
  const hubConnected = signal(false);
  const hubLastSyncedAtMs = signal<number | null>(null);
  const untrustedWorkspaceSkills = signal(false);

  const searchQuery = signal("");
  const originFilter = signal<OriginFilter>("all");
  const selectedId = signal<string | null>(null);
  const inspected = signal<SkillInspectResult | null>(null);
  const inspectLoading = signal(false);

  // 导入 / 新建面板状态
  const showImport = signal(false);
  const importMode = signal<ImportMode>("zip_path");
  const importPath = signal("");
  const importOverwrite = signal(false);
  const inlineName = signal("");
  const inlineDescription = signal("");
  const inlineBody = signal("");

  const busy = signal(false);
  const pendingDeleteId = signal<string | null>(null);
  const statusNotice = signal<string | null>(null);
  const errorNotice = signal<string | null>(null);

  let disposed = false;

  const projectQueryPayload = () =>
    scope() === "project" && selectedProjectId()
      ? { projectId: selectedProjectId() }
      : {};

  const loadInspect = async (id: string) => {
    inspectLoading.set(true);
    try {
      const res = await host.call<SkillInspectResult>("v1.skills.inspect", {
        id,
        ...projectQueryPayload(),
      });
      if (!disposed && selectedId() === id) {
        inspected.set(res);
      }
    } catch (err: any) {
      if (!disposed && selectedId() === id) {
        inspected.set(null);
        errorNotice.set(String(err?.message || err || "Failed to inspect skill"));
      }
    } finally {
      if (!disposed) inspectLoading.set(false);
    }
  };

  const loadAll = async (preserveSelection = true) => {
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
      const res = await host.call<any>("v1.skills.list", projectQueryPayload());
      if (disposed) return;
      const list: SkillRecord[] = Array.isArray(res?.items) ? res.items : [];
      skills.set(list);
      if (res?.policy) {
        policy.set({
          claudeCompatEnabled: Boolean(res.policy.claudeCompatEnabled),
          autoCatalogEnabled: Boolean(res.policy.autoCatalogEnabled),
        });
      }
      managedDir.set(typeof res?.managedDir === "string" ? res.managedDir : "");
      hubConnected.set(Boolean(res?.hubConnected));
      hubLastSyncedAtMs.set(
        typeof res?.hubLastSyncedAtMs === "number" ? res.hubLastSyncedAtMs : null,
      );
      untrustedWorkspaceSkills.set(Boolean(res?.untrustedWorkspaceSkills));

      const cur = selectedId();
      if (preserveSelection && cur && list.some((it) => it.id === cur)) {
        void loadInspect(cur);
      } else if (!preserveSelection || (cur && !list.some((it) => it.id === cur))) {
        selectedId.set(null);
        inspected.set(null);
      }
    } catch (err: any) {
      if (disposed) return;
      errorNotice.set(String(err?.message || err || "Failed to load skills"));
    }
  };

  effect(() => {
    if (unsubscribeSkillsChanged) {
      unsubscribeSkillsChanged();
      unsubscribeSkillsChanged = null;
    }
    disposed = false;
    const off = host.on("v1.skills.changed", () => {
      if (!disposed) void loadAll(true);
    });
    const cleanup = () => {
      disposed = true;
      if (typeof off === "function") off();
      if (unsubscribeSkillsChanged === cleanup) {
        unsubscribeSkillsChanged = null;
      }
    };
    unsubscribeSkillsChanged = cleanup;
    void loadAll(false);
    return cleanup;
  });

  const filteredSkills = () => {
    const q = searchQuery().trim().toLowerCase();
    const filter = originFilter();
    return skills().filter((s) => {
      if (filter === "enabled" && !s.enabled) return false;
      if (filter === "hub" && s.origin !== "hub" && !s.hubSynced) return false;
      if (filter === "ewe_user" && s.origin !== "ewe_user" && s.origin !== "agents_user") {
        return false;
      }
      if (filter === "claude_user" && s.origin !== "claude_user") return false;
      if (filter === "workspace" && s.origin !== "workspace") return false;
      if (!q) return true;
      return (
        s.name.toLowerCase().includes(q) ||
        s.description.toLowerCase().includes(q) ||
        originLabel(s.origin).toLowerCase().includes(q)
      );
    });
  };

  const projectOptions = () =>
    projects().map((p) => ({
      value: p.id,
      title: p.workspace_path ? `${p.name} (${p.workspace_path})` : p.name,
    }));

  const handleToggleSkill = async (rec: SkillRecord) => {
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      await host.call("v1.skills.set_enabled", {
        id: rec.id,
        enabled: !rec.enabled,
        ...projectQueryPayload(),
      });
      await loadAll(true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Failed to update skill state"));
    }
  };

  const handleToggleSetting = async (
    key: "claudeCompatEnabled" | "autoCatalogEnabled",
    nextVal: boolean,
  ) => {
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      await host.call("v1.skills.set_settings", { [key]: nextVal });
      await loadAll(true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Failed to update skill setting"));
    }
  };

  const handleImportSubmit = async () => {
    busy.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      const mode = importMode();
      let payload: Record<string, unknown>;
      if (mode === "inline") {
        payload = {
          kind: "inline",
          name: inlineName().trim(),
          description: inlineDescription().trim(),
          body: inlineBody(),
          overwrite: importOverwrite(),
        };
      } else {
        payload = {
          kind: mode,
          path: importPath().trim(),
          overwrite: importOverwrite(),
        };
      }
      const res = await host.call<any>("v1.skills.import", payload);
      const importedName = res?.skill?.name ?? "skill";
      statusNotice.set(`Imported "${importedName}" into managed skills.`);
      importPath.set("");
      inlineName.set("");
      inlineDescription.set("");
      inlineBody.set("");
      showImport.set(false);
      await loadAll(false);
      if (res?.skill?.id) {
        selectedId.set(res.skill.id);
        void loadInspect(res.skill.id);
      }
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Import failed"));
    } finally {
      busy.set(false);
    }
  };

  const handleHubSync = async () => {
    busy.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      const res = await host.call<any>("v1.skills.hub_sync", {});
      statusNotice.set(`Synced ${Number(res?.count ?? 0)} skill(s) from Sheepcote Hub.`);
      await loadAll(true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Hub sync failed"));
    } finally {
      busy.set(false);
    }
  };

  const handleHubPublish = async (rec: SkillRecord) => {
    busy.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      const res = await host.call<any>("v1.skills.hub_publish", {
        id: rec.id,
        ...projectQueryPayload(),
      });
      statusNotice.set(
        `Published "${res?.name ?? rec.name}" to Sheepcote Hub${res?.version ? ` (v${res.version})` : ""}.`,
      );
      await loadAll(true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Publish to Hub failed"));
    } finally {
      busy.set(false);
    }
  };

  const handleHubRemove = async (rec: SkillRecord) => {
    busy.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      await host.call("v1.skills.hub_remove", { id: rec.id });
      statusNotice.set(`Removed "${rec.name}" from Sheepcote Hub.`);
      await loadAll(true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Remove from Hub failed"));
    } finally {
      busy.set(false);
    }
  };

  const handleConfirmDelete = async () => {
    const id = pendingDeleteId();
    if (!id) return;
    busy.set(true);
    errorNotice.set(null);
    statusNotice.set(null);
    try {
      await host.call("v1.skills.delete", { id });
      pendingDeleteId.set(null);
      selectedId.set(null);
      inspected.set(null);
      statusNotice.set("Deleted managed skill.");
      await loadAll(false);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Delete failed"));
    } finally {
      busy.set(false);
    }
  };

  const handleToggleScope = async (
    item: SkillRecord,
    targetScope: "chat" | "code" | "ewe",
  ) => {
    const current = new Set<"chat" | "code" | "ewe">(
      Array.isArray(item.scopes) && item.scopes.length > 0
        ? item.scopes
        : ["chat", "code"],
    );
    if (current.has(targetScope)) {
      if (current.size <= 1) return; // keep at least one scope active
      current.delete(targetScope);
    } else {
      current.add(targetScope);
    }
    const nextScopes = Array.from(current);
    try {
      await host.call("v1.skills.set_scopes", {
        id: item.id,
        scopes: nextScopes,
      });
      statusNotice.set(`已更新 ${item.name} 适用范围：${nextScopes.join(", ")}`);
      await loadAll(true);
    } catch (err: any) {
      errorNotice.set(String(err?.message || err || "Failed to update skill scopes"));
    }
  };

  const renderToggle = (checked: boolean, onToggle: () => void, testID: string) => (
    <Button
      testID={testID}
      class="flex-row items-center rounded-full"
      style={{
        color: colors.muted,
        width: 38,
        height: 20,
        padding: 2.5,
        justifyContent: checked ? "flex-end" : "flex-start",
        backgroundColor: checked ? colors.accent : colors.input,
      }}
      hoverStyle={{ backgroundColor: colors.hover, opacity: 0.92 }}
      onPress={onToggle}
    >
      <View
        class="rounded-full"
        style={{
          width: 15,
          height: 15,
          backgroundColor: colors.accent_foreground,
        }}
      />
    </Button>
  );

  const activeRecord = () => skills().find((s) => s.id === selectedId()) ?? null;

  return (
    <View testID="settings-skills-panel" class="flex-col gap-5">
      {/* Header */}
      <View class="flex-row items-center justify-between gap-3">
        <View class="flex-1 flex-col gap-0.5">
          <Text class="text-base font-semibold" style={{ color: colors.foreground }}>
            Skills
          </Text>
          <Text class="text-xs" style={{ color: colors.dim }}>
            Manage reusable SKILL.md workflows across ewe, Claude compat, workspaces, and Sheepcote Hub.
          </Text>
        </View>
        <View class="flex-row items-center gap-2">
          <Button
            testID="settings-skills-hub-sync"
            class="px-3 py-1.5 rounded-lg border flex-row items-center gap-1.5"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
              color: colors.foreground,
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            disabled={busy()}
            onPress={() => void handleHubSync()}
          >
            <Icon name="refreshCw" size={13} color={hubConnected() ? colors.done : colors.muted} />
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Sync Hub
            </Text>
          </Button>
          <Button
            testID="settings-skills-import-toggle"
            class="px-3 py-1.5 rounded-lg border flex-row items-center gap-1.5"
            style={{
              backgroundColor: showImport() ? colors.raised : colors.surface,
              borderColor: showImport() ? colors.accent : colors.border,
              color: colors.foreground,
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => {
              showImport.set(!showImport());
              errorNotice.set(null);
              statusNotice.set(null);
            }}
          >
            <Icon name="plus" size={13} color={colors.foreground} />
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Import / New
            </Text>
          </Button>
        </View>
      </View>

      {/* Scope & Global Skill Settings */}
      <View
        class="rounded-xl border p-3.5 flex-col gap-3"
        style={{ backgroundColor: colors.surface, borderColor: colors.border }}
      >
        <View class="flex-row items-center justify-between gap-3">
          <View class="flex-row items-center gap-1.5">
            <Button
              testID="settings-skills-scope-global"
              class="px-2.5 py-1 rounded-md"
              style={{
                backgroundColor: scope() === "global" ? colors.raised : "transparent",
                color: colors.muted,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => {
                scope.set("global");
                void loadAll(true);
              }}
            >
              <Text
                class="text-xs font-medium"
                style={{ color: scope() === "global" ? colors.foreground : colors.muted }}
              >
                Global
              </Text>
            </Button>
            <Button
              testID="settings-skills-scope-project"
              class="px-2.5 py-1 rounded-md"
              style={{
                backgroundColor: scope() === "project" ? colors.raised : "transparent",
                color: colors.muted,
              }}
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
                Project override
              </Text>
            </Button>
          </View>
          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
            {hubConnected()
              ? "Hub connected"
              : hubLastSyncedAtMs()
                ? "Hub mirror (offline)"
                : "Local mode"}
          </Text>
        </View>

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
              testID="settings-skills-project-select"
              items={projectOptions()}
              value={selectedProjectId()}
              onChange={(e) => {
                selectedProjectId.set(e.value ?? "");
                void loadAll(true);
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
                      "Select"}
                  </Text>
                  <Icon name="chevronDown" size={13} color={colors.dim} />
                </View>
              }
            />
          </If>
        </If>

        <View style={{ height: 1, backgroundColor: colors.border }} />

        <View class="flex-row items-center justify-between gap-4">
          <View class="flex-1 flex-col gap-0.5">
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Claude Desktop / Claude Code compatibility (read-only)
            </Text>
            <Text class="text-xs" style={{ color: colors.dim }}>
              Discover ~/.claude/skills and trusted .claude/skills without modifying external files.
            </Text>
          </View>
          {renderToggle(
            policy().claudeCompatEnabled,
            () => void handleToggleSetting("claudeCompatEnabled", !policy().claudeCompatEnabled),
            "settings-skills-claude-compat",
          )}
        </View>

        <View class="flex-row items-center justify-between gap-4">
          <View class="flex-1 flex-col gap-0.5">
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Auto-discover L1 skill catalog
            </Text>
            <Text class="text-xs" style={{ color: colors.dim }}>
              Provide compact skill metadata to non-native agent backends (auto-deduplicated for Claude).
            </Text>
          </View>
          {renderToggle(
            policy().autoCatalogEnabled,
            () => void handleToggleSetting("autoCatalogEnabled", !policy().autoCatalogEnabled),
            "settings-skills-auto-catalog",
          )}
        </View>
      </View>

      {/* Untrusted Workspace Banner */}
      <If when={untrustedWorkspaceSkills()}>
        <View
          testID="settings-skills-untrusted-banner"
          class="rounded-xl border px-3.5 py-2.5 flex-row items-center gap-2.5"
          style={{ backgroundColor: colors.surface, borderColor: colors.working }}
        >
          <Icon name="alertTriangle" size={15} color={colors.working} />
          <View class="flex-1 flex-col gap-0.5">
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              Workspace skills pending trust approval
            </Text>
            <Text class="text-xs" style={{ color: colors.muted }}>
              Approve this workspace in the trusted approval prompt to load its .agents/skills or .claude/skills.
            </Text>
          </View>
        </View>
      </If>

      {/* Import / Create Drawer */}
      <If when={showImport()}>
        <View
          testID="settings-skills-import-card"
          class="rounded-xl border p-4 flex-col gap-3"
          style={{ backgroundColor: colors.surface, borderColor: colors.accent }}
        >
          <View class="flex-row items-center justify-between gap-2">
            <Text class="text-sm font-semibold" style={{ color: colors.foreground }}>
              Import or Create Skill
            </Text>
            <View class="flex-row items-center gap-1">
              {IMPORT_MODES.map((m) => (
                <Button
                  testID={`settings-skills-import-mode-${m.id}`}
                  class="px-2.5 py-1 rounded-md"
                  style={{
                    backgroundColor: importMode() === m.id ? colors.raised : "transparent",
                    color: colors.muted,
                  }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => importMode.set(m.id)}
                >
                  <Text
                    class="text-xs"
                    style={{ color: importMode() === m.id ? colors.foreground : colors.muted }}
                  >
                    {m.label}
                  </Text>
                </Button>
              ))}
            </View>
          </View>

          <If when={importMode() !== "inline"}>
            <View class="flex-col gap-1">
              <Text class="text-xs" style={{ color: colors.muted }}>
                {importMode() === "zip_path"
                  ? "Local path to a Claude Desktop .zip / .skill archive (<skill-name>/SKILL.md)"
                  : "Local path to a skill directory containing SKILL.md"}
              </Text>
              <Input
                testID="settings-skills-import-path"
                value={importPath()}
                placeholder={
                  importMode() === "zip_path"
                    ? "/path/to/my-skill.zip"
                    : "/path/to/my-skill"
                }
                class="w-full px-3 py-2 rounded-lg border text-xs font-mono"
                style={{
                  backgroundColor: colors.input,
                  borderColor: colors.border,
                  color: colors.foreground,
                  placeholderColor: colors.dim,
                }}
                onChange={(e) => importPath.set(e.value)}
              />
            </View>
          </If>

          <If when={importMode() === "inline"}>
            <View class="flex-col gap-2.5">
              <View class="flex-col gap-1">
                <Text class="text-xs" style={{ color: colors.muted }}>
                  Name (lowercase letters, digits, hyphens)
                </Text>
                <Input
                  testID="settings-skills-inline-name"
                  value={inlineName()}
                  placeholder="e.g. release-checklist"
                  class="w-full px-3 py-1.5 rounded-lg border text-xs font-mono"
                  style={{
                    backgroundColor: colors.input,
                    borderColor: colors.border,
                    color: colors.foreground,
                    placeholderColor: colors.dim,
                  }}
                  onChange={(e) => inlineName.set(e.value)}
                />
              </View>
              <View class="flex-col gap-1">
                <Text class="text-xs" style={{ color: colors.muted }}>
                  Description (when the agent should use this skill)
                </Text>
                <Input
                  testID="settings-skills-inline-desc"
                  value={inlineDescription()}
                  placeholder="Use when preparing a release or verifying changelog entries."
                  class="w-full px-3 py-1.5 rounded-lg border text-xs"
                  style={{
                    backgroundColor: colors.input,
                    borderColor: colors.border,
                    color: colors.foreground,
                    placeholderColor: colors.dim,
                  }}
                  onChange={(e) => inlineDescription.set(e.value)}
                />
              </View>
              <View class="flex-col gap-1">
                <Text class="text-xs" style={{ color: colors.muted }}>
                  Instructions (Markdown body)
                </Text>
                <Input
                  testID="settings-skills-inline-body"
                  multiline
                  value={inlineBody()}
                  placeholder={"# Steps\n1. Check git status\n2. Run tests"}
                  class="w-full px-3 py-2 rounded-lg border text-xs font-mono min-h-20"
                  style={{
                    backgroundColor: colors.input,
                    borderColor: colors.border,
                    color: colors.foreground,
                    placeholderColor: colors.dim,
                  }}
                  onChange={(e) => inlineBody.set(e.value)}
                />
              </View>
            </View>
          </If>

          <View class="flex-row items-center justify-between gap-3">
            <Button
              class="flex-row items-center gap-2 px-1 py-1"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => importOverwrite.set(!importOverwrite())}
            >
              <Icon
                name={importOverwrite() ? "checkSquare" : "square"}
                size={14}
                color={importOverwrite() ? colors.accent : colors.muted}
              />
              <Text class="text-xs" style={{ color: colors.muted }}>
                Overwrite if same name exists
              </Text>
            </Button>
            <View class="flex-row items-center gap-2">
              <Button
                class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => showImport.set(false)}
              >
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  Cancel
                </Text>
              </Button>
              <Button
                testID="settings-skills-import-submit"
                class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                style={{
                  backgroundColor: colors.raised,
                  borderColor: colors.border,
                  color: colors.foreground,
                }}
                hoverStyle={{ backgroundColor: colors.hover }}
                disabled={busy()}
                onPress={() => void handleImportSubmit()}
              >
                <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                  {busy() ? "Working..." : importMode() === "inline" ? "Create" : "Import"}
                </Text>
              </Button>
            </View>
          </View>
        </View>
      </If>

      {/* Notices */}
      <If when={Boolean(errorNotice())}>
        <View
          testID="settings-skills-error"
          class="rounded-lg border px-3 py-2"
          style={{ backgroundColor: colors.surface, borderColor: colors.blocked }}
        >
          <Text class="text-xs" style={{ color: colors.blocked }}>
            {errorNotice() || ""}
          </Text>
        </View>
      </If>

      <If when={Boolean(statusNotice())}>
        <View
          testID="settings-skills-status"
          class="rounded-lg border px-3 py-2"
          style={{ backgroundColor: colors.surface, borderColor: colors.done }}
        >
          <Text class="text-xs" style={{ color: colors.done }}>
            {statusNotice() || ""}
          </Text>
        </View>
      </If>

      {/* Search & Origin Filters */}
      <View class="flex-col gap-2">
        <Input
          testID="settings-skills-search"
          value={searchQuery()}
          placeholder="Search skills by name, description, or source..."
          class="w-full px-3 py-1.5 rounded-lg border text-xs"
          style={{
            backgroundColor: colors.input,
            borderColor: colors.border,
            color: colors.foreground,
            placeholderColor: colors.dim,
          }}
          onChange={(e) => searchQuery.set(e.value)}
        />
        <View class="flex-row items-center gap-1.5 flex-wrap">
          {ORIGIN_FILTERS.map((f) => (
            <Button
              testID={`settings-skills-filter-${f.id}`}
              class="px-2.5 py-1 rounded-md border"
              style={{
                backgroundColor: originFilter() === f.id ? colors.raised : "transparent",
                borderColor: originFilter() === f.id ? colors.accent : colors.border,
                color: colors.muted,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => originFilter.set(f.id)}
            >
              <Text
                class="text-xs"
                style={{ color: originFilter() === f.id ? colors.foreground : colors.muted }}
              >
                {f.label}
              </Text>
            </Button>
          ))}
        </View>
      </View>

      {/* Skills List */}
      <View testID="settings-skills-list" class="flex-col gap-1.5">
        <If
          when={filteredSkills().length > 0}
          else={
            <View
              class="rounded-xl border px-4 py-6 items-center justify-center"
              style={{ backgroundColor: colors.surface, borderColor: colors.border }}
            >
              <Text class="text-xs" style={{ color: colors.dim }}>
                No skills matched. Import a .zip / folder or create a new SKILL.md above.
              </Text>
            </View>
          }
        >
          <Each of={filteredSkills()} key={(s) => s.id}>
            {(item) => {
              const isSelected = () => selectedId() === item().id;
              return (
                <View
                  testID={`settings-skill-row-${item().name}`}
                  class="rounded-lg border px-3 py-2.5 flex-row items-center justify-between gap-3"
                  style={{
                    backgroundColor: isSelected() ? colors.hover : colors.surface,
                    borderColor: isSelected() ? colors.accent : colors.border,
                    opacity: item().enabled ? 1 : 0.65,
                  }}
                >
                  <Button
                    class="flex-1 flex-col items-start gap-0.5"
                    style={{
                      backgroundColor: "transparent",
                      color: colors.muted,
                      minWidth: 0,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => {
                      pendingDeleteId.set(null);
                      if (selectedId() === item().id) {
                        selectedId.set(null);
                        inspected.set(null);
                      } else {
                        selectedId.set(item().id);
                        void loadInspect(item().id);
                      }
                    }}
                  >
                    <View class="flex-row items-center gap-1.5 flex-wrap">
                      <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                        {item().name}
                      </Text>
                      <Text
                        class="font-mono px-1.5 py-0.5 rounded"
                        style={{
                          fontSize: 10,
                          color: colors.muted,
                          backgroundColor: colors.raised,
                        }}
                      >
                        {originLabel(item().origin)}
                      </Text>
                      <If when={Boolean(item().version)}>
                        <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                          {`v${item().version}`}
                        </Text>
                      </If>
                      <If when={item().capabilities.hasScripts}>
                        <Text
                          class="font-mono px-1.5 py-0.5 rounded"
                          style={{
                            fontSize: 10,
                            color: colors.working,
                            backgroundColor: colors.raised,
                          }}
                        >
                          Scripts
                        </Text>
                      </If>
                      <If when={item().hubSynced && item().origin !== "hub"}>
                        <Text
                          class="font-mono px-1.5 py-0.5 rounded"
                          style={{
                            fontSize: 10,
                            color: colors.done,
                            backgroundColor: colors.raised,
                          }}
                        >
                          Hub
                        </Text>
                      </If>
                      <If when={Boolean(item().shadowedBy)}>
                        <Text class="font-mono" style={{ fontSize: 10, color: colors.working }}>
                          {`shadowed by ${item().shadowedBy}`}
                        </Text>
                      </If>
                    </View>
                    <Text
                      class="text-xs"
                      style={{ color: colors.muted, numberOfLines: 1 }}
                    >
                      {item().description || "No description"}
                    </Text>
                  </Button>

                  {/* Mode scope multi-select chips (persisted in skills-policy.json) */}
                  <View class="flex-row items-center gap-1">
                    {(
                      [
                        { id: "chat", label: "Chat" },
                        { id: "code", label: "Code" },
                        { id: "ewe", label: "@ewe" },
                      ] as const
                    ).map((sc) => {
                      const active = () =>
                        (item().scopes ?? ["chat", "code"]).includes(sc.id);
                      return (
                        <Button
                          testID={`settings-skill-scope-${item().name}-${sc.id}`}
                          class="px-1.5 py-0.5 rounded border"
                          style={{
                            backgroundColor: active() ? colors.selected : "transparent",
                            borderColor: active() ? colors.accent : colors.border,
                            color: colors.muted,
                          }}
                          hoverStyle={{ backgroundColor: colors.hover }}
                          onPress={() => void handleToggleScope(item(), sc.id)}
                        >
                          <Text
                            class="font-mono"
                            style={{
                              fontSize: 9.5,
                              color: active() ? colors.foreground : colors.dim,
                            }}
                          >
                            {sc.label}
                          </Text>
                        </Button>
                      );
                    })}
                  </View>

                  {renderToggle(
                    item().enabled,
                    () => void handleToggleSkill(item()),
                    `settings-skill-toggle-${item().name}`,
                  )}
                </View>
              );
            }}
          </Each>
        </If>
      </View>

      {/* Inspector Card */}
      <If when={Boolean(activeRecord())}>
        <View
          testID="settings-skill-inspector"
          class="rounded-xl border p-4 flex-col gap-3"
          style={{ backgroundColor: colors.surface, borderColor: colors.border }}
        >
          <View class="flex-row items-center justify-between gap-2">
            <View class="flex-col gap-0.5">
              <Text class="text-sm font-semibold" style={{ color: colors.foreground }}>
                {activeRecord()?.name ?? ""}
              </Text>
              <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
                {activeRecord()?.skillMdPath || `hub://${activeRecord()?.name ?? ""}`}
              </Text>
            </View>
            <View class="flex-row items-center gap-2">
              <If when={activeRecord() !== null && activeRecord()!.origin !== "hub"}>
                <Button
                  testID="settings-skill-hub-publish"
                  class="px-2.5 py-1 rounded-md border"
                  style={{
                    backgroundColor: colors.surface,
                    borderColor: colors.border,
                    color: colors.foreground,
                  }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  disabled={busy()}
                  onPress={() => {
                    const rec = activeRecord();
                    if (rec) void handleHubPublish(rec);
                  }}
                >
                  <Text class="text-xs" style={{ color: colors.foreground }}>
                    {activeRecord()?.hubSynced ? "Update Hub" : "Publish to Hub"}
                  </Text>
                </Button>
              </If>
              <If when={Boolean(activeRecord()?.hubSynced)}>
                <Button
                  testID="settings-skill-hub-remove"
                  class="px-2.5 py-1 rounded-md"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  disabled={busy()}
                  onPress={() => {
                    const rec = activeRecord();
                    if (rec) void handleHubRemove(rec);
                  }}
                >
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    Remove Hub Copy
                  </Text>
                </Button>
              </If>
              <If when={Boolean(activeRecord()?.deletable)}>
                <Button
                  testID="settings-skill-delete"
                  class="px-2.5 py-1 rounded-md"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  disabled={busy()}
                  onPress={() => pendingDeleteId.set(activeRecord()?.id ?? null)}
                >
                  <Text class="text-xs" style={{ color: colors.blocked }}>
                    Delete
                  </Text>
                </Button>
              </If>
            </View>
          </View>

          <If when={Boolean(pendingDeleteId())}>
            <View
              class="rounded-lg border px-3 py-2 flex-row items-center justify-between gap-3"
              style={{ backgroundColor: colors.background, borderColor: colors.blocked }}
            >
              <Text class="text-xs" style={{ color: colors.blocked }}>
                Permanently delete this managed skill directory?
              </Text>
              <View class="flex-row items-center gap-2">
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
                  testID="settings-skill-delete-confirm"
                  class="px-2.5 py-1.5 rounded-lg border flex-row items-center justify-center gap-1.5"
                  style={{
                    backgroundColor: colors.raised,
                    borderColor: colors.border,
                    color: colors.foreground,
                  }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => void handleConfirmDelete()}
                >
                  <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                    Confirm Delete
                  </Text>
                </Button>
              </View>
            </View>
          </If>

          <If when={Boolean(activeRecord() && !activeRecord()!.deletable)}>
            <Text class="text-xs" style={{ color: colors.dim }}>
              External or Hub-mirrored source: read-only on disk. Use the toggle to disable in ewe.
            </Text>
          </If>

          <If when={(activeRecord()?.diagnostics?.length ?? 0) > 0}>
            <View
              class="rounded-lg border px-3 py-2 flex-col gap-1"
              style={{ backgroundColor: colors.background, borderColor: colors.working }}
            >
              {(activeRecord()?.diagnostics ?? []).map((msg) => (
                <Text class="text-xs" style={{ color: colors.working }}>
                  {`• ${msg}`}
                </Text>
              ))}
            </View>
          </If>

          <If when={inspectLoading()}>
            <Text class="text-xs" style={{ color: colors.dim }}>
              Loading skill details...
            </Text>
          </If>

          <If when={!inspectLoading() && inspected() !== null}>
            <View class="flex-col gap-2">
              <If when={(inspected()?.files.length ?? 0) > 0}>
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.muted }}>
                  {`Files (${inspected()!.files.length}): ${inspected()!.files.slice(0, 8).join(", ")}${inspected()!.files.length > 8 ? " …" : ""}`}
                </Text>
              </If>
              <View
                class="rounded-lg border p-3"
                style={{ backgroundColor: colors.background, borderColor: colors.border }}
              >
                <Text class="font-mono text-xs" style={{ color: colors.foreground }}>
                  {inspected()?.body
                    ? inspected()!.body.slice(0, 1200) +
                      (inspected()!.body.length > 1200 ? "\n…" : "")
                    : "(Empty SKILL.md body)"}
                </Text>
              </View>
            </View>
          </If>
        </View>
      </If>

      <If when={Boolean(managedDir())}>
        <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
          {`Managed skills directory: ${managedDir()}`}
        </Text>
      </If>
    </View>
  );
}
