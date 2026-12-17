import { host, mount, Scroll, Text, View } from "nsh";
import { theme } from "ewe";
import { Button, Icon } from "ewe/ui";
import { Spinner } from "./activity";
import { Composer } from "./composer";
import { Inspector } from "./inspector";
import { MessageRow } from "./message-row";
import { createChatboxStore } from "./store";
import { getGreeting, groupMessagesIntoTurns } from "./types";

function ChatboxMod() {
  const colors = theme();
  const store = createChatboxStore();

  store.refresh();

  return (
    <View
      class="flex-1 flex-col"
      style={{ backgroundColor: colors.background }}
    >
      <If when={store.sidebarHidden() || store.hasMessages()}>
        <View
          class="h-11 flex-row items-center justify-between px-4 border-b"
          style={{ borderColor: colors.border }}
        >
          <View class="flex-row items-center gap-2">
            <If when={store.sidebarHidden()}>
              <Button
                variant="icon"
                onPress={() =>
                  host.call("v1.command.run", {
                    name: "layout.toggle",
                    args: { id: "sidebar" },
                  })
                }
              >
                <Icon name="sidebar" size={16} color={colors.muted} />
              </Button>
            </If>
            <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
              {store.title()}
            </Text>
          </View>
          <If when={store.hasMessages()}>
            <View class="flex-row items-center gap-1">
              <Button
                variant="icon"
                selected={store.inspectorOpen()}
                style={{
                  backgroundColor: store.inspectorOpen() ? colors.hover : "transparent",
                }}
                onPress={() => store.inspectorOpen.update((v) => !v)}
              >
                <Icon
                  name="list"
                  size={16}
                  color={store.inspectorOpen() ? colors.foreground : colors.muted}
                />
              </Button>
              <Button
                variant="icon"
                onPress={() =>
                  host.call("v1.command.run", {
                    name: "layout.toggle",
                    args: { id: "right-sidebar" },
                  })
                }
              >
                <Icon name="panelRight" size={16} color={colors.muted} />
              </Button>
            </View>
          </If>
        </View>
      </If>

      <If
        when={store.hasMessages()}
        else={
          <View class="flex-1 flex-col items-center justify-center px-6 pb-12">
            <View class="flex-col items-center w-full gap-6" style={{ maxWidth: 680 }}>
              <View class="flex-row items-center gap-3">
                <Icon name="spark" size={30} color={colors.accent} />
                <Text class="text-3xl" style={{ color: colors.foreground }}>
                  {getGreeting()}
                </Text>
              </View>
              <Composer store={store} docked={false} />
            </View>
          </View>
        }
      >
        <View class="flex-1 flex-row">
          <View class="flex-1 flex-col items-center">
            <Scroll
              ref={store.attachThreadScroll}
              onScroll={store.handleThreadScroll}
              class="flex-1 w-full"
            >
              <View class="w-full flex-col items-center px-7 pt-5 pb-8">
                <View selectable class="flex-col w-full gap-5" style={{ maxWidth: 760 }}>
                  <Each
                    of={groupMessagesIntoTurns(store.messages())}
                    key={(t) => `${store.conversationId()}:${t.id}`}
                  >
                    {(turn) => (
                      <View class="w-full flex-col gap-5">
                        <If when={Boolean(turn().user)}>
                          <MessageRow
                            msg={() => turn().user!}
                            isRunning={store.isRunning}
                            activeTurnId={store.activeTurnId}
                          />
                        </If>
                        <Each
                          of={turn().responses}
                          key={(m) => `${store.conversationId()}:${m.id}`}
                        >
                          {(msg) => (
                            <MessageRow
                              msg={msg}
                              isRunning={store.isRunning}
                              activeTurnId={store.activeTurnId}
                            />
                          )}
                        </Each>
                      </View>
                    )}
                  </Each>

                  <If when={store.showWaitingIndicator()}>
                    <View class="flex-row items-center gap-1.5 px-0 py-1">
                      <Spinner size={14} color={colors.accent} />
                      <Text class="text-sm" style={{ color: colors.muted }}>
                        Thinking...
                      </Text>
                    </View>
                  </If>

                  <Each of={store.pendingPermissions()} key={(p) => p.request_id}>
                    {(perm) => (
                      <View
                        class="p-3.5 rounded-xl border gap-2.5"
                        style={{
                          backgroundColor: colors.popover,
                          borderColor: colors.accent,
                        }}
                      >
                        <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                          Permission required: {perm().summary}
                        </Text>
                        <View class="flex-row gap-2">
                          <Button
                            variant="accent"
                            label="Allow"
                            onPress={() => store.approve(perm().request_id, true)}
                          />
                          <Button
                            variant="surface"
                            label="Deny"
                            onPress={() => store.approve(perm().request_id, false)}
                          />
                        </View>
                      </View>
                    )}
                  </Each>
                </View>
              </View>
            </Scroll>

            <View class="w-full px-7 pt-1 pb-3 items-center">
              <View class="w-full" style={{ maxWidth: 760 }}>
                <Composer store={store} docked={true} />
              </View>
            </View>
          </View>

          <If when={store.inspectorOpen()}>
            <Inspector store={store} />
          </If>
        </View>
      </If>
    </View>
  );
}

mount(ChatboxMod);
