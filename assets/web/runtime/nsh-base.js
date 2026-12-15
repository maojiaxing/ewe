// NSH 基础控件库 (`nsh/base`)：Button / Input / Link / Select / TextView

import { effect, onCleanup, signal, split, untrack } from "./reactive.js";
import { append, bindProp, element, insert, prop, spread } from "./nsh-rt.js";
import { expandNshStyle, resolveClassStyle } from "./tailwind.js";

function applyMergedStyles(el, classStr, styleObj) {
  const merged = {
    ...resolveClassStyle(classStr || ""),
    ...expandNshStyle(styleObj || {}),
  };
  for (const [k, v] of Object.entries(merged)) {
    el.style[k] = v;
  }
}

/**
 * `<Button>`：语义化原生按钮，支持 `onPress`、`disabled`、`title`、任意子元素与响应式 `class`/`style`
 */
export function Button(props) {
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "nsh-button";

  btn.__nsh = {
    tag: "button",
    classStr: "",
    styleObj: null,
    appliedStyleKeys: [],
    handlers: new Map(),
  };

  effect(() => {
    const cls = props.class ?? props.className ?? "";
    const sty = props.style ?? null;
    prop(btn, "class", cls);
    prop(btn, "style", sty);
  });

  effect(() => {
    btn.disabled = Boolean(props.disabled);
    btn.style.opacity = props.disabled ? "0.5" : btn.__nsh.styleObj?.opacity ?? "";
  });

  effect(() => {
    if (props.accessibilityLabel) {
      btn.setAttribute("aria-label", String(props.accessibilityLabel));
    }
    if (props.title && !props.children) {
      btn.setAttribute("title", String(props.title));
    }
  });

  btn.addEventListener("click", (e) => {
    if (btn.disabled) return;
    if (typeof props.onPress === "function") {
      props.onPress(e);
    } else if (typeof props.onClick === "function") {
      props.onClick(e);
    }
  });

  insert(btn, () => {
    const ch = props.children;
    if (ch !== undefined && ch !== null) return ch;
    return props.title ?? null;
  });

  return btn;
}

/**
 * `<Input>`：兜底组件导出（JSX 中 `<Input />` 通常已被 nsh-bundler 直接降级为 element("input")）
 */
export function Input(props) {
  const el = element("input");
  spread(el, props);
  return el;
}

/**
 * `<Link>`：语义化超链接
 */
