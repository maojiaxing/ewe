import { host, mount, Scroll, signal, Text } from "nsh";
import { theme } from "ewe";
import { Button, Icon, type IconName, View } from "ewe/ui";

type ExtensionId = "terminal" | "browser" | "editor";

interface ExtensionSpec {
  id: ExtensionId;
  label: string;
  summary: string;
  detail: string;
  icon: IconName;
  badge: string;
}

const EXTENSIONS: ExtensionSpec[] = [
  {
    id: "terminal",
    label: "Terminal",
    summary: "Shell & build output",
    detail: "Interactive workspace terminal sessions will open in this tab.",
    icon: "codeMode",
    badge: "Shell",
  },
  {
    id: "browser",
    label: "Browser",
    summary: "Local preview & web view",
    detail: "Embedded preview pages and live inspection views will open in this tab.",
    icon: "monitor",
    badge: "Web",
  },
  {
    id: "editor",
    label: "Editor",
    summary: "Workspace files & diffs",
    detail: "Quick file viewer and inline editor tabs will open in this tab.",
    icon: "fileText",
    badge: "Files",
  },
];

const STUDIO_STACK_TABS: ReadonlyArray<{ id: string; label: string; icon: IconName }> = [
  { id: "studio-activity", label: "Activity", icon: "activity" },
  { id: "studio-memory", label: "Memory", icon: "brain" },
  { id: "studio-toolbox", label: "Toolbox", icon: "plugins" },
  { id: "studio-context", label: "Context", icon: "info" },
];

function findExtension(id: ExtensionId): ExtensionSpec {
  return EXTENSIONS.find((item) => item.id === id) ?? EXTENSIONS[0];
}

