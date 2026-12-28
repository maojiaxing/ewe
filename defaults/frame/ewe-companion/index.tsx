import { PanResponder, signal, Text, windowSize } from "nsh";
import { call, theme, usePanelProps } from "ewe";
import { Button, View } from "ewe/ui";
import { EweBubble, type CompanionHostBridge } from "./bubble";
import { EweConsole } from "./console";
import { SheepAvatar } from "./sheep-avatar";

const PET_SIZE = 52;
const BUBBLE_W = 348;
const BUBBLE_H = 400;
const DRAG_THRESHOLD_PX = 4;
const PREVIEW_DOCK_AVOID_W = 404;

function clamp(val: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, val));
}

function WebFloatingCompanion(props: { bridge: CompanionHostBridge }) {
  const colors = theme();
  const hidden = signal(false);
  const muted = signal(false);
  const bubbleOpen = signal(false);
  const consoleOpen = signal(false);
  const consoleConvId = signal<string | null>(null);
  const contextMenuOpen = signal(false);
  const pos = signal<{ x: number; y: number } | null>(null);
  const dragging = signal(false);

  const defaultPos = () => {
    const vp = windowSize();
    const w = vp.width || 1280;
    const h = vp.height || 800;
    return {
      x: Math.max(16, w - PET_SIZE - 24),
      y: Math.max(52, h - PET_SIZE - 24),
    };
  };

  const clampedPos = () => {
    const vp = windowSize();
    const w = vp.width || 1280;
    const h = vp.height || 800;
    const raw = pos() ?? defaultPos();
    return {
      x: clamp(raw.x, 8, Math.max(8, w - PET_SIZE - 8)),
      y: clamp(raw.y, 44, Math.max(44, h - PET_SIZE - 8)),
    };
  };

  const persistPos = (next: { x: number; y: number }) => {
    const vp = windowSize();
    try {
      if (typeof localStorage !== "undefined") {
        localStorage.setItem("ewe.companion.pos", JSON.stringify(next));
      }
    } catch {}
    void call("v1.companion.state.set", {
      x: next.x,
      y: next.y,
      screenW: vp.width || 1280,
      screenH: vp.height || 800,
    }).catch(() => {});
  };

  // Restore saved position
  void (async () => {
    try {
      const saved = await call<any>("v1.companion.state.get", {}).catch(() => null);
      if (saved && typeof saved.x === "number" && typeof saved.y === "number") {
        pos.set({ x: saved.x, y: saved.y });
      } else if (typeof localStorage !== "undefined") {
        const raw = localStorage.getItem("ewe.companion.pos");
        if (raw) {
          const parsed = JSON.parse(raw);
          if (typeof parsed?.x === "number" && typeof parsed?.y === "number") {
            pos.set({ x: parsed.x, y: parsed.y });
          }
        }
      }
      if (saved?.hidden === true) hidden.set(true);
      if (saved?.muted === true) muted.set(true);
    } catch {}
  })();

  let dragOrigin = { x: 0, y: 0 };
  let movedOverThreshold = false;
  let lastClickAt = 0;

  const responder = PanResponder.create({
    onStartShouldSetPanResponder: () => true,
    onMoveShouldSetPanResponder: () => true,
    onPanResponderGrant: () => {
      dragOrigin = clampedPos();
      movedOverThreshold = false;
      dragging.set(true);
      contextMenuOpen.set(false);
    },
    onPanResponderMove: (_ev: any, g: { dx: number; dy: number }) => {
      if (Math.hypot(g.dx, g.dy) > DRAG_THRESHOLD_PX) {
        movedOverThreshold = true;
      }
      if (movedOverThreshold) {
        const vp = windowSize();
        const w = vp.width || 1280;
        const h = vp.height || 800;
        pos.set({
          x: clamp(dragOrigin.x + g.dx, 8, Math.max(8, w - PET_SIZE - 8)),
          y: clamp(dragOrigin.y + g.dy, 44, Math.max(44, h - PET_SIZE - 8)),
        });
      }
    },
    onPanResponderRelease: () => {
      dragging.set(false);
      if (movedOverThreshold) {
        persistPos(clampedPos());
        return;
      }
      // Click / double-click disambiguation
      const now = Date.now();
      if (now - lastClickAt < 320) {
        lastClickAt = 0;
        bubbleOpen.set(false);
        consoleOpen.set(true);
      } else {
        lastClickAt = now;
        bubbleOpen.set(!bubbleOpen());
      }
    },
    onPanResponderTerminate: () => {
      dragging.set(false);
    },
  });

  // Smart quadrant positioning for L1 bubble so it never clips outside viewport
  const bubbleStyle = () => {
    const vp = windowSize();
    const w = vp.width || 1280;
    const h = vp.height || 800;
    const p = clampedPos();
    const openLeft = p.x + PET_SIZE / 2 > w / 2;
    const openUp = p.y + PET_SIZE / 2 > h / 2;
    const rawLeft = openLeft ? p.x - BUBBLE_W - 10 : p.x + PET_SIZE + 10;
    const rawTop = openUp ? p.y + PET_SIZE - BUBBLE_H : p.y;
    const left = clamp(rawLeft, 12, Math.max(12, w - BUBBLE_W - 12));
    const top = clamp(rawTop, 48, Math.max(48, h - BUBBLE_H - 12));
    return {
      position: "absolute" as const,
      left,
      top,
      zIndex: 82,
    };
  };

  const menuStyle = () => {
    const vp = windowSize();
    const w = vp.width || 1280;
    const h = vp.height || 800;
    const p = clampedPos();
    const left = clamp(p.x - 150, 12, Math.max(12, w - 188));
    const top = clamp(p.y - 160, 48, Math.max(48, h - 180));
    return {
      position: "absolute" as const,
      left,
      top,
      width: 176,
      zIndex: 86,
      backgroundColor: colors.popover,
      borderColor: colors.border,
      boxShadow: "0 10px 28px rgba(0, 0, 0, 0.3)",
    };
  };

  const bridge: CompanionHostBridge = {
    ...props.bridge,
    onOpenConsole: (cid) => {
      bubbleOpen.set(false);
      contextMenuOpen.set(false);
      if (cid) consoleConvId.set(cid);
      consoleOpen.set(true);
    },
    onCloseBubble: () => bubbleOpen.set(false),
    onCloseConsole: () => consoleOpen.set(false),
    onHidePet: () => {
      hidden.set(true);
      bubbleOpen.set(false);
      contextMenuOpen.set(false);
      void call("v1.companion.state.set", { hidden: true }).catch(() => {});
    },
    onResetPosition: () => {
      const next = defaultPos();
      // Avoid preview dock corner if viewport is wide
      const vp = windowSize();
      if ((vp.width || 1280) > PREVIEW_DOCK_AVOID_W + 200) {
        next.x = Math.max(16, next.x);
      }
      pos.set(next);
      persistPos(next);
      contextMenuOpen.set(false);
    },
  };

  // Expose toggle/show events from app keymap (Mod+Shift+E)
  const externalToggle = (props.bridge as any).__registerWebController;
  if (typeof externalToggle === "function") {
    externalToggle({
      toggleBubble: () => {
        if (hidden()) hidden.set(false);
        bubbleOpen.set(!bubbleOpen());
      },
      openConsole: () => {
        if (hidden()) hidden.set(false);
        bubbleOpen.set(false);
        consoleOpen.set(true);
      },
      resetPosition: () => {
        hidden.set(false);
        bridge.onResetPosition?.();
      },
      closeTopLayer: () => {
        if (contextMenuOpen()) {
          contextMenuOpen.set(false);
          return true;
        }
        if (bubbleOpen()) {
          bubbleOpen.set(false);
          return true;
        }
        if (consoleOpen()) {
          consoleOpen.set(false);
          return true;
        }
        return false;
      },
    });
  }

  return (
    <>
      {/* L1 Backdrop to close on outside click */}
      <If when={bubbleOpen() || contextMenuOpen()}>
        <View
          testID="pixel-ewe-l1-backdrop"
          class="absolute inset-0"
          style={{ zIndex: 80, backgroundColor: "transparent" }}
          onPress={() => {
            bubbleOpen.set(false);
            contextMenuOpen.set(false);
          }}
        />
      </If>

      {/* L0 Floating Sheep */}
      <If when={!hidden()}>
        <View
          testID="pixel-ewe-floating-anchor"
          {...responder.panHandlers}
          onContextMenu={(ev: any) => {
            ev?.preventDefault?.();
            bubbleOpen.set(false);
            contextMenuOpen.set(!contextMenuOpen());
          }}
          style={{
            position: "absolute",
            left: clampedPos().x,
            top: clampedPos().y,
            width: PET_SIZE,
            height: PET_SIZE,
            zIndex: 84,
          }}
        >
          <SheepAvatar
            size={PET_SIZE}
            muted={muted()}
            active={bubbleOpen() || consoleOpen() || dragging()}
          />
        </View>
      </If>

      {/* L0 Right-click Context Menu */}
      <If when={contextMenuOpen()}>
        <View
          testID="pixel-ewe-context-menu"
          class="flex-col p-1 rounded-xl border gap-0.5"
          style={menuStyle()}
        >
          <Button
            variant="ghost"
            label="展开 @ewe 控制面"
            onPress={() => bridge.onOpenConsole?.()}
          />
          <Button
            variant="ghost"
            label={muted() ? "开启状态提醒" : "静音状态提醒"}
            onPress={() => {
              const next = !muted();
              muted.set(next);
              contextMenuOpen.set(false);
              void call("v1.companion.state.set", { muted: next }).catch(() => {});
            }}
          />
          <Button
            variant="ghost"
            label="重置小羊位置"
            onPress={() => bridge.onResetPosition?.()}
          />
          <Button
            variant="ghost"
            label="隐藏小羊"
            onPress={() => bridge.onHidePet?.()}
          />
        </View>
      </If>

      {/* L1 Smart Quadrant Bubble */}
      <If when={bubbleOpen() && !consoleOpen()}>
        <View style={bubbleStyle()}>
          <EweBubble bridge={bridge} />
        </View>
      </If>

      {/* L2 Full-Viewport Overlay Console (Web / Linux) */}
      <If when={consoleOpen()}>
        <View
          testID="pixel-ewe-l2-overlay"
          class="absolute inset-0 flex-col p-4"
          style={{
            zIndex: 92,
            backgroundColor: "rgba(0, 0, 0, 0.56)",
          }}
        >
          <View
            class="flex-1 flex-col rounded-2xl border overflow-hidden min-w-0 min-h-0"
            style={{
              backgroundColor: colors.background,
              borderColor: colors.border,
              boxShadow: "0 20px 56px rgba(0, 0, 0, 0.45)",
            }}
          >
            <EweConsole
              bridge={bridge}
              initialConversationId={consoleConvId()}
              standaloneWindow={false}
            />
          </View>
        </View>
      </If>
    </>
  );
}

export default function EweCompanionEntry() {
  const props = usePanelProps() as {
    mode?: "web-floating" | "l0-pet" | "l1-bubble" | "l2-console";
    bridge?: CompanionHostBridge;
    muted?: boolean;
    noticeText?: string | null;
    active?: boolean;
    initialConversationId?: string | null;
  };
  const mode = props.mode ?? "web-floating";
  const bridge = props.bridge ?? {};

  if (mode === "l0-pet") {
    return (
      <SheepAvatar
        size={52}
        muted={props.muted}
        noticeText={props.noticeText}
        active={props.active}
      />
    );
  }
  if (mode === "l1-bubble") {
    return <EweBubble bridge={bridge} />;
  }
  if (mode === "l2-console") {
    return (
      <EweConsole
        bridge={bridge}
        initialConversationId={props.initialConversationId}
        standaloneWindow={true}
      />
    );
  }
  return <WebFloatingCompanion bridge={bridge} />;
}
