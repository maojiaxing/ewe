'use strict';
// Zero-dependency native Chromium CDP browser helper for ewe E2E tests (Node 18+).
// Replaces Playwright with direct RFC 6455 WebSocket + Chrome DevTools Protocol over loopback.

const crypto = require('node:crypto');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { setTimeout: delay } = require('node:timers/promises');

function findBrowserExecutable(explicitPath) {
  if (explicitPath) return explicitPath;
  const candidates = [
    process.env.CHROMIUM,
    process.env.EWE_CHROMIUM,
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
    '/usr/bin/google-chrome',
    '/usr/bin/google-chrome-stable',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/Applications/Chromium.app/Contents/MacOS/Chromium',
  ].filter(Boolean);
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  return 'chromium';
}

// Minimal RFC 6455 WebSocket client over loopback TCP (zero external dependencies).
function connectWebSocket(wsUrl) {
  return new Promise((resolve, reject) => {
    const u = new URL(wsUrl);
    const host = u.hostname;
    const port = Number(u.port || 80);
    const pathAndQuery = `${u.pathname}${u.search}`;
    const key = crypto.randomBytes(16).toString('base64');
    const socket = net.createConnection({ host, port });

    let handshakeDone = false;
    let recvBuf = Buffer.alloc(0);
    let fragOpcode = 0;
    let fragChunks = [];
    const messageListeners = new Set();
    const closeListeners = new Set();

    function sendFrame(opcode, payloadBuf) {
      if (socket.destroyed) return;
      const len = payloadBuf.length;
      let header;
      if (len < 126) {
        header = Buffer.alloc(6);
        header[0] = 0x80 | opcode;
        header[1] = 0x80 | len;
      } else if (len < 65536) {
        header = Buffer.alloc(8);
        header[0] = 0x80 | opcode;
        header[1] = 0x80 | 126;
        header.writeUInt16BE(len, 2);
      } else {
        header = Buffer.alloc(14);
        header[0] = 0x80 | opcode;
        header[1] = 0x80 | 127;
        header.writeBigUInt64BE(BigInt(len), 2);
      }
      const mask = crypto.randomBytes(4);
      mask.copy(header, header.length - 4);
      const masked = Buffer.allocUnsafe(len);
      for (let i = 0; i < len; i++) {
        masked[i] = payloadBuf[i] ^ mask[i & 3];
      }
      socket.write(Buffer.concat([header, masked]));
    }

    function drainFrames() {
      while (recvBuf.length >= 2) {
        const b0 = recvBuf[0];
        const b1 = recvBuf[1];
        const fin = (b0 & 0x80) !== 0;
        const opcode = b0 & 0x0f;
        const masked = (b1 & 0x80) !== 0;
        let len = b1 & 0x7f;
        let offset = 2;
        if (len === 126) {
          if (recvBuf.length < 4) return;
          len = recvBuf.readUInt16BE(2);
          offset = 4;
        } else if (len === 127) {
          if (recvBuf.length < 10) return;
          len = Number(recvBuf.readBigUInt64BE(2));
          offset = 10;
        }
        const maskLen = masked ? 4 : 0;
        if (recvBuf.length < offset + maskLen + len) return;
        let payload = recvBuf.subarray(offset + maskLen, offset + maskLen + len);
        if (masked) {
          const mask = recvBuf.subarray(offset, offset + 4);
          const unmasked = Buffer.allocUnsafe(len);
          for (let i = 0; i < len; i++) unmasked[i] = payload[i] ^ mask[i & 3];
          payload = unmasked;
        } else {
          payload = Buffer.from(payload);
        }
        recvBuf = recvBuf.subarray(offset + maskLen + len);

        if (opcode === 0x9) {
          sendFrame(0xA, payload);
          continue;
        }
        if (opcode === 0xA) continue;
        if (opcode === 0x8) {
          socket.end();
          return;
        }
        if (opcode !== 0x0) {
          fragOpcode = opcode;
          fragChunks = [payload];
        } else {
          fragChunks.push(payload);
        }
        if (fin) {
          const full = fragChunks.length === 1 ? fragChunks[0] : Buffer.concat(fragChunks);
          fragChunks = [];
          if (fragOpcode === 0x1) {
            const text = full.toString('utf8');
            for (const fn of messageListeners) fn(text);
          }
        }
      }
    }

    socket.on('connect', () => {
      socket.write(
        `GET ${pathAndQuery} HTTP/1.1\r\n` +
        `Host: ${host}:${port}\r\n` +
        `Upgrade: websocket\r\n` +
        `Connection: Upgrade\r\n` +
        `Sec-WebSocket-Key: ${key}\r\n` +
        `Sec-WebSocket-Version: 13\r\n\r\n`
      );
    });

    socket.on('data', (chunk) => {
      recvBuf = recvBuf.length ? Buffer.concat([recvBuf, chunk]) : chunk;
      if (!handshakeDone) {
        const idx = recvBuf.indexOf('\r\n\r\n');
        if (idx === -1) return;
        const headerStr = recvBuf.subarray(0, idx).toString('utf8');
        if (!headerStr.startsWith('HTTP/1.1 101')) {
          socket.destroy();
          reject(new Error(`WebSocket handshake failed: ${headerStr.split('\r\n')[0]}`));
          return;
        }
        handshakeDone = true;
        recvBuf = recvBuf.subarray(idx + 4);
        resolve({
          send(text) {
            sendFrame(0x1, Buffer.from(text, 'utf8'));
          },
          onMessage(fn) {
            messageListeners.add(fn);
          },
          onClose(fn) {
            closeListeners.add(fn);
          },
          close() {
            if (!socket.destroyed) {
              try { sendFrame(0x8, Buffer.alloc(0)); } catch {}
              socket.end();
            }
          },
        });
      }
      if (handshakeDone) drainFrames();
    });

    socket.on('error', (err) => {
      if (!handshakeDone) reject(err);
    });
    socket.on('close', () => {
      for (const fn of closeListeners) fn();
    });
  });
}