export function Link(props) {
  const a = document.createElement("a");
  a.className = "nsh-link";
  a.__nsh = {
    tag: "link",
    classStr: "",
    styleObj: null,
    appliedStyleKeys: [],
    handlers: new Map(),
  };

  effect(() => {
    prop(a, "class", props.class ?? props.className ?? "");
    prop(a, "style", props.style ?? null);
  });

  effect(() => {
    a.href = props.href || "#";
    if (props.openWith === "system" || (props.href && /^https?:\/\//i.test(props.href))) {
      a.target = "_blank";
      a.rel = "noopener noreferrer";
    }
  });

  a.addEventListener("click", (e) => {
    if (props.disabled) {
      e.preventDefault();
      return;
    }
    if (typeof props.onOpen === "function") {
      e.preventDefault();
      props.onOpen({ href: props.href || "" });
    }
  });

  insert(a, () => props.children ?? props.title ?? props.href ?? "");
  return a;
}

/**
 * `<Select>`：完整支持自定义 trigger、searchable 过滤、分组、键盘 Escape / 点击外部关闭与智能上/下弹出定位
 */
export function Select(props) {
  const wrap = document.createElement("div");
  wrap.className = "nsh-select-wrap";

  const triggerBtn = document.createElement("button");
  triggerBtn.type = "button";
  triggerBtn.className = "nsh-select-trigger";
  wrap.appendChild(triggerBtn);

  const open = signal(false);
  const query = signal("");
  let popupEl = null;

  const close = () => {
    if (!open.peek()) return;
    open.set(false);
    query.set("");
  };

  const removePopup = () => {
    if (popupEl) {
      popupEl.remove();
      popupEl = null;
    }
  };

  const renderTriggerContent = () => {
    if (props.trigger !== undefined && props.trigger !== null) {
      return props.trigger;
    }
    const items = Array.isArray(props.items) ? props.items : [];
    const matched = items.find((i) => i.value === (props.value ?? ""));
    return matched?.title || props.placeholder || "Select";
  };

  insert(triggerBtn, renderTriggerContent);

  effect(() => {
    triggerBtn.disabled = Boolean(props.disabled);
    triggerBtn.style.opacity = props.disabled ? "0.5" : "";
  });

  triggerBtn.addEventListener("click", (e) => {
    e.stopPropagation();
    if (props.disabled) return;
    open.set(!open.peek());
  });

  const onDocClick = (e) => {
    if (!open.peek()) return;
    if (wrap.contains(e.target) || (popupEl && popupEl.contains(e.target))) return;
    close();
  };
  const onDocKeyDown = (e) => {
    if (e.key === "Escape" && open.peek()) {
      e.stopPropagation();
      close();
    }
  };
  document.addEventListener("mousedown", onDocClick, true);
  document.addEventListener("keydown", onDocKeyDown, true);

  onCleanup(() => {
    removePopup();
    document.removeEventListener("mousedown", onDocClick, true);
    document.removeEventListener("keydown", onDocKeyDown, true);
  });

  effect(() => {
    const isOpen = open();
    removePopup();
    if (!isOpen) return;

    const popup = document.createElement("div");
    popup.className = "nsh-select-popup";
    applyMergedStyles(popup, props.popupClass, props.popupStyle);

    // 可选搜索框
    let searchInput = null;
    if (props.searchable) {
      searchInput = document.createElement("input");
      searchInput.type = "text";
      searchInput.className = "nsh-select-search";
      searchInput.placeholder = props.searchPlaceholder || "Filter...";
      searchInput.value = query.peek();
      searchInput.style.color = props.itemStyle?.color || "inherit";
      searchInput.style.borderColor = props.popupStyle?.borderColor || "rgba(128,128,128,0.28)";
      searchInput.addEventListener("input", () => query.set(searchInput.value));
      popup.appendChild(searchInput);
    }

    const listEl = document.createElement("div");
    listEl.className = "nsh-select-list";
    popup.appendChild(listEl);

    const renderItems = () => {
      const items = Array.isArray(props.items) ? props.items : [];
      const q = query().trim().toLowerCase();
      const filtered = q
        ? items.filter(
            (it) =>
              String(it.title || "").toLowerCase().includes(q) ||
              String(it.value || "").toLowerCase().includes(q)
          )
        : items;

      listEl.innerHTML = "";
      if (filtered.length === 0) {
        const empty = document.createElement("div");
        empty.className = "nsh-select-empty";
        empty.textContent = "No matching options";
        listEl.appendChild(empty);
        return;
      }

      let lastGroup = null;
      for (const item of filtered) {
        if (item.group && item.group !== lastGroup) {
          lastGroup = item.group;
          const grp = document.createElement("div");
          grp.className = "nsh-select-group";
          grp.textContent = item.group;
          listEl.appendChild(grp);
        }
        const opt = document.createElement("button");
        opt.type = "button";
        opt.className = "nsh-select-item";
        const isSelected = (props.value ?? "") === item.value;
        if (isSelected) opt.classList.add("is-selected");
        if (item.disabled) opt.disabled = true;
        applyMergedStyles(opt, props.itemClass, props.itemStyle);

        const labelSpan = document.createElement("span");
        labelSpan.className = "nsh-select-item-label";
        labelSpan.textContent = item.title;
        opt.appendChild(labelSpan);

        if (isSelected) {
          const mark = document.createElement("span");
          mark.className = "nsh-select-check";
          mark.textContent = "✓";
          opt.appendChild(mark);
        }

        opt.addEventListener("click", (e) => {
          e.stopPropagation();
          if (item.disabled) return;
          close();
          if (typeof props.onChange === "function") {
            props.onChange(item.value);
          }
        });
        listEl.appendChild(opt);
      }
    };

    effect(renderItems);

    document.body.appendChild(popup);
    popupEl = popup;

    // 根据触发器位置智能选择向上或向下展开，避免被视口裁切
    const rect = triggerBtn.getBoundingClientRect();
    const popWidth = Math.max(rect.width, 190);
    const maxW = Math.min(popWidth, window.innerWidth - 16);
    popup.style.minWidth = `${maxW}px`;
    popup.style.maxWidth = `${Math.min(340, window.innerWidth - 16)}px`;

    const spaceBelow = window.innerHeight - rect.bottom - 10;
    const spaceAbove = rect.top - 10;
    const estimatedHeight = Math.min(popup.scrollHeight || 220, 260);
    const openUp = spaceBelow < estimatedHeight && spaceAbove > spaceBelow;

    let left = rect.left;
    if (left + maxW > window.innerWidth - 8) {
      left = Math.max(8, window.innerWidth - maxW - 8);
    }
    popup.style.left = `${left}px`;
    if (openUp) {
      popup.style.bottom = `${window.innerHeight - rect.top + 6}px`;
      popup.style.top = "auto";
    } else {
      popup.style.top = `${rect.bottom + 6}px`;
      popup.style.bottom = "auto";
    }

    if (searchInput) {
      setTimeout(() => searchInput.focus(), 0);
    }
  });

  return wrap;
}

// =========================================================================
// `<TextView>`：安全 Markdown 渲染器（支持标题 / 列表 / 引用 / 代码块复制 / 主题 styles）
// =========================================================================

function escapeHtml(raw) {
  return String(raw ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function renderInlineMarkdown(raw) {
  let html = escapeHtml(raw);
  html = html.replace(/`([^`\n]+)`/g, "<code class=\"nsh-md-code\">$1</code>");
  html = html.replace(/\*\*([^*]+)\*\*/g, "<strong class=\"nsh-md-strong\">$1</strong>");
  html = html.replace(/\*([^*]+)\*/g, "<em>$1</em>");
  html = html.replace(
    /\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g,
    '<a class="nsh-md-link" href="$2" target="_blank" rel="noopener noreferrer">$1</a>'
  );
  return html;
}

function renderMarkdownBlocks(raw) {
  const lines = String(raw ?? "").replace(/\r\n/g, "\n").split("\n");
  const out = [];
  let inCode = false;
  let codeLang = "";
  let codeLines = [];
  let paraLines = [];
  let listItems = [];

  const flushPara = () => {
    if (!paraLines.length) return;
    out.push(`<p class="nsh-md-p">${paraLines.map(renderInlineMarkdown).join("<br/>")}</p>`);
    paraLines = [];
  };

  const flushList = () => {
    if (!listItems.length) return;
    out.push(`<ul class="nsh-md-ul">${listItems.join("")}</ul>`);
    listItems = [];
  };

  const flushCode = () => {
    const codeText = codeLines.join("\n");
    const encoded = encodeURIComponent(codeText);
    const langTag = codeLang ? `<span class="nsh-md-lang">${escapeHtml(codeLang)}</span>` : "";
    out.push(
      `<div class="nsh-md-codeblock">` +
        `<div class="nsh-md-codebar">${langTag}<button type="button" class="nsh-md-copy" data-code="${encoded}">Copy</button></div>` +
        `<pre class="nsh-md-pre"><code>${escapeHtml(codeText)}</code></pre>` +
      `</div>`
    );
    codeLines = [];
    codeLang = "";
  };

  for (const line of lines) {
    const fence = line.match(/^```(.*)$/);
    if (fence) {
      flushPara();
      flushList();
      if (inCode) {
        flushCode();
        inCode = false;
      } else {
        inCode = true;
        codeLang = fence[1].trim();
      }
      continue;
    }
    if (inCode) {
      codeLines.push(line);
      continue;
    }
    if (!line.trim()) {
      flushPara();
      flushList();
      continue;
    }
    const h = line.match(/^(#{1,3})\s+(.+)$/);
    if (h) {
      flushPara();
      flushList();
      const lvl = h[1].length;
      out.push(`<h${lvl} class="nsh-md-h${lvl}">${renderInlineMarkdown(h[2])}</h${lvl}>`);
      continue;
    }
    const bq = line.match(/^>\s?(.*)$/);
    if (bq) {
      flushPara();
      flushList();
      out.push(`<blockquote class="nsh-md-bq">${renderInlineMarkdown(bq[1])}</blockquote>`);
      continue;
    }
    const li = line.match(/^\s*[-*]\s+(.+)$/);
    if (li) {
      flushPara();
      listItems.push(`<li class="nsh-md-li">${renderInlineMarkdown(li[1])}</li>`);
      continue;
    }
    const oli = line.match(/^\s*\d+\.\s+(.+)$/);
    if (oli) {
      flushPara();
      listItems.push(`<li class="nsh-md-li">${renderInlineMarkdown(oli[1])}</li>`);
      continue;
    }
    flushList();
    paraLines.push(line);
  }
  if (inCode) flushCode();
  flushPara();
  flushList();
  return out.join("");
}

export function TextView(props) {
  const el = document.createElement("div");
  el.className = "nsh-text-view";

  el.addEventListener("click", (e) => {
    const btn = e.target.closest?.(".nsh-md-copy");
    if (!btn) return;
    const text = decodeURIComponent(btn.dataset.code || "");
    if (navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(text).catch(() => {});
    }
    btn.textContent = "Copied";
    setTimeout(() => {
      btn.textContent = "Copy";
    }, 1200);
  });

  effect(() => {
    el.style.userSelect = props.selectable === false ? "none" : "text";
  });

  effect(() => {
    const styles = props.styles || {};
    if (styles.root) {
      const s = expandNshStyle(styles.root);
      for (const [k, v] of Object.entries(s)) el.style[k] = v;
    }
    if (styles.code?.backgroundColor) {
      el.style.setProperty("--md-code-bg", styles.code.backgroundColor);
    }
    if (styles.codeBlock?.backgroundColor) {
      el.style.setProperty("--md-pre-bg", styles.codeBlock.backgroundColor);
    }
    if (styles.codeBlock?.borderColor) {
      el.style.setProperty("--md-pre-border", styles.codeBlock.borderColor);
    }
    if (styles.blockquote?.borderColor) {
      el.style.setProperty("--md-bq-border", styles.blockquote.borderColor);
    }
    if (styles.blockquote?.color) {
      el.style.setProperty("--md-bq-color", styles.blockquote.color);
    }
    if (styles.link?.color) {
      el.style.setProperty("--md-link-color", styles.link.color);
    }
  });

  effect(() => {
    const md = props.markdown ?? props.text ?? "";
    el.innerHTML = renderMarkdownBlocks(md);
  });

  return el;
}
