import { platform, signal, Text, View } from "nsh";
import { Button, Popover, TitleBar } from "nsh/base";
import { agent, call, theme, workspace, type TopChromeViewModel } from "ewe";
import { Icon } from "ewe/ui";

const DEFAULT_SIDE_SLOT = "workspace-side";

const isMacDesktop = () => platform.os === "macos";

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
          onOpenChange={(e) => addOpen.set(e.open)}
          placement="bottom"
          align="end"
          offset={4}
          popupClass="rounded-xl border p-1.5"
          popupStyle={{ width: 180, backgroundColor: colors.popover, borderColor: colors.border }}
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
                  class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => {
                    addOpen.set(false);
                    void workspace
                      .openPanel({ slot: DEFAULT_SIDE_SLOT, panelId: panel().id })
                      .catch(() => {});
                  }}
                >
                  <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                    {panel().title}
                  </Text>
                </Button>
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
            class="w-7 h-7 rounded-md flex-row items-center justify-center"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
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
            class="w-7 h-7 rounded-md flex-row items-center justify-center"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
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

type ChromeProps = { chrome: () => TopChromeViewModel };

function NavigationButtons(props: ChromeProps) {
  const colors = theme();
  const appMenuOpen = signal(false);
  const collapsed = () => props.chrome().sidebarHidden;

  function menuAction(fn: () => void) {
    appMenuOpen.set(false);
    fn();
  }

  return (
    <View class="flex-row items-center gap-1" desktop={{ windowDrag: false }}>
      <If when={!isMacDesktop()}>
        <Popover
          open={appMenuOpen()}
          onOpenChange={(e) => appMenuOpen.set(e.open)}
          placement="bottom"
          align="start"
          offset={4}
          popupClass="rounded-xl border p-1.5"
          popupStyle={{ width: 210, backgroundColor: colors.popover, borderColor: colors.border }}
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
              class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() =>
                menuAction(() => {
                  runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
                  void agent.setActive({
                    conversationId: null,
                    projectId: null,
                    scope: props.chrome().mode,
                    threadType: props.chrome().mode === "ewe" ? "ewe" : "chat",
                  }).catch(() => {});
                })
              }
            >
              <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                新建会话
              </Text>
            </Button>
            <Button
              testID="app-menu-search"
              class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => menuAction(() => runCmd("frame.open", { screen: "search" }))}
            >
              <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                搜索 (Cmd+K)
              </Text>
            </Button>
            <Button
              testID="app-menu-palette"
              class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => menuAction(() => runCmd("frame.open", { screen: "palette" }))}
            >
              <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                命令面板
              </Text>
            </Button>
            <Button
              testID="app-menu-settings"
              class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => menuAction(() => runCmd("frame.open", { screen: "settings" }))}
            >
              <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                设置
              </Text>
            </Button>
            <Button
              testID="app-menu-theme"
              class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => menuAction(() => runCmd("theme.toggle", {}))}
            >
              <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                {props.chrome().isDark ? "切换到浅色主题" : "切换到深色主题"}
              </Text>
            </Button>
            <Button
              testID="app-menu-devtools"
              class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() =>
                menuAction(() =>
                  runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-system" }),
                )
              }
            >
              <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                System / DevTools
              </Text>
            </Button>
          </View>
        </Popover>
      </If>

      <View class="relative">
        <Button
          testID={collapsed() ? "nav-expand" : "nav-collapse"}
          class="w-7 h-7 rounded-md flex-row items-center justify-center"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          accessibilityLabel={collapsed() ? "展开导航栏" : "折叠导航栏"}
          onPress={() => runCmd("layout.toggle", { id: "navigator" })}
        >
          <Icon name="sidebar" size={16} color={colors.muted} />
        </Button>
        <If when={collapsed() && (props.chrome().navDot === "working" || props.chrome().navDot === "waiting")}>
          <View
            testID="nav-expand-dot"
            class="absolute right-0.5 top-0.5 rounded-full"
            style={{
              width: 6,
              height: 6,
              backgroundColor: props.chrome().navDot === "working" ? colors.working : colors.blocked,
            }}
          />
        </If>
      </View>
    </View>
  );
}

// Keep history and mode controls together when the sidebar is too narrow for both groups.
// macOS omits the in-titlebar hamburger button (uses the native menu bar), freeing ~32px so
// sidebar toggle + back/forward + mode switcher fit inside the default 264px sidebar after traffic lights.
function fitsNavigator(chrome: TopChromeViewModel) {
  return chrome.sidebarWidth - chrome.chromeInsetLeft >= (isMacDesktop() ? 176 : 212);
}