class CdpConnection {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Set();
    ws.onMessage((text) => {
      let msg;
      try { msg = JSON.parse(text); } catch { return; }
      if (msg.id) {
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id);
        if (msg.error) {
          entry.reject(new Error(`CDP ${entry.method}: ${msg.error.message || JSON.stringify(msg.error)}`));
        } else {
          entry.resolve(msg.result || {});
        }
      } else if (msg.method) {
        for (const fn of this.listeners) {
          try { fn(msg); } catch {}
        }
      }
    });
    ws.onClose(() => {
      for (const [, entry] of this.pending) {
        entry.reject(new Error(`CDP closed during ${entry.method}`));
      }
      this.pending.clear();
    });
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const payload = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.ws.send(JSON.stringify(payload));
    });
  }

  onEvent(fn) {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  close() {
    this.ws.close();
  }
}

const KEY_MAP = {
  Escape: { key: 'Escape', code: 'Escape', keyCode: 27 },
  Enter: { key: 'Enter', code: 'Enter', keyCode: 13 },
  Tab: { key: 'Tab', code: 'Tab', keyCode: 9 },
  Backspace: { key: 'Backspace', code: 'Backspace', keyCode: 8 },
};

// Serialized DOM query resolver executed inside target frame context.
const RESOLVE_CHAIN_SRC = `
function resolveChain(chain) {
  function isVisibleEl(el) {
    if (!el || !el.isConnected) return false;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) {
      return false;
    }
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }
  function byRole(root, role, opts) {
    const candidates = [];
    const selector = role === 'button'
      ? 'button, [role="button"], input[type="button"], input[type="submit"]'
      : '[role="' + role + '"]';
    const list = root.querySelectorAll ? Array.from(root.querySelectorAll(selector)) : [];
    for (const el of list) {
      if (opts && opts.name !== undefined) {
        const text = (el.innerText || el.textContent || el.getAttribute('aria-label') || '').trim();
        if (typeof opts.name === 'string') {
          if (opts.exact ? text !== opts.name : !text.includes(opts.name)) continue;
        }
      }
      candidates.push(el);
    }
    return candidates;
  }
  function byText(root, text) {
    const out = [];
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    let node;
    while ((node = walker.nextNode())) {
      const own = (node.innerText || node.textContent || '').trim();
      if (!own.includes(text)) continue;
      // Prefer deepest element matching the text
      const childMatches = Array.from(node.children).some((c) => ((c.innerText || c.textContent || '').trim()).includes(text));
      if (!childMatches) out.push(node);
    }
    return out;
  }
  let current = [document];
  for (const step of chain) {
    if (step.kind === 'first') {
      current = current.length ? [current[0]] : [];
      continue;
    }
    const next = [];
    const seen = new Set();
    for (const root of current) {
      let found = [];
      if (step.kind === 'css') {
        found = root.querySelectorAll ? Array.from(root.querySelectorAll(step.value)) : [];
      } else if (step.kind === 'testid') {
        const sel = '[data-testid="' + step.value.replace(/"/g, '\\\\"') + '"]';
        found = root.querySelectorAll ? Array.from(root.querySelectorAll(sel)) : [];
      } else if (step.kind === 'role') {
        found = byRole(root, step.value, step.opts || {});
      } else if (step.kind === 'text') {
        found = byText(root, step.value);
      }
      for (const el of found) {
        if (!seen.has(el)) {
          seen.add(el);
          next.push(el);
        }
      }
    }
    current = next;
  }
  return { elements: current, isVisibleEl };
}
`;

