import { signal, Text } from "nsh";
import { call, theme, workspace, type TopChromeViewModel } from "ewe";
import { Button, Icon, Popover, TitleBarRegion, View } from "ewe/ui";

const DEFAULT_SIDE_SLOT = "workspace-side";

function runCmd(name: string, args: Record<string, unknown> = {}) {
  void call("v1.command.run", { name, args }).catch(() => {});
}

export function PanelTabBar(props: {
  chrome: () => TopChromeViewModel;
  docked?: boolean;
}) {
  const colors = theme();
  const addOpen = signal(false);

  return (
    <View
      testID={props.docked ? "panel-tab-bar-docked" : "panel-tab-bar-merged"}
      class="flex-row items-center gap-1"
      desktop={{ windowDrag: false }}
      style={
        props.docked
          ? {
              height: 36,
              paddingLeft: 8,
              paddingRight: 8,
              justifyContent: "space-between",
              backgroundColor: colors.chrome,
              borderBottomWidth: 1,
              borderColor: colors.border,
            }
          : {}
      }
    >
      <View class="flex-row items-center gap-0.5">
        <Each of={props.chrome().openTabs} key={(id) => id}>
          {(tabId) => {
            const meta = () => props.chrome().panels.find((p) => p.id === tabId());
            const active = () => props.chrome().activePanelId === tabId();
            return (
              <View
                testID={`side-tab-${tabId()}`}
                class="flex-row items-center gap-1 px-2 rounded-md"
                desktop={{ windowDrag: false }}
                style={{
                  height: 26,
                  backgroundColor: active() ? colors.surface : "transparent",
                }}
                onPress={() => {
                  void workspace
                    .openPanel({ slot: DEFAULT_SIDE_SLOT, panelId: tabId() })
                    .catch(() => {});
                }}
              >
                <Text
                  class="text-xs"
                  numberOfLines={1}
                  style={{ color: active() ? colors.foreground : colors.muted }}
                >
                  {meta()?.title || tabId()}
                </Text>
                <View
                  testID={`side-tab-close-${tabId()}`}
                  class="w-4 h-4 rounded items-center justify-center"
                  desktop={{ windowDrag: false }}
                  accessibilityLabel={`关闭 ${meta()?.title || tabId()}`}
                  onPress={() => {
                    void workspace
                      .closePanel({ slot: DEFAULT_SIDE_SLOT, panelId: tabId() })
                      .catch(() => {});
                  }}
                >
                  <Icon name="close" size={11} color={colors.muted} />
                </View>
              </View>
            );
          }}
        </Each>
      </View>

      <View class="flex-row items-center gap-0.5">
        <Popover
          open={addOpen()}
          onOpenChange={(next) => addOpen.set(next)}
          placement="bottom"
          align="end"
          offset={4}
          popupStyle={{ width: 180 }}
          trigger={
            <View
              testID="side-tab-add"
              class="w-7 h-7 rounded-md items-center justify-center"
              desktop={{ windowDrag: false }}
              accessibilityLabel="打开侧栏面板"
            >
              <Icon name="plus" size={15} color={colors.muted} />
            </View>
          }
        >
          <View testID="side-tab-add-menu" class="flex-col gap-0.5">
            <Each of={props.chrome().panels} key={(p) => p.id}>
              {(panel) => (
                <Button
                  testID={`side-add-panel-${panel().id}`}
                  variant="ghost"
                  label={panel().title}
                  onPress={() => {
                    addOpen.set(false);
                    void workspace
                      .openPanel({ slot: DEFAULT_SIDE_SLOT, panelId: panel().id })
                      .catch(() => {});
                  }}
                />
              )}
            </Each>
            <If when={!props.chrome().panels.length}>
              <Text class="px-2 py-1 text-xs" style={{ color: colors.muted }}>
                暂无可用面板
              </Text>
            </If>
          </View>
        </Popover>

        <If when={props.chrome().canExpand}>
          <Button
            testID="side-tab-expand"
            variant="icon"
            accessibilityLabel={props.chrome().expanded ? "还原侧栏" : "铺满侧栏"}
            onPress={() => {
              void workspace
                .expandPanel({ slot: DEFAULT_SIDE_SLOT, expanded: !props.chrome().expanded })
                .catch(() => {});
            }}
          >
            <Icon
              name={props.chrome().expanded ? "minimize" : "maximize"}
              size={15}
              color={props.chrome().expanded ? colors.foreground : colors.muted}
            />
          </Button>
        </If>

        <If when={props.docked}>
          <Button
            testID="side-tab-close-all"
            variant="icon"
            accessibilityLabel="收起侧栏"
            onPress={() => {
              void workspace.closePanel({ slot: DEFAULT_SIDE_SLOT }).catch(() => {});
            }}
          >
            <Icon name="close" size={15} color={colors.muted} />
          </Button>
        </If>
      </View>
    </View>
  );
}