function HistoryAndMode(props: ChromeProps) {
  const colors = theme();
  const isCode = () => props.chrome().mode === "code";
  const isStudio = () => props.chrome().mode === "ewe";
  const returnMode = (): "chat" | "code" =>
    props.chrome().previousMode === "code" ? "code" : "chat";
  return (
    <>
      <View class="flex-row items-center gap-1" desktop={{ windowDrag: false }}>
        <Button
          testID="chrome-back"
          class="w-7 h-7 rounded-md flex-row items-center justify-center"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          disabled={!props.chrome().canGoBack}
          accessibilityLabel="后退"
          onPress={() => void workspace.goHistory(-1).catch(() => {})}
        >
          <Icon name="back" size={15} color={colors.muted} />
        </Button>

        <Button
          testID="chrome-forward"
          class="w-7 h-7 rounded-md flex-row items-center justify-center"
          style={{ backgroundColor: "transparent", color: colors.muted }}
          hoverStyle={{ backgroundColor: colors.hover }}
          disabled={!props.chrome().canGoForward}
          accessibilityLabel="前进"
          onPress={() => void workspace.goHistory(1).catch(() => {})}
        >
          <Icon name="forward" size={15} color={colors.muted} />
        </Button>
      </View>
      <If
        when={isStudio()}
        else={
          <View
            class="flex-row items-center rounded-lg border"
            desktop={{ windowDrag: false }}
            style={{ backgroundColor: colors.surface, borderColor: colors.border }}
          >
            <Button
              testID="chrome-mode-chat"
              class="w-7 h-7 rounded-md flex-row items-center justify-center"
              accessibilityLabel="聊天模式"
              selected={!isCode()}
              style={{
                width: 32,
                height: 26,
                color: colors.muted,
                backgroundColor: !isCode() ? colors.background : "transparent",
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => void workspace.setMode("chat").catch(() => {})}
            >
              <Icon name="chatMode" size={16} color={!isCode() ? colors.foreground : colors.muted} />
            </Button>
            <Button
              testID="chrome-mode-code"
              class="w-7 h-7 rounded-md flex-row items-center justify-center"
              accessibilityLabel="代码模式"
              selected={isCode()}
              style={{
                width: 32,
                height: 26,
                color: colors.muted,
                backgroundColor: isCode() ? colors.background : "transparent",
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => void workspace.setMode("code").catch(() => {})}
            >
              <Icon name="codeMode" size={16} color={isCode() ? colors.foreground : colors.muted} />
            </Button>
          </View>
        }
      >
        <View
          testID="chrome-mode-studio-switcher"
          class="flex-row items-center rounded-lg border"
          desktop={{ windowDrag: false }}
          style={{ backgroundColor: colors.surface, borderColor: colors.accent }}
        >
          <Button
            testID="chrome-mode-studio-badge"
            class="w-7 h-7 rounded-md flex-row items-center justify-center"
            accessibilityLabel="当前处于 @ewe Studio 模式"
            selected={true}
            style={{ width: 32, height: 26, color: colors.muted, backgroundColor: colors.accent }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() =>
              runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" })
            }
          >
            <Text
              class="font-mono"
              style={{ fontSize: 11, fontWeight: "700", color: colors.accent_foreground }}
            >
              E
            </Text>
          </Button>
          <Button
            testID="chrome-mode-exit-studio"
            class="w-7 h-7 rounded-md flex-row items-center justify-center"
            accessibilityLabel={
              returnMode() === "code" ? "切回代码视图 (Code)" : "切回聊天视图 (Chat)"
            }
            style={{ width: 32, height: 26, color: colors.muted, backgroundColor: "transparent" }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => {
              void workspace.setMode(returnMode()).catch(() => {});
              runCmd("stack.select", { stackId: "workspace-primary", blockId: "pane-chat" });
            }}
          >
            <Icon
              name={returnMode() === "code" ? "codeMode" : "chatMode"}
              size={16}
              color={colors.foreground}
            />
          </Button>
        </View>
      </If>
    </>
  );
}

export function NavigatorTitleBar(props: ChromeProps) {
  const colors = theme();
  return (
    <TitleBar class="border-r" style={{ height: 40, borderColor: colors.border }}>
      <View class="flex-1 flex-row items-center gap-1 px-2">
        <NavigationButtons chrome={props.chrome} />
        <If when={fitsNavigator(props.chrome())}>
          <View class="flex-1 flex-row items-center justify-between">
            <HistoryAndMode chrome={props.chrome} />
          </View>
        </If>
      </View>
    </TitleBar>
  );
}

export function WorkspaceTitleBar(props: ChromeProps & {
  inset: () => "both" | "right" | "left" | "none";
}) {
  const colors = theme();
  const moreMenuOpen = signal(false);
  const isChat = () => props.chrome().activeSurface === "pane-chat";
  const isNew = () => isChat() && agent.conversation()?.messages.length === 0;
  return (
    <TitleBar
      testID="workspace-titlebar"
      class="gap-1"
      style={{
        height: 40,
        backgroundColor: colors.background,
        borderBottomWidth: 1,
        borderColor: colors.border,
      }}
    >
      <If when={props.inset() === "both"}>
        <View class="ml-2">
          <NavigationButtons chrome={props.chrome} />
        </View>
      </If>
      <If when={props.inset() === "both" || !fitsNavigator(props.chrome())}>
        <HistoryAndMode chrome={props.chrome} />
      </If>
      <View class="flex-1 min-w-0 flex-row items-center gap-1 px-3">
        <Text
          testID="workspace-title"
          class="text-sm font-medium"
          numberOfLines={1}
          style={{ color: isNew() ? colors.muted : colors.foreground, flexShrink: 1 }}
        >
          {isNew() ? "New session" : props.chrome().activeTitle || "ewe"}
        </Text>
        <If when={isChat() && !isNew() && Boolean(props.chrome().activeConversationId)}>
          <Popover
            open={moreMenuOpen()}
            onOpenChange={(e) => moreMenuOpen.set(e.open)}
            placement="bottom"
            align="center"
            offset={4}
            popupClass="rounded-xl border p-1.5"
            popupStyle={{ width: 170, backgroundColor: colors.popover, borderColor: colors.border }}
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
              <If when={props.chrome().mode === "chat"}>
                <Button
                  testID="chrome-more-handoff"
                  class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                  style={{ backgroundColor: "transparent", color: colors.muted }}
                  hoverStyle={{ backgroundColor: colors.hover }}
                  onPress={() => {
                    moreMenuOpen.set(false);
                    const cid = props.chrome().activeConversationId;
                    if (cid) {
                      void call("v1.agent.handoff", { sourceConversationId: cid })
                        .then(() => workspace.setMode("code"))
                        .catch(() => {});
                    }
                  }}
                >
                  <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                    在 Code 中落地
                  </Text>
                </Button>
              </If>
              <Button
                testID="chrome-more-details"
                class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => {
                  moreMenuOpen.set(false);
                  void workspace.toggleDetails().catch(() => {});
                }}
              >
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  切换详情抽屉
                </Text>
              </Button>
              <Button
                testID="chrome-more-delete"
                class="px-2.5 py-1.5 rounded-lg flex-row items-center justify-start gap-2"
                style={{ backgroundColor: "transparent", color: colors.muted }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => {
                  moreMenuOpen.set(false);
                  const cid = props.chrome().activeConversationId;
                  if (cid) {
                    void call("v1.agent.delete", { conversationId: cid }).catch(() => {});
                  }
                }}
              >
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  删除当前会话
                </Text>
              </Button>
            </View>
          </Popover>
        </If>
      </View>

      <View class="flex-row items-center gap-1 mr-3" desktop={{ windowDrag: false }}>
        <If when={isChat()}>
          <If when={props.chrome().mergeSideTabsInHeader && props.chrome().sideOpen}>
            <PanelTabBar chrome={props.chrome} docked={false} />
          </If>
          <If when={!isNew() || props.chrome().detailsOpen}>
            <Button
              testID="chrome-details-toggle"
              class="w-7 h-7 rounded-md flex-row items-center justify-center"
              accessibilityLabel="切换详情抽屉"
              style={{
                color: colors.muted,
                backgroundColor: props.chrome().detailsOpen ? colors.surface : "transparent",
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => void workspace.toggleDetails().catch(() => {})}
            >
              <Icon
                name="list"
                size={15}
                color={props.chrome().detailsOpen ? colors.foreground : colors.muted}
              />
            </Button>
          </If>

          <Button
            testID="chrome-side-toggle"
            class="w-7 h-7 rounded-md flex-row items-center justify-center"
            accessibilityLabel="切换右侧栏"
            style={{
              color: colors.muted,
              backgroundColor: props.chrome().sideOpen ? colors.surface : "transparent",
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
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
    </TitleBar>
  );
}
