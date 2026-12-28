// EWE_TEST_NSH=/path/to/nsh-web [CHROMIUM=/usr/bin/chromium] node tests/workbench-web.cjs
const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { setTimeout: delay } = require('node:timers/promises');
const { chromium } = require('./lib/cdp-browser.cjs');

const runtime = fs.realpathSync(process.env.EWE_TEST_NSH);
const root = fs.mkdtempSync(join(tmpdir(), 'ewe-workbench-'));
const defaults = join(root, 'defaults');
fs.cpSync('defaults', defaults, { recursive: true });
fs.symlinkSync(runtime, join(root, 'nsh-web'), process.platform === 'win32' ? 'junction' : 'dir');
const panel = join(defaults, 'extensions/conversation/index.tsx');
const original = fs.readFileSync(panel, 'utf8');
const server = spawn(
  'target/debug/ewe',
  [
    'web',
    '--dev-defaults',
    '--mock',
    '--addr',
    '127.0.0.1:0',
    '--cache-dir',
    root,
    '--defaults-dir',
    defaults,
    '--data-dir',
    join(root, 'data'),
    '--state-dir',
    join(root, 'state'),
  ],
  { env: { HOME: root, PATH: process.env.PATH, RUST_LOG: 'ewe_platform=info' } },
);
let log = '';
for (const stream of [server.stdout, server.stderr]) stream.on('data', (data) => (log += data));
async function until(test, label = '', timeoutMs = 18000) {
  const deadline = Date.now() + timeoutMs;
  do {
    const result = await test();
    if (result) return result;
    if (server.exitCode !== null) break;
    await delay(80);
  } while (Date.now() < deadline);
  throw Error(`timeout: ${label || test}`);
}