class CdpLocator {
  constructor(page, frameSpec, chain) {
    this.page = page;
    this.frameSpec = frameSpec; // null for main frame, or { selector } / { fixedTarget }
    this.chain = chain;
  }

  locator(selector) {
    return new CdpLocator(this.page, this.frameSpec, [...this.chain, { kind: 'css', value: selector }]);
  }

  getByTestId(testId) {
    return new CdpLocator(this.page, this.frameSpec, [...this.chain, { kind: 'testid', value: testId }]);
  }

  getByRole(role, opts = {}) {
    return new CdpLocator(this.page, this.frameSpec, [...this.chain, { kind: 'role', value: role, opts }]);
  }

  getByText(text) {
    return new CdpLocator(this.page, this.frameSpec, [...this.chain, { kind: 'text', value: text }]);
  }

  first() {
    return new CdpLocator(this.page, this.frameSpec, [...this.chain, { kind: 'first' }]);
  }

  async _resolveTarget() {
    if (!this.frameSpec) {
      return { sessionId: this.page.sessionId, contextId: undefined, iframeOffset: { x: 0, y: 0 } };
    }
    return this.page._resolveFrameTarget(this.frameSpec);
  }

  async _evalWithChain(bodySource, extraArg = null) {
    const target = await this._resolveTarget();
    if (!target) return { ok: false, missingFrame: true };
    const expr = `(async (chain, arg) => { ${RESOLVE_CHAIN_SRC} ${bodySource} })(${JSON.stringify(this.chain)}, ${JSON.stringify(extraArg)})`;
    return this.page._evalInTarget(target, expr);
  }

  async count() {
    const res = await this._evalWithChain(`const { elements } = resolveChain(chain); return elements.length;`);
    if (res && res.missingFrame) return 0;
    return Number(res || 0);
  }

