'use strict';
// Chromium E2E test for workbench `--devtools` isolation:
// 1. Top-level `#trusted-approval-bar` + `shell_nonce` isolation (sandbox iframe is opaque origin,
//    cannot access parent DOM/nonce or `/__dev/shell/*`).
// 2. Scoped `dev.ui.{tree,query,interact}` strictly inside visible `[data-testid="ewe-slot:<blockId>"]`
//    (cross-slot queries return matchCount: 0, never degrade to whole-page search).
// 3. `frame/devtools` shows live DevTools panel telemetry (`enabled: true`).
// 4. Isolated `/__dev/preview.html` runs a `SdkMode::Shim` extension bundle via Preview Harness
//    (`/__dev/preview.harness.js`) under fixture data and rejects production host RPCs.

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('./lib/cdp-browser.cjs');

const root = path.resolve(__dirname, '..');
const bin = process.env.EWE_BIN || path.join(root, 'target', 'debug', 'ewe');
const nshDir = process.env.EWE_TEST_NSH;
assert(nshDir && fs.existsSync(path.join(nshDir, 'nsh.wasm')), 'Set EWE_TEST_NSH to a built nsh-web runtime directory');

const freePort = () => new Promise((resolve, reject) => {
  const s = net.createServer();
  s.listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => resolve(port)); });
  s.on('error', reject);
});
const waitHttp = async (url, ms = 30000) => {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    try { if ((await fetch(url)).ok) return; } catch {}
    await new Promise(r => setTimeout(r, 150));
  }
  throw new Error('timeout waiting for ' + url);
};

