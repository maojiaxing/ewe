// NSH 编译器目标运行时 (`nsh:rt`)：对应 nsh-bundler 0.9.0 JSX 编译输出

import {
  computed,
  createRoot,
  disposeOwner,
  effect,
  merge,
  onCleanup,
  untrack,
} from "./reactive.js";
import { expandNshStyle, resolveClassStyle } from "./tailwind.js";

export { merge };

const MOUNTABLE_SYM = Symbol("nsh.mountable");

function isEventName(name) {
  return name.length > 2 && name.startsWith("on") && name[2] >= "A" && name[2] <= "Z";
}

function syncElementStyles(el) {
  const state = el.__nsh;
  if (!state) return;

  const classMap = resolveClassStyle(state.classStr || "");
  const extraMap = expandNshStyle(state.styleObj || {});
  const merged = { ...classMap, ...extraMap };

  // Image tintColor 特殊渲染（单色 SVG 矢量图标着色）
  if (state.tag === "image") {
    const tint = merged.tintColor;
    delete merged.tintColor;
    applyCssProps(el, merged, state);
    updateImageVisual(el, state.src, tint);
    return;
  }

  // Input placeholderColor 通过 CSS 变量传入
  if (state.tag === "input") {
    const phColor = merged.placeholderColor;
    delete merged.placeholderColor;
    if (phColor) {
      el.style.setProperty("--nsh-placeholder", phColor);
    } else {
      el.style.removeProperty("--nsh-placeholder");
    }
    applyCssProps(el, merged, state);
    return;
  }

  applyCssProps(el, merged, state);
}

function applyCssProps(el, nextMap, state) {
  const prevKeys = state.appliedStyleKeys || [];
  for (const k of prevKeys) {
    if (!(k in nextMap)) {
      el.style[k] = "";
    }
  }
  const nextKeys = Object.keys(nextMap);
  for (const k of nextKeys) {
    const v = nextMap[k];
    if (el.style[k] !== v) {
      el.style[k] = v;
    }
  }
  state.appliedStyleKeys = nextKeys;
}

function updateImageVisual(el, src, tintColor) {
  const state = el.__nsh;
  state.tintColor = tintColor || "";
  if (!src) {
    el.style.backgroundColor = "";
    el.style.maskImage = "";
    el.style.webkitMaskImage = "";
    if (state.imgEl) {
      state.imgEl.remove();
      state.imgEl = null;
    }
    return;
  }
  if (tintColor) {
    if (state.imgEl) {
      state.imgEl.remove();
      state.imgEl = null;
    }
    const cssUrl = `url("${src.replace(/"/g, '\\"')}")`;
    el.style.backgroundColor = tintColor;
    el.style.maskImage = cssUrl;
    el.style.webkitMaskImage = cssUrl;
    el.style.maskRepeat = "no-repeat";
    el.style.webkitMaskRepeat = "no-repeat";
    el.style.maskPosition = "center";
    el.style.webkitMaskPosition = "center";
    el.style.maskSize = "contain";
    el.style.webkitMaskSize = "contain";
  } else {
    el.style.maskImage = "";
    el.style.webkitMaskImage = "";
    if (!state.imgEl) {
      const img = document.createElement("img");
      img.className = "nsh-image-img";
      img.draggable = false;
      el.appendChild(img);
      state.imgEl = img;
    }
    if (state.imgEl.src !== src) {
      state.imgEl.src = src;
    }
  }
}

function autoResizeTextarea(field) {
  if (!field || field.tagName !== "TEXTAREA") return;
  field.style.height = "auto";
  const next = Math.min(Math.max(field.scrollHeight, 22), 200);
  field.style.height = `${next}px`;
}

