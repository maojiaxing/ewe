const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const { chromium } = require('../lib/cdp-browser.cjs');

process.chdir(__dirname);
const cargo = (...args) => execFileSync('cargo', args, { maxBuffer: 32 << 20 });
cargo('build', '--lib', '--target', 'wasm32-unknown-unknown');
cargo('run', '--', 'web');
const metadata = JSON.parse(cargo('metadata', '--format-version', '1', '--filter-platform', 'wasm32-unknown-unknown'));
const runtime = metadata.packages.find(p => p.name === 'nsh-platform-web' && p.version === '0.11.0');
const web = path.join(path.dirname(runtime.manifest_path), 'web');
const wasm = path.join(metadata.target_directory, 'wasm32-unknown-unknown/debug/single_tree_p0.wasm');
// Use the real parent and frame policies, including the /nsh/ path restriction.
const source = fs.readFileSync('../../crates/ewe-platform/src/web/mod.rs', 'utf8');
const policy = prefix => source.split('"').find(s => s.startsWith('default-src ' + prefix));
const server = http.createServer(({url}, res) => {
  if (url === '/' || url === '/frame') {
    const host = '127.0.0.1:' + server.address().port;
    const csp = url === '/' ? policy("'self'") : policy("'none'").replaceAll('{nsh_sources}', 'http://' + host + '/nsh/ https://' + host + '/nsh/');
    res.writeHead(200, { 'Content-Type': 'text/html', 'Content-Security-Policy': csp });
    return res.end(fs.readFileSync(url === '/' ? 'index.html' : 'frame.html'));
  }
  if (url === '/favicon.ico') return res.writeHead(204).end();
  let file;
  if (url === '/nsh/nsh.wasm') file = wasm;
  if (/^\/nsh\/(nsh|browser\/[a-z-]+)\.js$/.test(url)) file = path.join(web, url.slice(5));
  if (/^\/api\/(app|peer|v[123])\.js$/.test(url)) file = 'target/web/' + url.slice(5);
  if (!file || !fs.existsSync(file)) return res.writeHead(404).end();
  if (url.startsWith('/nsh/')) res.setHeader('Access-Control-Allow-Origin', '*');
  res.setHeader('Content-Type', file === wasm ? 'application/wasm' : 'text/javascript');
  fs.createReadStream(file).pipe(res);
});