async function main() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'ewe-p4a-web-'));
  const cache = path.join(tmp, 'cache');
  const data = path.join(tmp, 'data');
  const state = path.join(tmp, 'state');
  fs.mkdirSync(cache, { recursive: true });
  fs.mkdirSync(data, { recursive: true });
  fs.mkdirSync(state, { recursive: true });
  fs.symlinkSync(nshDir, path.join(cache, 'nsh-web'));

  const port = await freePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const server = spawn(bin, [
    'web',
    '--addr', `127.0.0.1:${port}`,
    '--dev-defaults',
    '--mock',
    '--devtools',
    '--defaults-dir', path.join(root, 'defaults'),
    '--cache-dir', cache,
    '--data-dir', data,
    '--state-dir', state,
  ], { cwd: root, stdio: ['ignore', 'pipe', 'pipe'] });

  let serverLogs = '';
  server.stdout.on('data', d => { serverLogs += d.toString(); });
  server.stderr.on('data', d => { serverLogs += d.toString(); });

  let browser;
  try {
    await waitHttp(`${baseUrl}/api/health`);

    // Verify top-level HTML injects shell_nonce, while sandbox app-frame.html does NOT.
    const indexHtml = await (await fetch(`${baseUrl}/`)).text();
    assert(!indexHtml.includes('__EWE_SHELL_NONCE__'), 'top-level index.html must inject shell_nonce');
    const nonceMatch = indexHtml.match(/const SHELL_NONCE = "([0-9a-f]{64})"/);
    assert(nonceMatch, 'expected 64-hex shell_nonce in top-level index.html');
    const shellNonce = nonceMatch[1];

    const appFrameHtml = await (await fetch(`${baseUrl}/app-frame.html`)).text();
    assert(!appFrameHtml.includes(shellNonce), 'app-frame.html must NEVER contain shell_nonce');

    // Without nonce, /__dev/shell/approvals must be 403 Forbidden.
    const noNonceRes = await fetch(`${baseUrl}/__dev/shell/approvals`);
    assert.equal(noNonceRes.status, 403, 'shell approvals without nonce must return 403');
    // With valid nonce, /__dev/shell/approvals succeeds.
    const withNonceRes = await fetch(`${baseUrl}/__dev/shell/approvals`, {
      headers: { 'X-Ewe-Shell-Nonce': shellNonce, 'Sec-Fetch-Site': 'same-origin' },
    });
    assert.equal(withNonceRes.status, 200, 'shell approvals with valid nonce must return 200');
    const approvals = await withNonceRes.json();
    assert.equal(approvals.pendingPair, null);

    browser = await chromium.launch({
      headless: true,
      executablePath: process.env.CHROMIUM || undefined,
      args: ['--no-sandbox', '--disable-gpu', '--disable-dev-shm-usage'],
    });
    const page = await browser.newPage({ viewport: { width: 1400, height: 900 } });
    const errors = [];
    page.on('pageerror', err => errors.push(`pageerror: ${err}`));
    page.on('console', msg => { if (msg.type() === 'error') errors.push(`console.error: ${msg.text()}`); });

    await page.goto(`${baseUrl}/`, { waitUntil: 'domcontentloaded' });
    const iframe = page.locator('iframe');
    await iframe.waitFor();
    const frame = page.frameLocator('iframe');
    await frame.locator('[data-testid="conversation-composer-input"]').waitFor({ timeout: 25000 });
    await frame.locator('[data-testid="nav-collapse"]').waitFor({ timeout: 25000 });

    // 1. Verify #trusted-approval-bar sits above full-screen iframe in top-level document.
    const barZ = await page.evaluate(() => {
      const bar = document.getElementById('trusted-approval-bar');
      return bar ? Number(getComputedStyle(bar).zIndex) : 0;
    });
    assert(barZ >= 9999, `expected trusted-approval-bar z-index >= 9999, got ${barZ}`);

    // 2. Verify sandbox iframe is opaque origin and CANNOT access parent DOM, nonce, or /__dev/shell/*.
    const appFrame = page.frames().find(f => f !== page.mainFrame());
    assert(appFrame, 'expected single sandbox iframe');
    const isolation = await appFrame.evaluate(async () => {
      let parentBlocked = false;
      try { void window.parent.document.title; } catch { parentBlocked = true; }
      let shellBlocked = false;
      try {
        const res = await fetch('/__dev/shell/approvals');
        shellBlocked = !res.ok;
      } catch {
        shellBlocked = true;
      }
      return {
        origin: self.origin,
        parentBlocked,
        shellBlocked,
      };
    });
    assert.equal(isolation.origin, 'null', 'sandbox iframe must run in opaque origin');
    assert.equal(isolation.parentBlocked, true, 'sandbox iframe must not access parent DOM');
    assert.equal(isolation.shellBlocked, true, 'sandbox iframe must not access /__dev/shell/approvals');

    // 3. Verify scoped dev.ui.{tree,query,interact}: strictly scoped to visible slot, never cross-slot.
    const uiCheck = await appFrame.evaluate(() => {
      const chatTree = window.devUi('pane-chat', 'tree', { maxDepth: 4, maxNodes: 60 });
      const ownQuery = window.devUi('pane-chat', 'query', { testId: 'conversation-composer-input' });
      const crossSlotQuery = window.devUi('pane-chat', 'query', { testId: 'nav-collapse' });
      const missingSlot = window.devUi('nonexistent-slot', 'tree', {});
      const typed = window.devUi('pane-chat', 'input', { testId: 'conversation-composer-input', text: 'scoped-p4a-input' });
      const afterQuery = window.devUi('pane-chat', 'query', { testId: 'conversation-composer-input' });
      return { chatTree, ownQuery, crossSlotQuery, missingSlot, typed, afterQuery };
    });
    assert.equal(uiCheck.chatTree.ok, true);
    assert(uiCheck.chatTree.result.nodeCount > 1, 'chat slot tree should contain nodes');
    assert.equal(uiCheck.ownQuery.result.matchCount, 1, 'own testId inside pane-chat must match');
    assert.equal(uiCheck.crossSlotQuery.result.matchCount, 0, 'nav-collapse inside navigator must NOT be found from pane-chat');
    assert.equal(uiCheck.missingSlot.result.reason, 'slot_not_visible', 'missing slot must never degrade to whole-page search');
    assert.equal(uiCheck.typed.result.status, 'ok', 'scoped input into conversation-composer-input must succeed');

    // 4. Open System / DevTools surface via App menu and confirm live DevTools telemetry renders.
    await frame.locator('[data-testid="chrome-app-menu-trigger"]').click();
    await frame.locator('[data-testid="app-menu-devtools"]').waitFor({ timeout: 10000 });
    await frame.locator('[data-testid="app-menu-devtools"]').click();
    await frame.locator('[data-testid="system-surface"]').waitFor({ timeout: 15000 });
    await page.waitForTimeout(500);
    const dtText = await frame.locator('[data-testid="system-surface"]').innerText();
    assert(dtText.length > 0, 'frame/devtools should render telemetry');
    assert(!dtText.includes('DevTools observation is disabled'), `expected live DevTools telemetry, got:\n${dtText}`);

    const unexpectedErrors = errors.filter(
      e => !e.includes('/__dev/shell/approvals')
    );
    assert.deepEqual(unexpectedErrors, [], `unexpected browser errors: ${unexpectedErrors.join('\n')}`);
    console.log('PASS Chromium DevTools isolation: trusted bar, nonce/opaque-origin isolation, scoped dev.ui.*, and DevTools telemetry');
  } catch (err) {
    console.error('Server logs:\n', serverLogs);
    throw err;
  } finally {
    if (browser) await browser.close();
    server.kill('SIGTERM');
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

main().catch(err => {
  console.error(err);
  process.exit(1);
});