function buildInputField(hostEl, multiline) {
  const state = hostEl.__nsh;
  const prev = state.fieldEl;
  const currentValue = prev ? prev.value : state.value ?? state.defaultValue ?? "";
  const field = document.createElement(multiline ? "textarea" : "input");
  field.className = "nsh-input-field";
  if (multiline) {
    field.rows = 1;
  } else {
    field.type = state.inputType || "text";
  }
  field.value = currentValue;
  if (state.placeholder) field.placeholder = state.placeholder;
  if (state.disabled) field.disabled = true;

  let composing = false;
  field.addEventListener("compositionstart", () => {
    composing = true;
  });
  field.addEventListener("compositionend", () => {
    composing = false;
    state.value = field.value;
    if (multiline) autoResizeTextarea(field);
    if (typeof state.onChange === "function") {
      state.onChange({ value: field.value, text: field.value });
    }
  });
  field.addEventListener("input", () => {
    state.value = field.value;
    if (multiline) autoResizeTextarea(field);
    if (composing) return;
    if (typeof state.onChange === "function") {
      state.onChange({ value: field.value, text: field.value });
    }
  });
  field.addEventListener("keydown", (e) => {
    if (e.key !== "Enter" || composing || e.isComposing) return;
    if (multiline) {
      // 有 onSubmit 时：Enter 提交，Shift+Enter 换行；无 onSubmit 时保持自然换行
      if (typeof state.onSubmit === "function" && !e.shiftKey) {
        e.preventDefault();
        state.onSubmit({ text: field.value, value: field.value });
      }
    } else if (typeof state.onSubmit === "function") {
      e.preventDefault();
      state.onSubmit({ text: field.value, value: field.value });
    }
  });

  if (prev) prev.replaceWith(field);
  else hostEl.appendChild(field);
  state.fieldEl = field;
  state.multiline = Boolean(multiline);
  if (multiline) {
    queueMicrotask(() => autoResizeTextarea(field));
  }
}

export function element(tag) {
  let el;
  if (tag === "text") {
    el = document.createElement("span");
    el.className = "nsh-text";
  } else if (tag === "scroll") {
    el = document.createElement("div");
    el.className = "nsh-scroll";
  } else if (tag === "image") {
    el = document.createElement("span");
    el.className = "nsh-image";
  } else if (tag === "input") {
    el = document.createElement("div");
    el.className = "nsh-input-box";
  } else {
    el = document.createElement("div");
    el.className = tag === "view" ? "nsh-view" : `nsh-${tag}`;
  }

  el.__nsh = {
    tag,
    classStr: "",
    styleObj: null,
    appliedStyleKeys: [],
    handlers: new Map(),
  };

  if (tag === "input") {
    buildInputField(el, false);
  }
  return el;
}

export function text(str) {
  return document.createTextNode(str == null ? "" : String(str));
}

export function prop(el, name, value) {
  if (!el || !el.__nsh) return;
  const state = el.__nsh;

  if (name === "class" || name === "className") {
    state.classStr = value == null ? "" : String(value);
    syncElementStyles(el);
    return;
  }
  if (name === "style") {
    state.styleObj = value && typeof value === "object" ? value : null;
    syncElementStyles(el);
    return;
  }
  if (name === "testID" || name === "id") {
    if (value != null) el.setAttribute(name === "id" ? "id" : "data-testid", String(value));
    return;
  }
  if (name === "accessibilityLabel") {
    if (value != null) el.setAttribute("aria-label", String(value));
    else el.removeAttribute("aria-label");
    return;
  }
  if (name === "numberOfLines") {
    const n = Number(value);
    if (n > 0) {
      el.style.display = "-webkit-box";
      el.style.webkitLineClamp = String(n);
      el.style.webkitBoxOrient = "vertical";
      el.style.overflow = "hidden";
    }
    return;
  }
  if (name === "selectable") {
    el.style.userSelect = value ? "text" : "none";
    return;
  }

  // Image 专有属性
  if (state.tag === "image" && (name === "src" || name === "source")) {
    state.src = typeof value === "string" ? value : value?.uri ?? "";
    updateImageVisual(el, state.src, state.tintColor);
    return;
  }

  // Input 专有属性
  if (state.tag === "input") {
    if (name === "multiline") {
      const nextMulti = Boolean(value);
      if (state.multiline !== nextMulti) {
        buildInputField(el, nextMulti);
      }
      return;
    }
    if (name === "value") {
      const next = value == null ? "" : String(value);
      state.value = next;
      if (state.fieldEl && state.fieldEl.value !== next) {
        state.fieldEl.value = next;
        if (state.multiline) autoResizeTextarea(state.fieldEl);
      }
      return;
    }
    if (name === "defaultValue") {
      state.defaultValue = value == null ? "" : String(value);
      if (state.fieldEl && !state.fieldEl.value) {
        state.fieldEl.value = state.defaultValue;
      }
      return;
    }
    if (name === "placeholder") {
      state.placeholder = value == null ? "" : String(value);
      if (state.fieldEl) state.fieldEl.placeholder = state.placeholder;
      return;
    }
    if (name === "disabled") {
      state.disabled = Boolean(value);
      if (state.fieldEl) state.fieldEl.disabled = state.disabled;
      el.style.opacity = state.disabled ? "0.55" : "";
      return;
    }
    if (name === "onChange") {
      state.onChange = typeof value === "function" ? value : null;
      return;
    }
    if (name === "onSubmit") {
      state.onSubmit = typeof value === "function" ? value : null;
      return;
    }
  }

  // 通用事件处理
  if (isEventName(name)) {
    const domEvt = mapEventName(name);
    if (!domEvt) return;
    const prev = state.handlers.get(name);
    if (prev) {
      el.removeEventListener(domEvt, prev);
      state.handlers.delete(name);
    }
    if (typeof value === "function") {
      const listener = (e) => value(e);
      el.addEventListener(domEvt, listener);
      state.handlers.set(name, listener);
      if (name === "onPress") {
        el.style.cursor = "pointer";
      }
    }
    return;
  }

  if (name === "disabled") {
    el.setAttribute("aria-disabled", value ? "true" : "false");
    el.style.pointerEvents = value ? "none" : "";
    return;
  }

  if (name === "ref") {
    ref(value, el);
  }
}

