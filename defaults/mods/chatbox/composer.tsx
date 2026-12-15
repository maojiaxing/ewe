import { Text, View } from "nsh";
import { theme } from "ewe";
import { Button, Icon, Input, Select } from "ewe/ui";
import type { ChatboxStore } from "./store";

export interface ComposerProps {
  store: ChatboxStore;
  docked: boolean;
}

export function Composer(props: ComposerProps) {
  const colors = theme();
  const s = props.store;

  const machineOptions = () =>
    s.machines().map((m) => ({
      value: m.is_local ? "" : m.machine_id,
      title: m.name || m.machine_id,
    }));

  const agentOptions = () => [
    { value: "", title: "Auto agent" },
    ...s.agentProfiles().map((p) => {
      const label = p.display_name || p.profile_id;
      const suffix = !p.available
        ? " (unavailable)"
        : p.auth_status === "missing_credentials"
          ? " (needs auth)"
          : "";
      return {
        value: p.profile_id,
        title: `${label}${suffix}`,
      };
    }),
  ];

  const folderOptions = () => [
    { value: "", title: "Choose folder" },
    ...s.projects().map((p) => ({
      value: `project:${p.id}`,
      title: p.workspace_path ? `${p.name} (${p.workspace_path})` : p.name,
      group: "Projects",
    })),
    ...s.localDirs().map((d) => ({
      value: `dir:${d.path}`,
      title: d.name,
      group: "Folders",
    })),
  ];

  const currentFolderValue = () => {
    if (s.selectedProjectId()) return `project:${s.selectedProjectId()}`;
    if (s.selectedCwd()) return `dir:${s.selectedCwd()}`;
    return "";
  };

  const modelAndEffortOptions = () => {
    const models = s.availableModels();
    const efforts = s.availableEfforts();
    const curModel = s.selectedModel() ?? "";
    const curEffort = s.selectedEffort() ?? "";

    const modelItems = [
      {
        value: "model:",
        title: `${curModel === "" ? "✓ " : ""}Default model`,
        group: "Models",
      },
      ...models.map((m) => ({
        value: `model:${m.model_id}`,
        title: `${curModel === m.model_id ? "✓ " : ""}${m.name || m.model_id}`,
        group: "Models",
      })),
    ];
    if (curModel && !models.some((m) => m.model_id === curModel)) {
      modelItems.push({
        value: `model:${curModel}`,
        title: `✓ ${curModel}`,
        group: "Models",
      });
    }

    if (efforts.length === 0) return modelItems;

    const effortItems = efforts.map((e) => ({
      value: `effort:${e.value}`,
      title: `${curEffort === e.value ? "✓ " : ""}${e.name || e.value}`,
      group: "Effort",
    }));

    return [...modelItems, ...effortItems];
  };

  const modelAndEffortLabel = () => {
    const curModel = s.selectedModel();
    const matchedModel = s.availableModels().find((m) => m.model_id === curModel);
    const modelName = curModel ? matchedModel?.name || curModel : "Default model";
    const curEffort = s.selectedEffort();
    const matchedEffort = s.availableEfforts().find((e) => e.value === curEffort);
    const effortName = curEffort ? matchedEffort?.name || curEffort : "";
    return effortName ? `${modelName} · ${effortName}` : modelName;
  };

  const prependSlash = () => {
    const cur = s.draft();
    if (!cur.startsWith("/")) s.draft.set(`/${cur}`);
  };

  const isAuto = () => s.permissionMode() === "auto";

  return (
    <View class="flex-col w-full gap-1.5">
      {props.docked ? (
        <View
          class="flex-row items-center rounded-xl border px-2.5 py-2 gap-2"
          style={{
            backgroundColor: colors.raised,
            borderColor: colors.border,
          }}
        >
          <Button variant="icon" onPress={prependSlash}>
            <Icon name="plus" size={16} color={colors.muted} />
          </Button>
          <Input
            multiline
            autoFocus
            value={s.draft()}
            placeholder="Type / for commands"
            onChangeText={(t: string) => s.draft.set(t)}
            onSubmit={s.sendMessage}
            class="flex-1 text-sm py-0.5"
            style={{
              backgroundColor: "transparent",
              borderColor: "transparent",
              borderWidth: 0,
              color: colors.foreground,
            }}
          />
          <If
            when={s.isRunning()}
            else={
              <Button
                variant="accent"
                class="w-7 h-7 rounded-lg flex-row items-center justify-center"
                style={{ opacity: s.draft().trim().length > 0 ? 1 : 0.45 }}
                onPress={s.sendMessage}
              >
                <Icon name="arrowUp" size={16} color={colors.accent_foreground} />
              </Button>
            }
          >
            <Button
              variant="accent"
              class="w-7 h-7 rounded-lg flex-row items-center justify-center"
              onPress={s.cancelTurn}
            >
              <Icon name="stop" size={13} color={colors.accent_foreground} />
            </Button>
          </If>
        </View>
      ) : (
        <View
          class="flex-col rounded-2xl border p-3.5 gap-2.5"
          style={{
            backgroundColor: colors.raised,
            borderColor: colors.border,
          }}
        >
          <Input
            multiline
            autoFocus
            value={s.draft()}
            placeholder="How can I help you today? (@bot to mention)"
            onChangeText={(t: string) => s.draft.set(t)}
            onSubmit={s.sendMessage}
            class="w-full text-sm min-h-11"
            style={{
              backgroundColor: "transparent",
              borderColor: "transparent",
              borderWidth: 0,
              color: colors.foreground,
            }}
          />
          <View class="flex-row items-center justify-between">
            <Button variant="icon" onPress={prependSlash}>
              <Icon name="plus" size={16} color={colors.muted} />
            </Button>
            <If
              when={s.isRunning()}
              else={
                <Button
                  variant="accent"
                  class="w-8 h-8 rounded-lg flex-row items-center justify-center"
                  style={{ opacity: s.draft().trim().length > 0 ? 1 : 0.45 }}
                  onPress={s.sendMessage}
                >
                  <Icon name="arrowUp" size={16} color={colors.accent_foreground} />
                </Button>
              }
            >
              <Button
                variant="accent"
                class="w-8 h-8 rounded-lg flex-row items-center justify-center"
                onPress={s.cancelTurn}
              >
                <Icon name="stop" size={13} color={colors.accent_foreground} />
              </Button>
            </If>
          </View>
        </View>
      )}

      <View class="flex-row items-center justify-between px-1 pt-0.5 gap-2">
        <View class="flex-row items-center gap-2">
          <View class="flex-row items-center gap-1">
            <Icon name="monitor" size={14} color={colors.muted} />
            <Select
              items={machineOptions()}
              value={s.selectedMachineId() ?? ""}
              placeholder="This computer"
              onChange={s.selectMachine}
            />
          </View>
          <View class="flex-row items-center gap-1">
            <Icon name="spark" size={14} color={colors.muted} />
            <Select
              items={agentOptions()}
              value={s.selectedProfileId() ?? ""}
              placeholder="Auto agent"
              onChange={s.selectProfile}
            />
          </View>
          <View class="flex-row items-center gap-1">
            <Icon name="folder" size={14} color={colors.muted} />
            <Select
              items={folderOptions()}
              value={currentFolderValue()}
              placeholder="Choose folder"
              searchable
              onChange={s.selectFolder}
            />
          </View>
        </View>
        <View class="flex-row items-center gap-2.5">
          <Select
            items={modelAndEffortOptions()}
            value={`model:${s.selectedModel() ?? ""}`}
            onChange={s.selectModelOrEffort}
            trigger={
              <View class="flex-row items-center gap-1.5 px-2 py-1 rounded-md">
                <Text
                  class="text-xs"
                  style={{
                    color:
                      s.selectedModel() || s.selectedEffort()
                        ? colors.foreground
                        : colors.muted,
                  }}
                >
                  {modelAndEffortLabel()}
                </Text>
                <Icon name="chevronDown" size={13} color={colors.dim} />
              </View>
            }
          />
          {props.docked ? (
            <Button
              variant="ghost"
              class="px-1.5 py-0.5 rounded-md flex-row items-center gap-1.5"
              onPress={s.togglePermissionMode}
            >
              <View
                class="w-7 h-4 rounded-full flex-row items-center px-0.5"
                style={{
                  backgroundColor: isAuto() ? colors.done : colors.input,
                  justifyContent: isAuto() ? "flex-end" : "flex-start",
                }}
              >
                <View
                  class="w-3 h-3 rounded-full"
                  style={{ backgroundColor: isAuto() ? "#ffffff" : colors.muted }}
                />
              </View>
              <Text
                class="text-xs font-medium"
                style={{ color: isAuto() ? colors.done : colors.accent }}
              >
                {isAuto() ? "Auto" : "Manual"}
              </Text>
            </Button>
          ) : null}
        </View>
      </View>
    </View>
  );
}