function ToolboxMod() {
  const params = (host.params ?? {}) as Record<string, unknown>;
  const embedded = Boolean(params.embedded);
  const stackId = typeof params.stackId === "string" ? params.stackId : null;
  const openTabs = signal<ExtensionId[]>([]);
  const activeTab = signal<ExtensionId | null>(null);

  const selectStackTab = (blockId: string) => {
    if (!stackId) return;
    host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId, blockId },
    });
  };

  const openExtension = (id: ExtensionId) => {
    if (!openTabs().includes(id)) {
      openTabs.update((tabs) => [...tabs, id]);
    }
    activeTab.set(id);
  };

  const closeTab = (id: ExtensionId) => {
    const next = openTabs().filter((tab) => tab !== id);
    openTabs.set(next);
    if (activeTab() === id) {
      activeTab.set(next.length > 0 ? next[next.length - 1] : null);
    }
  };

  const closeToolbox = () => {
    host.call("v1.command.run", {
      name: "layout.toggle",
      args: { id: stackId ?? "toolbox" },
    });
  };

  const currentExt = () => {
    const id = activeTab();
    return id ? findExtension(id) : null;
  };

  return (
    <View
      testID="toolbox"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: theme().chrome,
        borderColor: theme().border,
      }}
    >
      <If when={embedded && stackId !== null}>
        <View
          testID="studio-stack-bar"
          class="h-10 flex-row items-center justify-between px-2 border-b gap-1"
          style={{ borderColor: theme().border }}
        >
          <View class="flex-row items-center gap-0.5">
            <Each of={STUDIO_STACK_TABS} key={(t) => t.id}>
              {(tab) => {
                const isActive = () => tab().id === "studio-toolbox";
                return (
                  <Button
                    variant="ghost"
                    testID={`studio-tab-${tab().id}`}
                    class="h-6 rounded-md flex-row items-center justify-center gap-1.5"
                    style={{
                      paddingLeft: isActive() ? 8 : 6,
                      paddingRight: isActive() ? 8 : 6,
                      backgroundColor: isActive() ? theme().raised : "transparent",
                    }}
                    onPress={() => selectStackTab(tab().id)}
                  >
                    <Icon
                      name={tab().icon}
                      size={13}
                      color={isActive() ? theme().foreground : theme().muted}
                    />
                    <If when={isActive()}>
                      <Text
                        class="font-mono"
                        style={{
                          fontSize: 11.5,
                          fontWeight: "500",
                          color: theme().foreground,
                        }}
                      >
                        {tab().label}
                      </Text>
                    </If>
                  </Button>
                );
              }}
            </Each>
          </View>
        </View>
      </If>

      {/* Top tab & utility bar */}
      <View
        testID="toolbox-header"
        class="flex-row items-center justify-between px-2 py-2 border-b gap-1"
        style={{ borderColor: theme().border }}
      >
        <If
          when={openTabs().length > 0}
          else={
            <View class="flex-1 flex-row items-center gap-2 px-1">
              <Icon name="plugins" size={14} color={theme().muted} />
              <Text
                class="text-xs font-medium"
                style={{ color: theme().foreground }}
              >
                Toolbox
              </Text>
            </View>
          }
        >
          <Scroll horizontal class="flex-1">
            <View
              testID="toolbox-tabs"
              class="flex-row items-center gap-1"
            >
              <Each of={openTabs()} key={(id) => id}>
                {(tabId) => {
                  const ext = () => findExtension(tabId());
                  const isActive = () => activeTab() === tabId();
                  return (
                    <View
                      testID={`toolbox-tab-${tabId()}`}
                      class="flex-row items-center rounded-md border"
                      style={{
                        backgroundColor: isActive()
                          ? theme().popover
                          : "transparent",
                        borderColor: isActive()
                          ? theme().border
                          : "transparent",
                      }}
                    >
                      <Button
                        variant="ghost"
                        class="h-6 pl-1.5 pr-1 rounded-md flex-row items-center gap-1"
                        onPress={() => activeTab.set(tabId())}
                      >
                        <Icon
                          name={ext().icon}
                          size={12}
                          color={
                            isActive() ? theme().foreground : theme().muted
                          }
                        />
                        <Text
                          class="text-xs"
                          style={{
                            color: isActive()
                              ? theme().foreground
                              : theme().muted,
                          }}
                        >
                          {ext().label}
                        </Text>
                      </Button>
                      <Button
                        variant="ghost"
                        testID={`toolbox-close-${tabId()}`}
                        class="w-4 h-4 mr-1 rounded flex-row items-center justify-center"
                        onPress={() => closeTab(tabId())}
                      >
                        <Icon name="close" size={10} color={theme().dim} />
                      </Button>
                    </View>
                  );
                }}
              </Each>
            </View>
          </Scroll>
        </If>

        <View class="flex-row items-center gap-0.5">
          <If when={openTabs().length > 0}>
            <Button
              variant="icon"
              testID="toolbox-new-tab"
              selected={activeTab() === null}
              style={{
                backgroundColor:
                  activeTab() === null ? theme().hover : "transparent",
              }}
              onPress={() => activeTab.set(null)}
            >
              <Icon name="plus" size={14} color={theme().muted} />
            </Button>
          </If>
          <If when={!embedded}>
            <Button
              variant="icon"
              testID="toolbox-toggle"
              onPress={closeToolbox}
            >
              <Icon name="panelRight" size={15} color={theme().muted} />
            </Button>
          </If>
        </View>
      </View>

      {/* Body: active extension tab or default extension catalog */}
      <If
        when={currentExt() !== null}
        else={
          <Scroll class="flex-1">
            <View
              testID="toolbox-catalog"
              class="flex-col p-3.5 gap-3"
            >
              <View class="flex-col gap-1 px-0.5">
                <Text
                  class="text-xs font-medium"
                  style={{ color: theme().dim }}
                >
                  Workspace Tools
                </Text>
                <Text
                  class="text-xs"
                  style={{ color: theme().muted }}
                >
                  Open a tool tab alongside your conversation.
                </Text>
              </View>

              <View class="flex-col gap-1.5">
                <Each of={EXTENSIONS} key={(item) => item.id}>
                  {(item) => {
                    const isOpen = () => openTabs().includes(item().id);
                    return (
                      <Button
                        variant="ghost"
                        testID={`toolbox-open-${item().id}`}
                        class="w-full px-2.5 py-2.5 rounded-xl border flex-row items-center justify-between gap-2.5"
                        style={{
                          backgroundColor: theme().surface,
                          borderColor: theme().border,
                        }}
                        onPress={() => openExtension(item().id)}
                      >
                        <View class="flex-row items-center gap-2.5 flex-1">
                          <View
                            class="w-7 h-7 rounded-lg items-center justify-center border"
                            style={{
                              backgroundColor: theme().background,
                              borderColor: theme().border,
                            }}
                          >
                            <Icon
                              name={item().icon}
                              size={15}
                              color={theme().foreground}
                            />
                          </View>
                          <View class="flex-col gap-0.5 flex-1">
                            <View class="flex-row items-center gap-1.5">
                              <Text
                                class="text-sm font-medium"
                                style={{ color: theme().foreground }}
                              >
                                {item().label}
                              </Text>
                              <If when={isOpen()}>
                                <Text
                                  style={{
                                    fontSize: 10,
                                    color: theme().accent,
                                  }}
                                >
                                  Open
                                </Text>
                              </If>
                            </View>
                            <Text
                              class="text-xs"
                              style={{ color: theme().dim }}
                            >
                              {item().summary}
                            </Text>
                          </View>
                        </View>
                        <Icon
                          name="chevronRight"
                          size={14}
                          color={theme().dim}
                        />
                      </Button>
                    );
                  }}
                </Each>
              </View>
            </View>
          </Scroll>
        }
      >
        <View
          testID="toolbox-active-panel"
          class="flex-1 flex-col items-center justify-center px-5 gap-3"
        >
          <View
            class="w-10 h-10 rounded-xl border items-center justify-center"
            style={{
              backgroundColor: theme().surface,
              borderColor: theme().border,
            }}
          >
            <Icon
              name={currentExt()!.icon}
              size={18}
              color={theme().foreground}
            />
          </View>
          <View class="flex-col items-center gap-1">
            <View class="flex-row items-center gap-1.5">
              <Text
                class="text-sm font-medium"
                style={{ color: theme().foreground }}
              >
                {currentExt()!.label}
              </Text>
              <View
                class="px-1.5 py-0.5 rounded border"
                style={{
                  backgroundColor: theme().surface,
                  borderColor: theme().border,
                }}
              >
                <Text style={{ fontSize: 10, color: theme().dim }}>
                  {currentExt()!.badge}
                </Text>
              </View>
            </View>
            <Text
              class="text-xs text-center"
              style={{ color: theme().muted }}
            >
              {currentExt()!.detail}
            </Text>
          </View>
          <View class="flex-row items-center gap-2 pt-1">
            <Button
              variant="ghost"
              testID="toolbox-back-to-catalog"
              class="px-2.5 py-1.5 rounded-lg border"
              style={{
                backgroundColor: theme().surface,
                borderColor: theme().border,
              }}
              onPress={() => activeTab.set(null)}
            >
              <Text class="text-xs" style={{ color: theme().foreground }}>
                All tools
              </Text>
            </Button>
          </View>
        </View>
      </If>
    </View>
  );
}

mount(ToolboxMod);