  async waitFor(opts = {}) {
    const state = opts.state || 'visible';
    const timeoutMs = opts.timeout ?? this.page.defaultTimeout;
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      try {
        const res = await this._evalWithChain(`
          const { elements, isVisibleEl } = resolveChain(chain);
          if (elements.length === 0) return { count: 0, visible: false };
          return { count: elements.length, visible: elements.some(isVisibleEl) };
        `);
        const count = res && !res.missingFrame ? res.count : 0;
        const visible = res && !res.missingFrame ? res.visible : false;
        if (state === 'visible' && visible) return;
        if (state === 'attached' && count > 0) return;
        if (state === 'detached' && count === 0) return;
        if (state === 'hidden' && !visible) return;
      } catch {}
      await delay(50);
    }
    throw new Error(`Timeout ${timeoutMs}ms waiting for locator (${state}): ${JSON.stringify(this.chain)}`);
  }

  async boundingBox() {
    await this.waitFor({ state: 'visible' });
    const target = await this._resolveTarget();
    const rect = await this._evalWithChain(`
      const { elements, isVisibleEl } = resolveChain(chain);
      const el = elements.find(isVisibleEl) || elements[0];
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return { x: r.x, y: r.y, width: r.width, height: r.height };
    `);
    if (!rect) return null;
    const off = target.iframeOffset || { x: 0, y: 0 };
    return {
      x: rect.x + off.x,
      y: rect.y + off.y,
      width: rect.width,
      height: rect.height,
    };
  }

  async click(opts = {}) {
    const timeoutMs = opts.timeout ?? this.page.defaultTimeout;
    const deadline = Date.now() + timeoutMs;
    let rect = null;
    let target = null;
    while (Date.now() < deadline) {
      target = await this._resolveTarget();
      if (target) {
        rect = await this._evalWithChain(`
          const { elements, isVisibleEl } = resolveChain(chain);
          const el = elements.find(isVisibleEl);
          if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return null;
          el.scrollIntoView({ block: 'center', inline: 'center' });
          await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
          if (!isVisibleEl(el)) return null;
          const r = el.getBoundingClientRect();
          if (r.width <= 0 || r.height <= 0) return null;
          return { x: r.x + r.width / 2, y: r.y + r.height / 2, w: r.width, h: r.height };
        `).catch(() => null);
        if (rect && !rect.missingFrame) break;
      }
      await delay(50);
    }
    if (!rect || rect.missingFrame) throw new Error(`click: element not actionable ${JSON.stringify(this.chain)}`);
    const off = target.iframeOffset || { x: 0, y: 0 };
    const x = rect.x + off.x;
    const y = rect.y + off.y;
    await this.page.cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y, button: 'none', clickCount: 0 }, this.page.sessionId);
    await this.page.cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', clickCount: 1 }, this.page.sessionId);
    await this.page.cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1 }, this.page.sessionId);
  }

  async fill(text) {
    await this.waitFor({ state: 'visible' });
    const ok = await this._evalWithChain(`
      const { elements, isVisibleEl } = resolveChain(chain);
      const el = elements.find(isVisibleEl) || elements[0];
      if (!el) return false;
      el.focus();
      const proto = el instanceof HTMLTextAreaElement
        ? HTMLTextAreaElement.prototype
        : el instanceof HTMLInputElement
          ? HTMLInputElement.prototype
          : null;
      const setter = proto && Object.getOwnPropertyDescriptor(proto, 'value')?.set;
      if (setter) setter.call(el, arg);
      else el.value = arg;
      el.dispatchEvent(new InputEvent('input', { bubbles: true, data: arg, inputType: 'insertText' }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
      return true;
    `, String(text));
    if (!ok) throw new Error(`fill: element not found ${JSON.stringify(this.chain)}`);
  }

  async inputValue() {
    await this.waitFor({ state: 'attached' });
    return this._evalWithChain(`
      const { elements } = resolveChain(chain);
      const el = elements[0];
      return el ? String(el.value ?? '') : '';
    `);
  }

  async isEnabled() {
    const res = await this._evalWithChain(`
      const { elements } = resolveChain(chain);
      const el = elements[0];
      if (!el) return false;
      return !el.disabled && el.getAttribute('aria-disabled') !== 'true';
    `);
    return Boolean(res && !res.missingFrame);
  }

  async innerText(opts = {}) {
    await this.waitFor({ state: 'attached', timeout: opts.timeout });
    return this._evalWithChain(`
      const { elements, isVisibleEl } = resolveChain(chain);
      const el = elements.find(isVisibleEl) || elements[0];
      return el ? String(el.innerText ?? el.textContent ?? '') : '';
    `);
  }

  async getAttribute(name) {
    await this.waitFor({ state: 'attached' });
    return this._evalWithChain(`
      const { elements } = resolveChain(chain);
      const el = elements[0];
      return el ? el.getAttribute(arg) : null;
    `, name);
  }

  async evaluate(fn, arg) {
    await this.waitFor({ state: 'attached' });
    const target = await this._resolveTarget();
    const fnSrc = fn.toString();
    const expr = `(async (chain, arg) => {
      ${RESOLVE_CHAIN_SRC}
      const { elements, isVisibleEl } = resolveChain(chain);
      const el = elements.find(isVisibleEl) || elements[0];
      const userFn = (${fnSrc});
      return await userFn(el, arg);
    })(${JSON.stringify(this.chain)}, ${arg === undefined ? 'undefined' : JSON.stringify(arg)})`;
    return this.page._evalInTarget(target, expr);
  }
}