async function check(browser) {
  const page = await browser.newPage({ viewport: { width: 720, height: 360 } });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', e => errors.push(String(e)));
  page.on('console', msg => { if (msg.type() === 'error') errors.push(msg.text()); });
  const requests = [];
  page.on('response', res => { if (res.ok()) requests.push(new URL(res.url()).pathname); });
  const frame = page.frameLocator('iframe');
  const probe = frame.getByTestId('probe');
  async function run(data = {}) {
    const state = await page.evaluate(data => run(data), data);
    assert(!state.stale, JSON.stringify(state));
    return state;
  }
  const install = name => run({ name, slot: name === 'peer.js' ? 'peer' : 'probe' });
  async function boot(name) {
    assert.equal((await run({ name: 'app.js' })).origin, 'null');
    assert.equal(await page.locator('iframe').count(), 1);
    assert.equal(await page.locator('iframe').getAttribute('sandbox'), 'allow-scripts');
    const peer = await install('peer.js');
    assert.equal(peer.result, undefined, peer.result);
    const state = await install(name);
    assert.equal(state.result, undefined, state.result);
    await probe.waitFor();
    assert.match(await probe.innerText(), new RegExp('probe ' + name.slice(0, 2)));
    assert.equal(state.active.probe.first, '#f2f4f6ff');
    assert.equal(await probe.evaluate(el => getComputedStyle(el).backgroundColor), 'rgb(242, 244, 246)');
    await page.getByRole('button', {name: 'Review'}).click();
    await page.getByText('Reviewed').waitFor();
    return state;
  }
  try {
    await page.goto('http://127.0.0.1:' + server.address().port);
    const first = await boot('v1.js');
    assert(requests.includes('/nsh/browser/rewrite.js'));
    assert.equal(requests.filter(path => path === '/nsh/nsh.wasm').length, 1);
    await page.screenshot({path: 'target/light.png'});
    await frame.getByTestId('toggle').click();
    await frame.getByText('Theme: dark').waitFor();
    const bad = await run({ theme: 'invalid' });
    assert.match(bad.result, /setTheme/);
    assert.equal(bad.color, '#142434ff');
    assert.equal(await probe.evaluate(el => getComputedStyle(el).backgroundColor), 'rgb(20, 36, 52)');
    await page.screenshot({path: 'target/dark.png'});
    assert.equal((await run({theme: 'light'})).color, first.color);
    const second = await install('v2.js');
    assert.equal(second.active.probe.version, 2);
    const restored = await install('v3.js');
    assert.match(restored.result, /P0 activation v3/);
    assert.match(restored.result, /p0\/v3.js/);
    assert.equal(restored.active.probe.version, 2);
    assert(restored.active.probe.generation > second.active.probe.generation);
    assert.equal(restored.active.peer.generation, first.active.peer.generation);
    const removed = await run({ remove: 'probe' });
    assert.equal(removed.result, undefined);
    await probe.waitFor({state: 'detached'});
    const empty = await run({pulse: true});
    assert.equal(empty.active.probe, undefined);
    assert.equal(empty.retired, 3);
    assert.equal(empty.count, 1);
    await install('v2.js');
    await run({pulse: true});
    await frame.getByText('probe v2 / 2').waitFor();
    await frame.getByText('peer v1 / 2').waitFor();
    const live = await run();
    assert.equal(live.active.probe.events, 1);
    assert.equal(live.active.peer.events, 2);
    assert(live.active.peer.ticks > 0);
    const sandbox = page.frames().find(f => f.url().endsWith('/frame'));
    const cdp = await page.context().newCDPSession(sandbox);
    async function heap() {
      await cdp.send('HeapProfiler.collectGarbage');
      return (await cdp.send('Runtime.getHeapUsage')).usedSize;
    }
    const before = await heap();
    let last = live.active.probe.generation;
    for (let round = 1; round <= 100; round++) {
      if (round % 10 === 2) {
        assert.throws(() => execFileSync('cargo', ['run', '--quiet', '--', 'invalid'], {stdio: 'pipe'}), /broken\.tsx/);
        assert.equal((await run()).active.probe.generation, last);
      }
      if (round % 10 === 0) {
        await run({remove: 'probe'});
        await probe.waitFor({state: 'detached'});
        assert.equal((await run()).active.probe, undefined);
      }
      const fail = round % 10 === 5;
      const update = await install(fail ? 'v3.js' : 'v2.js');
      if (fail) assert.match(update.result, /P0 activation v3/);
      else assert.equal(update.result, undefined);
      const state = await run({pulse: true});
      assert.equal(state.count, round + 2);
      assert.equal(state.active.peer.events, round + 2);
      assert.equal(state.active.probe.events, 1);
      assert.equal(state.active.probe.version, 2);
      assert.equal(state.active.probe.generation, ++last);
    }
    console.log('100 updates, JS heap after GC (bytes):', before, await heap());
    await page.reload();
    await boot('v2.js');
    assert.deepEqual(errors, []);
    console.log('PASS Chromium', browser.version(), 'NSH', runtime.version, live);
  } finally {
    if (errors.length) console.error(errors);
  }
}

server.listen(0, '127.0.0.1', async () => {
  let browser;
  try {
    browser = await chromium.launch({ executablePath: process.env.CHROMIUM });
    await check(browser);
  } catch (error) {
    console.error(error);
    process.exitCode = 1;
  } finally {
    await browser?.close();
    server.close();
  }
});
