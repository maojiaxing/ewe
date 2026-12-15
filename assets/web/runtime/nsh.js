// NSH 宿主模块 (`nsh`)：提供 signal / split / mount / host 与原语兜底导出

import {
  batch,
  computed,
  effect,
  merge,
  onCleanup,
  signal,
  split,
  untrack,
} from "./reactive.js";
import { append, bindProp, element, mountRoot, prop, spread } from "./nsh-rt.js";

export { batch, computed, effect, merge, onCleanup, signal, split, untrack };

// 与父壳层通信的全局运行时句柄（由 mod-frame.html 在执行 Mod 前注入）
function getBridge() {
  if (!window.__EWE_NSH_BRIDGE__) {
    throw new Error("NSH host bridge is not initialized");
  }
  return window.__EWE_NSH_BRIDGE__;
}

export const host = {
  get params() {
    return getBridge().params || {};
  },
  call(method, data = {}) {
    return getBridge().call(method, data);
  },
  on(eventName, handler) {
    return getBridge().on(eventName, handler);
  },
  emit(eventName, payload) {
    return getBridge().emit?.(eventName, payload);
  },
};

export function mount(AppFn) {
  const bridge = getBridge();
  const dispose = mountRoot(AppFn, bridge.rootEl);
  bridge.registerDisposer(dispose);
  return dispose;
}

// 供动态引用 `<C />` 或非 JSX 直接调用时的原语兜底组件
function makePrimitiveComponent(tag) {
  return function Primitive(props) {
    const el = element(tag);
    if (props) {
      spread(el, props);
      if ("children" in props) {
        append(el, () => props.children);
      }
    }
    return el;
  };
}

export const View = makePrimitiveComponent("view");
export const Text = makePrimitiveComponent("text");
export const Scroll = makePrimitiveComponent("scroll");
export const Image = makePrimitiveComponent("image");
Image.prefetch = () => Promise.resolve();
export const Overlay = makePrimitiveComponent("view");

export const Platform = {
  OS: "web",
  isWeb: true,
  isDesktop: false,
};