(async () => {
  let browser, page;
  try {
    browser = await chromium.launch({ executablePath: process.env.CHROMIUM });
    const base = await until(() => log.match(/http:\/\/127\.0\.0\.1:\d+/)?.[0], 'server url', 60000);
    page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
    page.setDefaultTimeout(15000);
    const errors = [],
      requests = [];
    page.on('pageerror', (err) => errors.push(err.message));
    page.on('console', (msg) => {
      if (msg.type() === 'error') errors.push(msg.text().slice(0, 300));
    });
    page.on('request', (req) => requests.push(new URL(req.url()).pathname));
    await page.goto(base);

    const app = page.frameLocator('iframe');
    const byId = (id) => app.getByTestId(id);
    const nav = byId('ewe-slot:navigator');
    const chatSlot = byId('ewe-slot:pane-chat');
    const input = byId('conversation-composer-input').locator('textarea');
    const ready = async (timeout = 15000) => {
      await input.waitFor({ timeout });
      await until(() => input.isEnabled(), 'composer enabled');
    };
    await ready(60000);

    // 1. Single sandbox iframe, single WASM, rewrite.js, scoped querySlot
    assert.equal(await page.locator('iframe').count(), 1);
    assert.equal(await page.locator('iframe').getAttribute('sandbox'), 'allow-scripts');
    assert.equal(requests.filter((p) => p === '/nsh/nsh.wasm').length, 1);
    assert(requests.includes('/nsh/browser/rewrite.js'));
    assert.deepEqual(
      await input.evaluate(() => [
        self.origin,
        !!querySlot('pane-chat', 'conversation-composer-input'),
        !!querySlot('navigator', 'conversation-composer-input'),
      ]),
      ['null', true, false],
    );

    // 2. All 14 shipped extensions built with zero errors
    const manifest = async () => (await page.request.get(base + '/api/extensions')).json();
    const initialManifest = await manifest();
    assert.equal(initialManifest.extensions.length, 14);
    assert.deepEqual(
      initialManifest.extensions.filter((item) => item.error),
      [],
    );

    // The same folder picker serves a docked chat and a blank session.
    const folder = byId('conversation-folder-select');
    await folder.click();
    await byId('folder-menu').waitFor();
    await byId('folder-list').click();
    await byId('folder-submenu').waitFor();
    assert.equal(await byId('folder-open').count(), 0, 'no native folder dialog on Web');
    await page.screenshot({ path: 'target/workbench-folders.png' });
    const submenu = byId('folder-submenu');
    assert((await submenu.innerText()).includes('ewe'));
    await byId('folder-submenu-search').locator('input').fill('no-matching-folder');
    await until(async () => (await submenu.innerText()).includes('No matches'), 'filter folders');
    await byId('folder-environments').click();
    await until(async () => (await submenu.innerText()).includes('Local'), 'list environments');
    await page.keyboard.press('Escape');
    await until(async () => (await byId('folder-menu').count()) === 0, 'folder menu closed');

    // 3. Draft persistence across thread switches + reload + legacy disk file
    const draft = '单树草稿 · hello P3';
    await input.fill(draft);
    const firstThread = app.locator('[data-testid^="nav-thread-"]').first();
    const firstId = await firstThread.getAttribute('data-testid');
    await byId('nav-new-session').click();
    await until(async () => (await input.inputValue()) === '', 'new thread empty');
    await byId('conversation-empty-title').waitFor();
    await until(async () => (await byId('workspace-title').innerText()).includes('New session'), 'empty title');
    assert.equal(await byId('chrome-more-trigger').count(), 0);
    await byId('chrome-side-toggle').waitFor();
    await page.screenshot({ path: 'target/workbench-empty.png' });
    await folder.click();
    await byId('folder-search').locator('input').fill('defaults');
    await byId('folder-menu').getByText('defaults').click();
    await until(async () => (await folder.innerText()).includes('defaults'), 'selected test folder');
    await folder.click();
    await byId('folder-clear').click();
    await until(async () => (await folder.innerText()).includes('Choose folder'), 'cleared folder');
    const instructions = byId('conversation-project-instructions-input').locator('textarea');
    await byId('empty-composer-env-toggle').click();
    await byId('conversation-bot-select-wrap').waitFor();
    await byId('empty-composer-env-toggle').click();
    await byId('conversation-project-instructions-open').click();
    await byId('conversation-project-instructions-editor').waitFor();
    assert.equal(await instructions.count(), 0, 'no implicit project on a general session');
    await byId('nav-new-session-proj-ewe-workspace').click();
    await byId('conversation-project-instructions-open').click();
    await instructions.waitFor();
    assert.match(await instructions.inputValue(), /AGENTS\.md/);
    await instructions.fill('Mock project instructions');
    await byId('conversation-project-instructions-save').click();
    await byId('conversation-project-instructions-open').click();
    await until(async () => (await instructions.inputValue()) === 'Mock project instructions', 'saved instructions');
    await byId(firstId).getByRole('button').first().click();
    await byId('chrome-more-trigger').waitFor();
    await until(async () => (await input.inputValue()) === draft, 'restored draft');

    // 4. Shell-owned menu and mode controls in the navigator header + theme toggle
    const color = () => nav.evaluate((el) => getComputedStyle(el).backgroundColor);
    const before = await color();
    await byId('chrome-app-menu-trigger').click();
    await byId('chrome-app-menu').waitFor();
    const left = await nav.boundingBox();
    const mode = await byId('chrome-mode-code').boundingBox();
    const title = await byId('workspace-title').boundingBox();
    assert.equal(left.y, 0);
    assert(mode.x + mode.width <= left.x + left.width && title.x >= left.x + left.width);
    await page.screenshot({ path: 'target/workbench-menu.png' });
    await byId('app-menu-theme').click();
    await until(async () => (await color()) !== before, 'theme color changed');

    await folder.click();
    await byId('folder-list').click();
    await byId('folder-submenu').waitFor();
    await page.screenshot({ path: 'target/workbench-folders-light.png' });
    await page.keyboard.press('Escape');

    // 5. Sidebar collapse/expand keeps conversation draft
    await byId('nav-collapse').click();
    await byId('nav-expand').waitFor();
    await byId('chrome-back').waitFor();
    assert.equal(await byId('chrome-app-menu-trigger').count(), 1);
    await byId('nav-expand').click();
    await nav.waitFor();
    assert.equal(await input.inputValue(), draft);

    // 6. Primary stack switching keeps pane-chat alive (keep-alive + lazy mount)
    await byId('conversation').evaluate((el) => (el.dataset.live = 'kept-chat'));
    await byId('nav-inbox').click();
    await byId('review-surface').waitFor();
    await byId('nav-tasks').click();
    await byId('tasks-surface').waitFor();
    await byId('nav-system').click();
    await byId('system-surface').waitFor();
    await byId('system-back-agent').click();
    await byId('conversation').waitFor();
    assert.equal(await byId('conversation').getAttribute('data-live'), 'kept-chat');
    assert.equal(await input.inputValue(), draft);

    // 7. Details drawer & Side panel tabs
    await byId('chrome-details-toggle').click();
    await byId('pane-details').waitFor();
    await byId('details-close').click();
    await byId('chrome-side-toggle').click();
    await byId('ewe-stack:workspace-side').waitFor();
    await byId('chrome-side-toggle').click();

    // 8. Cross-layout Frame overlays (Settings & Search) + Escape close
    await byId('nav-settings-btn').click();
    await byId('settings-frame').waitFor();
    await byId('settings-close').click();
    await byId('nav-search').click();
    await byId('search-frame').waitFor();
    await page.keyboard.press('Escape');
    await until(async () => (await byId('search-frame').count()) === 0, 'search closed via Esc');

    // 9. Disk persistence & full page reload
    const store = join(root, 'data/mods-data/conversation');
    await until(
      () =>
        fs.existsSync(store) &&
        fs
          .readdirSync(store)
          .some((path) => path.endsWith('.json') && fs.readFileSync(join(store, path), 'utf8').includes(draft)),
      'draft persisted on disk',
    );
    await page.reload();
    await ready();
    await until(async () => (await input.inputValue()) === draft, 'draft restored after reload');
    await page.screenshot({ path: 'target/workbench-theme.png' });

    // 10. Hot-reload resilience: syntax error, v2, setup() throw recovery, render boundary
    await nav.evaluate((el) => (el.dataset.live = 'kept'));
    fs.writeFileSync(panel, 'const invalid = <');
    await until(
      async () => (await manifest()).extensions.find((e) => e.key === 'conversation')?.error,
      'syntax error reported',
    );
    assert.equal(await input.inputValue(), draft);

    const v2 = original.replace('testID="conversation"', 'testID="conversation-v2"');
    fs.writeFileSync(panel, v2);
    await byId('conversation-v2').waitFor();
    await ready();
    await until(async () => (await input.inputValue()) === draft, 'draft restored after v2');

    fs.writeFileSync(panel, original + '\nexport function setup() { throw Error("P3 setup error"); }');
    await until(() => log.includes('P3 setup error'), 'setup error logged');
    await byId('conversation-v2').waitFor();
    await ready();
    await until(async () => (await input.inputValue()) === draft, 'draft restored after setup error');

    fs.writeFileSync(panel, 'export default function Panel() { throw Error("P3 render error"); }');
    await byId('slot-retry-conversation').waitFor();
    await byId('chrome-app-menu-trigger').click();
    await byId('chrome-app-menu').waitFor();
    assert.equal(await nav.getAttribute('data-live'), 'kept');
    await byId('chrome-app-menu-trigger').click();

    fs.writeFileSync(panel, original);
    await ready();
    await until(async () => (await input.inputValue()) === draft, 'draft restored after render error');
    assert.equal(await nav.getAttribute('data-live'), 'kept');

    // 11. App shell reload
    const chromeFile = join(defaults, 'app/chrome.tsx');
    fs.writeFileSync(
      chromeFile,
      fs.readFileSync(chromeFile, 'utf8').replace('"workspace-title"', '"workspace-reloaded"'),
    );
    await byId('workspace-reloaded').waitFor();
    await ready();
    await until(async () => (await input.inputValue()) === draft, 'draft restored after app shell reload');

    // 12. Start a new session in Code mode and verify pixelEwe L0/L1/L2 companion.
    await byId('pixel-ewe-l0').waitFor();
    await byId('chrome-mode-code').click();
    await byId('code-sidebar').waitFor();
    await byId('chrome-app-menu-trigger').click();
    await byId('app-menu-new-session').click();
    await byId('conversation-empty-state').waitFor();
    await page.screenshot({ path: 'target/workbench-empty-code.png' });
    await input.fill('Hello from the new session');
    await byId('conversation-composer-send').click();
    await byId('chrome-more-trigger').waitFor();
    assert.equal(await byId('conversation-empty-state').count(), 0);
    await until(
      async () => (await byId('conversation-messages').innerText()).includes('离线预览模式'),
      'offline reply received',
    );
    await until(async () => (await input.inputValue()) === '', 'composer cleared');
    await byId('code-composer-box').waitFor();
    await byId('chrome-mode-chat').click();
    await byId('chat-sidebar').waitFor();
    await byId('nav-new-session-proj-ewe-workspace').waitFor();

    // An image-only turn shows the thumbnail without a filename or model prompt.
    await input.evaluate(async (el) => {
      const canvas = document.createElement('canvas');
      const png = await new Promise((resolve) => canvas.toBlob(resolve));
      const files = new DataTransfer();
      files.items.add(new File([png], 'only.png', { type: 'image/png' }));
      el.dispatchEvent(new ClipboardEvent('paste', { clipboardData: files, bubbles: true, cancelable: true }));
    });
    await byId('conversation-composer-attachments').waitFor();
    await byId('conversation-composer-send').click();
    const images = app.locator('[data-testid^="message-attachments-"]');
    await images.waitFor();
    await until(() => images.evaluate((el) => el.querySelector('img')?.naturalWidth > 0), 'thumbnail loaded');
    assert.equal(await images.evaluate((el) => el.parentElement.innerText.trim()), '');

    // 13. Remove & restore navigator extension
    const dir = join(defaults, 'extensions/navigator');
    fs.renameSync(dir, join(root, 'removed'));
    await byId('slot-status-navigator').waitFor();
    assert(await input.isEnabled());
    fs.renameSync(join(root, 'removed'), dir);
    await byId('navigator').waitFor();

    // 14. Security guards (dev-defaults enables DevTools by default; /__dev/shell/* requires shell_nonce -> 403)
    assert.equal((await page.request.get(base + '/api/extensions?key=nonexistent')).status(), 404);
    assert.equal((await page.request.get(base + '/api/extensions?key=navigator&rev=stale')).status(), 409);
    assert.equal((await page.request.get(base + '/__dev/shell/approvals')).status(), 403);
    assert.deepEqual(errors, []);
    console.log(
      'PASS P3 Chromium',
      browser.version(),
      '14 extensions, keep-alive stacks, drawers, overlays, Escape, theme, draft, hot update, recovery and render boundary',
    );
  } catch (error) {
    console.error(log.slice(-3000));
    if (page) {
      console.error(await page.locator('body').innerText());
      console.error(
        await page
          .frames()[1]
          ?.locator('body')
          .innerText({ timeout: 1000 })
          .catch(() => 'frame not ready'),
      );
      await page.screenshot({ path: 'target/workbench-failure.png' });
    }
    throw error;
  } finally {
    await browser?.close().catch(() => {});
    server.kill();
    await delay(150);
    try { fs.rmSync(root, { recursive: true, force: true }); } catch {}
  }
})().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
