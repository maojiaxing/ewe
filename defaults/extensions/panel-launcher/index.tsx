import { Scroll, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme, useWorkspacePanel, workspace } from "ewe";
import { Icon, type IconName } from "ewe/ui";

const VALID_ICONS = new Set<string>([
  "layers",
  "activity",
  "brain",
  "plugins",
  "terminal",
  "monitor",
  "fileText",
  "info",
  "sliders",
  "cpu",
  "inbox",
]);

function resolveIcon(name?: string | null): IconName {
  if (name && VALID_ICONS.has(name)) return name as IconName;
  return "plugins";
}

export default function PanelLauncherFrame() {
  const ctx = useWorkspacePanel("workspace-side");

  const openPanel = (panelId: string) => {
    workspace.openPanel({ slot: "workspace-side", panelId }).catch(() => {});
  };

  return (
    <View
      testID="panel-launcher"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: theme().chrome,
        borderColor: theme().border,
      }}
    >
      <Scroll class="flex-1">
        <View class="flex-col items-center justify-center p-6 gap-4">
          <View class="flex-col items-center gap-1.5">
            <View
              class="w-9 h-9 rounded-lg items-center justify-center border"
              style={{
                backgroundColor: theme().surface,
                borderColor: theme().border,
              }}
            >
              <Icon name="layers" size={18} color={theme().muted} />
            </View>
            <Text class="text-sm font-medium" style={{ color: theme().foreground }}>
              Workspace Side Panel
            </Text>
            <Text class="text-xs" style={{ color: theme().muted }}>
              选择一个面板在此并排展开
            </Text>
          </View>

          <View class="w-full flex-col gap-1.5" style={{ maxWidth: 320 }}>
            <Each of={ctx().panels} key={(p) => p.id}>
              {(panel) => (
                <Button
                  testID={`launcher-open-${panel().id}`}
                  class="w-full px-3 py-2.5 rounded-lg flex-row items-center justify-between border"
                  style={{
                    backgroundColor: theme().surface,
                    borderColor: theme().border,
                    color: theme().foreground,
                  }}
                  hoverStyle={{ backgroundColor: theme().hover }}
                  onPress={() => openPanel(panel().id)}
                >
                  <View class="flex-row items-center gap-2.5">
                    <Icon name={resolveIcon(panel().icon)} size={15} color={theme().accent} />
                    <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
                      {panel().title}
                    </Text>
                  </View>
                  <If when={Boolean(panel().shortcut)}>
                    <Text class="text-xs font-mono" style={{ color: theme().dim }}>
                      {panel().shortcut ?? ""}
                    </Text>
                  </If>
                </Button>
              )}
            </Each>
          </View>
        </View>
      </Scroll>
    </View>
  );
}
