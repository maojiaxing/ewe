import { Scroll, signal, Text } from "nsh";
import { theme } from "ewe";
import { Button, Icon, Input, View } from "ewe/ui";
import type { ConversationStore } from "./store";

export interface InspectorProps {
  store: ConversationStore;
}

export function Inspector(props: InspectorProps) {
  const colors = theme();
  const s = props.store;
  const instructionsOpen = signal(false);
  const instructionsDraft = signal("");

  return (
    <View
      class="flex-col border-l"
      style={{
        width: 268,
        borderColor: colors.border,
        backgroundColor: colors.background,
      }}
    >
      <Scroll class="flex-1">
        <View class="flex-col p-4 gap-4">
          <View class="flex-col gap-2">
            <Text class="text-xs font-medium" style={{ color: colors.dim }}>
              Environment
            </Text>
            <View class="flex-row items-center gap-2">
              <Icon name="monitor" size={15} color={colors.muted} />
              <Text class="text-xs" style={{ color: colors.foreground }}>
                This computer
              </Text>
            </View>
            <View class="flex-row items-center gap-2">
              <Icon name="gitBranch" size={15} color={colors.muted} />
              <Text class="text-xs" style={{ color: colors.foreground }}>
                {s.branch()}
              </Text>
            </View>
            <Button
              variant="ghost"
              class="w-full px-1.5 py-1 rounded-md flex-row items-center justify-between"
              onPress={() => {
                const proj = s.projects().find((p) => p.id === s.selectedProjectId());
                instructionsDraft.set(proj?.instructions || "");
                instructionsOpen.update((v) => !v);
              }}
            >
              <View class="flex-row items-center gap-2">
                <Icon name="fileText" size={15} color={colors.muted} />
                <Text class="text-xs" style={{ color: colors.foreground }}>
                  Instructions
                </Text>
              </View>
              <View class="flex-row items-center gap-1">
                <Text class="text-xs" style={{ color: colors.dim }}>
                  AGENTS.md
                </Text>
                <Icon name="chevronRight" size={12} color={colors.dim} />
              </View>
            </Button>
            <If when={instructionsOpen()}>
              <View
                class="flex-col p-2.5 gap-2 rounded-lg border"
                style={{
                  backgroundColor: colors.surface,
                  borderColor: colors.border,
                }}
              >
                <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                  AGENTS.md
                </Text>
                <Input
                  multiline
                  value={instructionsDraft()}
                  placeholder="# AGENTS.md"
                  class="px-2 py-1.5 rounded-md border text-xs min-h-16"
                  style={{
                    backgroundColor: colors.background,
                    borderColor: colors.border,
                    color: colors.foreground,
                  }}
                  onChangeText={(t: string) => instructionsDraft.set(t)}
                />
                <View class="flex-row justify-end gap-1.5">
                  <Button
                    variant="ghost"
                    label="Cancel"
                    onPress={() => instructionsOpen.set(false)}
                  />
                  <Button
                    variant="accent"
                    label="Save"
                    onPress={async () => {
                      await s.saveProjectInstructions(instructionsDraft());
                      instructionsOpen.set(false);
                    }}
                  />
                </View>
              </View>
            </If>
          </View>

          <View
            class="flex-col gap-2 border-t pt-4"
            style={{ borderColor: colors.border }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.dim }}>
              Context
            </Text>
            <View
              class="w-full h-1.5 rounded-full overflow-hidden"
              style={{ backgroundColor: colors.raised }}
            >
              <View
                class="h-1.5 rounded-full"
                style={{
                  backgroundColor: colors.accent,
                  width: `${Math.min(
                    100,
                    Math.max(4, Math.round((s.contextTokens() / 200000) * 100)),
                  )}%`,
                }}
              />
            </View>
            <Text class="text-xs" style={{ color: colors.muted }}>
              ~{s.contextTokens()} tokens · {s.messageCount()} msgs
            </Text>
          </View>

          <View
            class="flex-col gap-2 border-t pt-4"
            style={{ borderColor: colors.border }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.dim }}>
              Changes
            </Text>
            <View class="flex-row items-center gap-2">
              <Text class="text-xs font-mono font-medium" style={{ color: colors.done }}>
                +{s.diffAdded()}
              </Text>
              <Text class="text-xs font-mono font-medium" style={{ color: colors.blocked }}>
                -{s.diffRemoved()}
              </Text>
            </View>
          </View>
        </View>
      </Scroll>
    </View>
  );
}