export function WorkspaceTitleBar(props: {
  chrome: () => TopChromeViewModel;
  inset: () => "both" | "right" | "left" | "none";
}) {
  const colors = theme();
  const appMenuOpen = signal(false);
  const moreMenuOpen = signal(false);
  const isChat = () => props.chrome().activeSurface === "pane-chat";

  function menuAction(fn: () => void) {
    appMenuOpen.set(false);
    fn();
  }

  return (
    <TitleBarRegion
      testID="workspace-titlebar"
      inset={props.inset()}
      class="justify-between px-2 gap-1.5"
      style={{
        backgroundColor: colors.background,
        borderBottomWidth: 1,
        borderColor: colors.border,
      }}
    >
      {/* Left cluster: App menu, expand sidebar (when hidden), history back/forward, Chat/Studio */}
      <View class="flex-row items-center gap-0.5" desktop={{ windowDrag: false }}>
        <Popover
          open={appMenuOpen()}
          onOpenChange={(next) => appMenuOpen.set(next)}
          placement="bottom"
          align="start"
          offset={4}
          popupStyle={{ width: 210 }}
          trigger={
            <View
              testID="chrome-app-menu-trigger"
              class="w-7 h-7 rounded-md items-center justify-center"
              desktop={{ windowDrag: false }}
              accessibilityLabel="应用菜单"
            >
              <Icon name="menu" size={16} color={colors.muted} />
            </View>
          }
        >
          <View testID="chrome-app-menu" class="flex-col gap-0.5">
            <Button
              testID="app-menu-new-session"
              variant="ghost"
              label="新建会话"
              onPress={() =>
                menuAction(() => {
                  runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
                  void call("v1.agent.active.set", { scope: props.chrome().mode }).catch(() => {});
                })
              }
            />
            <Button
              testID="app-menu-search"
              variant="ghost"
              label="搜索 (Cmd+K)"
              onPress={() => menuAction(() => runCmd("frame.open", { screen: "search" }))}
            />
            <Button
              testID="app-menu-palette"
              variant="ghost"
              label="命令面板"
              onPress={() => menuAction(() => runCmd("frame.open", { screen: "palette" }))}
            />
            <Button
              testID="app-menu-settings"
              variant="ghost"
              label="设置"
              onPress={() => menuAction(() => runCmd("frame.open", { screen: "settings" }))}
            />
            <Button
              testID="app-menu-theme"
              variant="ghost"
              label="切换亮/暗主题"
              onPress={() => menuAction(() => runCmd("theme.toggle", {}))}
            />
            <Button
              testID="app-menu-devtools"
              variant="ghost"
              label="System / DevTools"
              onPress={() =>
                menuAction(() =>
                  runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-system" }),
                )
              }
            />
          </View>
        </Popover>

        <If when={props.chrome().sidebarHidden}>
          <View class="relative" desktop={{ windowDrag: false }}>
            <Button
              variant="icon"
              testID="nav-expand"
              accessibilityLabel="展开导航栏"
              onPress={() => runCmd("layout.toggle", { id: "navigator" })}
            >
              <Icon name="sidebar" size={16} color={colors.muted} />
            </Button>
            <If
              when={props.chrome().navDot === "working" || props.chrome().navDot === "waiting"}
            >
              <View
                testID="nav-expand-dot"
                class="absolute right-0.5 top-0.5 rounded-full"
                style={{
                  width: 6,
                  height: 6,
                  backgroundColor:
                    props.chrome().navDot === "working" ? colors.working : colors.blocked,
                }}
              />
            </If>
          </View>
        </If>

        <Button
          testID="chrome-back"
          variant="icon"
          disabled={!props.chrome().canGoBack}
          accessibilityLabel="后退"
          onPress={() => void workspace.goHistory(-1).catch(() => {})}
        >
          <Icon name="back" size={15} color={colors.muted} />
        </Button>

        <Button
          testID="chrome-forward"
          variant="icon"
          disabled={!props.chrome().canGoForward}
          accessibilityLabel="前进"
          onPress={() => void workspace.goHistory(1).catch(() => {})}
        >
          <Icon name="forward" size={15} color={colors.muted} />
        </Button>

        <View
          class="flex-row items-center gap-0.5 p-0.5 ml-1 rounded-lg border"
          desktop={{ windowDrag: false }}
          style={{ backgroundColor: colors.surface, borderColor: colors.border }}
        >
          <View
            testID="chrome-mode-chat"
            class="px-2 rounded-md items-center justify-center"
            style={{
              height: 22,
              backgroundColor: props.chrome().mode !== "studio" ? colors.background : "transparent",
            }}
            onPress={() => void workspace.setMode("chat").catch(() => {})}
          >
            <Text
              class="text-xs font-medium"
              style={{
                color: props.chrome().mode !== "studio" ? colors.foreground : colors.muted,
              }}
            >
              Chat
            </Text>
          </View>
          <View
            testID="chrome-mode-studio"
            class="px-2 rounded-md items-center justify-center"
            style={{
              height: 22,
              backgroundColor: props.chrome().mode === "studio" ? colors.background : "transparent",
            }}
            onPress={() => void workspace.setMode("studio").catch(() => {})}
          >
            <Text
              class="text-xs font-medium"
              style={{
                color: props.chrome().mode === "studio" ? colors.foreground : colors.muted,
              }}
            >
              Studio
            </Text>
          </View>
        </View>
      </View>

      {/* Center cluster: Active title + conversation actions */}
      <View class="flex-1 min-w-0 flex-row items-center justify-center gap-1">
        <Text
          testID="workspace-title"
          class="text-xs font-medium"
          numberOfLines={1}
          style={{ color: colors.foreground }}
        >
          {props.chrome().activeTitle || "ewe"}
        </Text>
        <If when={isChat() && Boolean(props.chrome().activeConversationId)}>
          <Popover
            open={moreMenuOpen()}
            onOpenChange={(next) => moreMenuOpen.set(next)}
            placement="bottom"
            align="center"
            offset={4}
            popupStyle={{ width: 170 }}
            trigger={
              <View
                testID="chrome-more-trigger"
                class="w-6 h-6 rounded-md items-center justify-center"
                desktop={{ windowDrag: false }}
                accessibilityLabel="会话操作"
              >
                <Icon name="dots" size={14} color={colors.muted} />
              </View>
            }
          >
            <View testID="chrome-more-menu" class="flex-col gap-0.5">
              <Button
                testID="chrome-more-details"
                variant="ghost"
                label="切换详情抽屉"
                onPress={() => {
                  moreMenuOpen.set(false);
                  void workspace.toggleDetails().catch(() => {});
                }}
              />
              <Button
                testID="chrome-more-delete"
                variant="ghost"
                label="删除当前会话"
                onPress={() => {
                  moreMenuOpen.set(false);
                  const cid = props.chrome().activeConversationId;
                  if (cid) {
                    void call("v1.agent.delete", { conversationId: cid }).catch(() => {});
                  }
                }}
              />
            </View>
          </Popover>
        </If>
      </View>

      {/* Right cluster: Details toggle, merged PanelTabBar, Side panel toggle */}
      <View class="flex-row items-center gap-1" desktop={{ windowDrag: false }}>
        <If when={isChat()}>
          <Button
            testID="chrome-details-toggle"
            variant="icon"
            accessibilityLabel="切换详情抽屉"
            style={{
              backgroundColor: props.chrome().detailsOpen ? colors.surface : "transparent",
            }}
            onPress={() => void workspace.toggleDetails().catch(() => {})}
          >
            <Icon
              name="list"
              size={15}
              color={props.chrome().detailsOpen ? colors.foreground : colors.muted}
            />
          </Button>

          <If when={props.chrome().mergeSideTabsInHeader && props.chrome().sideOpen}>
            <PanelTabBar chrome={props.chrome} docked={false} />
          </If>

          <Button
            testID="chrome-side-toggle"
            variant="icon"
            accessibilityLabel="切换右侧栏"
            style={{
              backgroundColor: props.chrome().sideOpen ? colors.surface : "transparent",
            }}
            onPress={() =>
              runCmd("workspace.panel.toggle", { slot: DEFAULT_SIDE_SLOT })
            }
          >
            <Icon
              name="panelRight"
              size={15}
              color={props.chrome().sideOpen ? colors.foreground : colors.muted}
            />
          </Button>
        </If>
      </View>
    </TitleBarRegion>
  );
}