class CdpFrameHandle {
  constructor(page, frameSpec) {
    this.page = page;
    this.frameSpec = frameSpec;
  }

  first() {
    return this;
  }

  locator(selector) {
    return new CdpLocator(this.page, this.frameSpec, [{ kind: 'css', value: selector }]);
  }

  getByTestId(testId) {
    return new CdpLocator(this.page, this.frameSpec, [{ kind: 'testid', value: testId }]);
  }

  getByRole(role, opts = {}) {
    return new CdpLocator(this.page, this.frameSpec, [{ kind: 'role', value: role, opts }]);
  }

  getByText(text) {
    return new CdpLocator(this.page, this.frameSpec, [{ kind: 'text', value: text }]);
  }

  async evaluate(fn, arg) {
    const deadline = Date.now() + this.page.defaultTimeout;
    let target = null;
    while (Date.now() < deadline) {
      target = await this.page._resolveFrameTarget(this.frameSpec);
      if (target) break;
      await delay(50);
    }
    if (!target) throw new Error(`Frame not found: ${JSON.stringify(this.frameSpec)}`);
    const expr = `((${fn.toString()})(${arg === undefined ? '' : JSON.stringify(arg)}))`;
    return this.page._evalInTarget(target, expr);
  }
}

class CdpPage {
  constructor(browser, targetId, sessionId, contextId) {
    this.browser = browser;
    this.cdp = browser.cdp;
    this.targetId = targetId;
    this.sessionId = sessionId;
    this.contextId = contextId;
    this.defaultTimeout = 15000;
    this.mainFrameId = null;
    // Map<frameId, { sessionId, contextId, targetId }>
    this.childSessions = new Map(); // sessionId -> { targetId, frameId, defaultContextId }
    this.frameContexts = new Map(); // frameId -> { sessionId, contextId }
    this.handlers = { pageerror: [], console: [], request: [], response: [] };
    this._loadResolvers = [];
    this._domReadyResolvers = [];

    this._unsub = this.cdp.onEvent((msg) => this._onCdpEvent(msg));
    this.keyboard = {
      press: async (key) => {
        const spec = KEY_MAP[key] || { key, code: key, keyCode: key.length === 1 ? key.charCodeAt(0) : 0 };
        await this.cdp.send('Input.dispatchKeyEvent', {
          type: 'keyDown',
          key: spec.key,
          code: spec.code,
          windowsVirtualKeyCode: spec.keyCode,
          nativeVirtualKeyCode: spec.keyCode,
        }, this.sessionId);
        await this.cdp.send('Input.dispatchKeyEvent', {
          type: 'keyUp',
          key: spec.key,
          code: spec.code,
          windowsVirtualKeyCode: spec.keyCode,
          nativeVirtualKeyCode: spec.keyCode,
        }, this.sessionId);
      },
    };
    this.request = {
      get: async (url) => {
        const res = await fetch(url);
        const body = await res.text();
        return {
          status: () => res.status,
          ok: () => res.ok,
          text: async () => body,
          json: async () => JSON.parse(body),
        };
      },
      post: async (url, opts = {}) => {
        const res = await fetch(url, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: opts.data !== undefined ? JSON.stringify(opts.data) : undefined,
        });
        const body = await res.text();
        return {
          status: () => res.status,
          ok: () => res.ok,
          text: async () => body,
          json: async () => JSON.parse(body),
        };
      },
    };
  }

  async init(viewport) {
    await this.cdp.send('Page.enable', {}, this.sessionId);
    await this.cdp.send('Runtime.enable', {}, this.sessionId);
    await this.cdp.send('DOM.enable', {}, this.sessionId);
    await this.cdp.send('Network.enable', {}, this.sessionId);
    const tree = await this.cdp.send('Page.getFrameTree', {}, this.sessionId);
    this.mainFrameId = tree?.frameTree?.frame?.id || null;
    if (viewport) {
      await this.cdp.send('Emulation.setDeviceMetricsOverride', {
        width: viewport.width,
        height: viewport.height,
        deviceScaleFactor: 1,
        mobile: false,
      }, this.sessionId);
    }
    await this.cdp.send('Target.setAutoAttach', {
      autoAttach: true,
      waitForDebuggerOnStart: false,
      flatten: true,
    }, this.sessionId);
  }

  _onCdpEvent(msg) {
    const sid = msg.sessionId;
    const isOurs = sid === this.sessionId || this.childSessions.has(sid);
    if (!isOurs) return;

    if (msg.method === 'Target.attachedToTarget') {
      const { sessionId: childSid, targetInfo } = msg.params || {};
      if (childSid && targetInfo && targetInfo.type === 'iframe') {
        const frameId = targetInfo.targetId;
        this.childSessions.set(childSid, { targetId: targetInfo.targetId, frameId, defaultContextId: null });
        this.cdp.send('Runtime.enable', {}, childSid).catch(() => {});
        this.cdp.send('Network.enable', {}, childSid).catch(() => {});
        this.cdp.send('Page.enable', {}, childSid).catch(() => {});
        this.cdp.send('Target.setAutoAttach', {
          autoAttach: true,
          waitForDebuggerOnStart: false,
          flatten: true,
        }, childSid).catch(() => {});
      }
      return;
    }

    if (msg.method === 'Target.detachedFromTarget') {
      const childSid = msg.params?.sessionId;
      const info = this.childSessions.get(childSid);
      if (info) {
        this.frameContexts.delete(info.frameId);
        this.childSessions.delete(childSid);
      }
      return;
    }

    if (msg.method === 'Runtime.executionContextCreated') {
      const ctx = msg.params?.context;
      const aux = ctx?.auxData;
      if (ctx && aux && aux.isDefault && aux.frameId) {
        this.frameContexts.set(aux.frameId, { sessionId: sid, contextId: ctx.id });
        const child = this.childSessions.get(sid);
        if (child) {
          child.frameId = aux.frameId;
          child.defaultContextId = ctx.id;
        }
      }
      return;
    }

    if (msg.method === 'Runtime.executionContextDestroyed') {
      const id = msg.params?.executionContextId;
      for (const [fid, entry] of this.frameContexts) {
        if (entry.sessionId === sid && entry.contextId === id) {
          this.frameContexts.delete(fid);
        }
      }
      return;
    }

    if (msg.method === 'Runtime.executionContextsCleared') {
      for (const [fid, entry] of this.frameContexts) {
        if (entry.sessionId === sid) this.frameContexts.delete(fid);
      }
      return;
    }

    if (msg.method === 'Page.loadEventFired' && sid === this.sessionId) {
      const pending = this._loadResolvers.splice(0);
      for (const fn of pending) fn();
      return;
    }

    if (msg.method === 'Page.domContentEventFired' && sid === this.sessionId) {
      const pending = this._domReadyResolvers.splice(0);
      for (const fn of pending) fn();
      return;
    }

    if (msg.method === 'Runtime.exceptionThrown') {
      const d = msg.params?.exceptionDetails || {};
      const text = d.exception?.description || d.text || 'Unhandled exception';
      const err = new Error(text);
      for (const fn of this.handlers.pageerror) fn(err);
      return;
    }

    if (msg.method === 'Runtime.consoleAPICalled') {
      const type = msg.params?.type || 'log';
      const args = (msg.params?.args || []).map((a) => {
        if (a.value !== undefined) return String(a.value);
        if (a.description) return String(a.description);
        return a.type || '';
      });
      const text = args.join(' ');
      const ev = { type: () => type, text: () => text };
      for (const fn of this.handlers.console) fn(ev);
      return;
    }

    if (msg.method === 'Network.requestWillBeSent') {
      const url = msg.params?.request?.url;
      if (url) {
        const ev = { url: () => url };
        for (const fn of this.handlers.request) fn(ev);
      }
      return;
    }

    if (msg.method === 'Network.responseReceived') {
      const resp = msg.params?.response;
      if (resp && resp.url) {
        const status = Number(resp.status || 0);
        const ev = {
          url: () => resp.url,
          status: () => status,
          ok: () => status >= 200 && status < 300,
        };
        for (const fn of this.handlers.response) fn(ev);
      }
    }
  }

  setDefaultTimeout(ms) {
    this.defaultTimeout = ms;
  }

  on(event, fn) {
    if (this.handlers[event]) this.handlers[event].push(fn);
  }

  async waitForTimeout(ms) {
    await delay(ms);
  }

  async goto(url, opts = {}) {
    const waitUntil = opts.waitUntil || 'load';
    const waiters = waitUntil === 'domcontentloaded' ? this._domReadyResolvers : this._loadResolvers;
    const waited = new Promise((resolve) => waiters.push(resolve));
    await this.cdp.send('Page.navigate', { url }, this.sessionId);
    await Promise.race([waited, delay(this.defaultTimeout)]);
  }

  async reload() {
    const waited = new Promise((resolve) => this._loadResolvers.push(resolve));
    await this.cdp.send('Page.reload', {}, this.sessionId);
    await Promise.race([waited, delay(this.defaultTimeout)]);
  }

  async screenshot(opts = {}) {
    const res = await this.cdp.send('Page.captureScreenshot', { format: 'png' }, this.sessionId);
    const buf = Buffer.from(res.data, 'base64');
    if (opts.path) {
      fs.mkdirSync(path.dirname(path.resolve(opts.path)), { recursive: true });
      fs.writeFileSync(opts.path, buf);
    }
    return buf;
  }

  async _evalInTarget(target, expression) {
    const params = {
      expression,
      returnByValue: true,
      awaitPromise: true,
    };
    if (target.contextId !== undefined) params.contextId = target.contextId;
    const res = await this.cdp.send('Runtime.evaluate', params, target.sessionId);
    if (res.exceptionDetails) {
      const desc = res.exceptionDetails.exception?.description || res.exceptionDetails.text || 'evaluate failed';
      throw new Error(desc);
    }
    return res.result ? res.result.value : undefined;
  }

  async evaluate(fn, arg) {
    const expr = `((${fn.toString()})(${arg === undefined ? '' : JSON.stringify(arg)}))`;
    return this._evalInTarget({ sessionId: this.sessionId }, expr);
  }

  async _resolveFrameTarget(frameSpec) {
    if (frameSpec.fixedFrameId) {
      if (frameSpec.fixedFrameId === this.mainFrameId) {
        return { sessionId: this.sessionId, contextId: undefined, iframeOffset: { x: 0, y: 0 } };
      }
      const ctx = this.frameContexts.get(frameSpec.fixedFrameId);
      if (ctx) return { ...ctx, iframeOffset: { x: 0, y: 0 } };
      for (const [sid, info] of this.childSessions) {
        if (info.frameId === frameSpec.fixedFrameId || info.targetId === frameSpec.fixedFrameId) {
          return { sessionId: sid, contextId: info.defaultContextId || undefined, iframeOffset: { x: 0, y: 0 } };
        }
      }
      return null;
    }

    const selector = frameSpec.selector || 'iframe';
    // Look up iframe DOM nodeId -> frameId + bounding box in main document.
    const doc = await this.cdp.send('DOM.getDocument', { depth: 0 }, this.sessionId).catch(() => null);
    if (!doc?.root?.nodeId) return null;
    const q = await this.cdp.send('DOM.querySelector', { nodeId: doc.root.nodeId, selector }, this.sessionId).catch(() => null);
    if (!q?.nodeId) return null;
    const desc = await this.cdp.send('DOM.describeNode', { nodeId: q.nodeId }, this.sessionId).catch(() => null);
    const frameId = desc?.node?.frameId;
    if (!frameId) return null;

    const iframeOffset = await this._evalInTarget(
      { sessionId: this.sessionId },
      `(() => { const el = document.querySelector(${JSON.stringify(selector)}); if (!el) return { x: 0, y: 0 }; const r = el.getBoundingClientRect(); return { x: r.x, y: r.y }; })()`
    ).catch(() => ({ x: 0, y: 0 }));

    const ctx = this.frameContexts.get(frameId);
    if (ctx) {
      return { sessionId: ctx.sessionId, contextId: ctx.contextId, iframeOffset };
    }
    for (const [sid, info] of this.childSessions) {
      if (info.frameId === frameId || info.targetId === frameId) {
        return { sessionId: sid, contextId: info.defaultContextId || undefined, iframeOffset };
      }
    }
    return null;
  }

  mainFrame() {
    if (!this._mainFrameHandle) {
      this._mainFrameHandle = new CdpFrameHandle(this, { fixedFrameId: this.mainFrameId });
    }
    return this._mainFrameHandle;
  }

  frames() {
    const out = [this.mainFrame()];
    const seen = new Set([this.mainFrameId]);
    for (const [fid] of this.frameContexts) {
      if (!seen.has(fid)) {
        seen.add(fid);
        out.push(new CdpFrameHandle(this, { fixedFrameId: fid }));
      }
    }
    for (const [, info] of this.childSessions) {
      if (info.frameId && !seen.has(info.frameId)) {
        seen.add(info.frameId);
        out.push(new CdpFrameHandle(this, { fixedFrameId: info.frameId }));
      }
    }
    return out;
  }

  frameLocator(selector) {
    return new CdpFrameHandle(this, { selector });
  }

  locator(selector) {
    return new CdpLocator(this, null, [{ kind: 'css', value: selector }]);
  }

  getByTestId(testId) {
    return new CdpLocator(this, null, [{ kind: 'testid', value: testId }]);
  }

  getByRole(role, opts = {}) {
    return new CdpLocator(this, null, [{ kind: 'role', value: role, opts }]);
  }

  getByText(text) {
    return new CdpLocator(this, null, [{ kind: 'text', value: text }]);
  }

  async close() {
    this._unsub();
    await this.cdp.send('Target.closeTarget', { targetId: this.targetId }).catch(() => {});
    if (this.contextId) {
      await this.cdp.send('Target.disposeBrowserContext', { browserContextId: this.contextId }).catch(() => {});
    }
  }
}