function mapEventName(name) {
  if (name === "onPress" || name === "onClick") return "click";
  if (name === "onMouseEnter" || name === "onHoverIn") return "mouseenter";
  if (name === "onMouseLeave" || name === "onHoverOut") return "mouseleave";
  if (name === "onFocus") return "focus";
  if (name === "onBlur") return "blur";
  if (name === "onKeyDown") return "keydown";
  if (name === "onScroll") return "scroll";
  return null;
}

export function bindProp(el, name, fn) {
  if (typeof fn !== "function") {
    prop(el, name, fn);
    return;
  }
  effect(() => {
    prop(el, name, fn());
  });
}

export function spread(el, propsObj) {
  if (!propsObj || typeof propsObj !== "object") return;
  const keys = Object.keys(propsObj);
  for (const k of keys) {
    if (k === "children") continue;
    const desc = Object.getOwnPropertyDescriptor(propsObj, k);
    if (desc && typeof desc.get === "function") {
      bindProp(el, k, () => propsObj[k]);
    } else if (isEventName(k)) {
      prop(el, k, propsObj[k]);
    } else {
      bindProp(el, k, () => propsObj[k]);
    }
  }
}

function flattenNodes(val, out) {
  if (val === null || val === undefined || typeof val === "boolean") return;
  if (Array.isArray(val)) {
    for (const item of val) flattenNodes(item, out);
    return;
  }
  if (typeof val === "function") {
    if (val[MOUNTABLE_SYM]) {
      out.push(val);
      return;
    }
    flattenNodes(val(), out);
    return;
  }
  if (val instanceof Node) {
    out.push(val);
    return;
  }
  out.push(document.createTextNode(String(val)));
}

function mountList(parent, items, anchor) {
  const inserted = [];
  for (const item of items) {
    if (typeof item === "function" && item[MOUNTABLE_SYM]) {
      const subNodes = item(parent, anchor);
      for (const n of subNodes) inserted.push(n);
    } else if (item instanceof Node) {
      parent.insertBefore(item, anchor);
      inserted.push(item);
    }
  }
  return inserted;
}

export function append(parent, child) {
  if (!parent || child === null || child === undefined || typeof child === "boolean") return;
  if (typeof child === "function") {
    if (child[MOUNTABLE_SYM]) {
      child(parent, null);
      return;
    }
    insert(parent, child, null);
    return;
  }
  if (Array.isArray(child)) {
    for (const c of child) append(parent, c);
    return;
  }
  if (child instanceof Node) {
    parent.appendChild(child);
    return;
  }
  parent.appendChild(document.createTextNode(String(child)));
}