async function launchBrowser(opts = {}) {
  const executable = findBrowserExecutable(opts.executablePath);
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ewe-cdp-test-'));
  const args = [
    '--headless=new',
    '--remote-debugging-port=0',
    `--user-data-dir=${profileDir}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-background-networking',
    '--disable-extensions',
    '--disable-sync',
    '--disable-gpu',
    '--no-sandbox',
    '--disable-dev-shm-usage',
    ...(opts.args || []),
    'about:blank',
  ];

  const child = spawn(executable, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  let stderr = '';
  const wsUrl = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      reject(new Error(`Timed out waiting for Chromium DevTools endpoint. stderr:\n${stderr}`));
    }, 15000);
    const onData = (chunk) => {
      stderr += chunk.toString('utf8');
      const m = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (m) {
        clearTimeout(timer);
        resolve(m[1]);
      }
    };
    child.stderr.on('data', onData);
    child.once('exit', (code) => {
      clearTimeout(timer);
      reject(new Error(`Chromium exited (${code}) before DevTools ready:\n${stderr}`));
    });
  });

  const ws = await connectWebSocket(wsUrl);
  const cdp = new CdpConnection(ws);
  const ver = await cdp.send('Browser.getVersion');
  const productVersion = String(ver.product || 'Chromium').replace(/^[^/]+\//, '');

  const browser = {
    cdp,
    version: () => productVersion,
    async newPage(pageOpts = {}) {
      const { browserContextId } = await cdp.send('Target.createBrowserContext', { disposeOnDetach: true });
      const vp = pageOpts.viewport || { width: 1280, height: 800 };
      const { targetId } = await cdp.send('Target.createTarget', {
        url: 'about:blank',
        browserContextId,
        width: vp.width,
        height: vp.height,
      });
      const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
      const page = new CdpPage(browser, targetId, sessionId, browserContextId);
      await page.init(vp);
      return page;
    },
    async close() {
      cdp.close();
      if (child.exitCode === null) {
        child.kill('SIGTERM');
        await Promise.race([
          new Promise((r) => child.once('exit', r)),
          delay(2000).then(() => {
            if (child.exitCode === null) child.kill('SIGKILL');
          }),
        ]);
      }
      fs.rmSync(profileDir, { recursive: true, force: true });
    },
  };
  return browser;
}

module.exports = {
  chromium: { launch: launchBrowser },
  launchBrowser,
};