export function insert(parent, value, marker = null) {
  if (!parent) return;
  if (typeof value !== "function") {
    const items = [];
    flattenNodes(value, items);
    mountList(parent, items, marker);
    return;
  }
  if (value[MOUNTABLE_SYM]) {
    value(parent, marker);
    return;
  }

  const anchor = document.createComment("nsh-ins");
  parent.insertBefore(anchor, marker);
  let currentNodes = [];

  effect(() => {
    const resolved = value();
    for (const n of currentNodes) {
      if (n.parentNode === parent) parent.removeChild(n);
    }
    const items = [];
    flattenNodes(resolved, items);
    currentNodes = mountList(parent, items, anchor);
  });

  onCleanup(() => {
    for (const n of currentNodes) {
      if (n.parentNode === parent) parent.removeChild(n);
    }
    if (anchor.parentNode === parent) parent.removeChild(anchor);
  });
}

export function component(Comp, props) {
  return untrack(() => Comp(props || {}));
}

export function cond(whenFn, thenFn, elseFn) {
  const mountable = (parent, marker) => {
    const anchor = document.createComment("nsh-if");
    parent.insertBefore(anchor, marker);
    const branch = computed(() => Boolean(whenFn()));
    let currentNodes = [];

    effect(() => {
      const show = branch();
      for (const n of currentNodes) {
        if (n.parentNode === parent) parent.removeChild(n);
      }
      const next = show
        ? untrack(() => (typeof thenFn === "function" ? thenFn() : thenFn))
        : elseFn
          ? untrack(() => (typeof elseFn === "function" ? elseFn() : elseFn))
          : null;
      const items = [];
      flattenNodes(next, items);
      currentNodes = mountList(parent, items, anchor);
    });

    onCleanup(() => {
      for (const n of currentNodes) {
        if (n.parentNode === parent) parent.removeChild(n);
      }
      if (anchor.parentNode === parent) parent.removeChild(anchor);
    });

    return [anchor];
  };
  mountable[MOUNTABLE_SYM] = true;
  return mountable;
}

export function each(ofFn, renderFn, keyFn) {
  const mountable = (parent, marker) => {
    const anchor = document.createComment("nsh-each");
    parent.insertBefore(anchor, marker);
    let currentNodes = [];

    effect(() => {
      const raw = ofFn();
      const arr = Array.isArray(raw) ? raw : [];
      for (const n of currentNodes) {
        if (n.parentNode === parent) parent.removeChild(n);
      }
      const items = [];
      for (let i = 0; i < arr.length; i++) {
        const item = arr[i];
        const idx = i;
        const rendered = untrack(() => renderFn(() => item, () => idx));
        flattenNodes(rendered, items);
      }
      currentNodes = mountList(parent, items, anchor);
    });

    onCleanup(() => {
      for (const n of currentNodes) {
        if (n.parentNode === parent) parent.removeChild(n);
      }
      if (anchor.parentNode === parent) parent.removeChild(anchor);
    });

    return [anchor];
  };
  mountable[MOUNTABLE_SYM] = true;
  return mountable;
}

export function list(props) {
  const itemsFn = () => (Array.isArray(props?.each) ? props.each : []);
  const renderFn = typeof props?.children === "function" ? props.children : () => null;
  const container = element("scroll");
  if (props?.class || props?.className) {
    prop(container, "class", props.class || props.className);
  }
  if (props?.style) {
    prop(container, "style", props.style);
  }
  append(container, each(itemsFn, renderFn, props?.key));
  return container;
}

export function ref(target, node) {
  if (!target) return false;
  if (typeof target === "function") {
    if (target.__isSignal && typeof target.set === "function") {
      target.set(node);
    } else {
      target(node);
    }
    return true;
  }
  return false;
}

export function setup() {}
export function target() {}
export function i18n() {}
export function metaUrl(relPath) {
  try {
    return new URL(relPath || "", window.location.href).href;
  } catch {
    return relPath || "";
  }
}

export function mountRoot(AppFn, containerEl) {
  const host = containerEl || document.getElementById("root") || document.body;
  host.innerHTML = "";
  let dispose = null;
  createRoot((d) => {
    dispose = d;
    const tree = typeof AppFn === "function" ? component(AppFn, {}) : AppFn;
    append(host, tree);
  });
  return () => {
    if (dispose) dispose();
    host.innerHTML = "";
  };
}
