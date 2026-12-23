// Linux: NODE_PATH=... EWE_TEST_NSH=/path/to/nsh-web node tests/devtools-web.cjs
// Requires Playwright Chromium, util-linux script and a Web-enabled target/debug/ewe.
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const fs = require('node:fs');
const { resolve } = require('node:path');
const { setTimeout: delay } = require('node:timers/promises');
const { chromium } = require('playwright');

const runtime = fs.realpathSync(process.env.EWE_TEST_NSH);
const root = fs.mkdtempSync('/tmp/ewe-dev-');
const env = { HOME: root, XDG_RUNTIME_DIR: root, PATH: process.env.PATH, RUST_LOG: 'ewe_platform::web=info' };
const exe = resolve('target/debug/ewe');
const slot = 'panel-toolbox';
const modKey = 'toolbox';
const defaultsMode = process.argv.includes('--defaults');
const source = defaultsMode ? `${root}/defaults` : `${root}/.config/ewe`;
if (defaultsMode) fs.cpSync('defaults', source, { recursive: true });
const src = `${source}/mods/${modKey}/index.tsx`;
fs.mkdirSync(`${root}/.cache/ewe`, { recursive: true });
fs.symlinkSync(runtime, `${root}/.cache/ewe/nsh-web`);
const mode = defaultsMode
  ? `--dev-defaults --mock --defaults-dir ${source}`
  : '--no-dev-defaults --xdg --devtools';
const server = spawn('script', ['-qec', `exec target/debug/ewe web ${mode} --addr 127.0.0.1:0`, '/dev/null'], { env });
let log = '';
server.stdout.on('data', data => { log += data; });
function dev(...args) {
  const r = spawnSync(exe, ['dev', ...args, '--json'], { env, encoding: 'utf8', timeout: 65000 });
  assert.ok(r.stdout, r.stderr || String(r.error));
  return JSON.parse(r.stdout);
}
async function until(read) {
  const deadline = Date.now() + 45000;
  do {
    const value = await read();
    if (value) return value;
    await delay(100);
  } while (Date.now() < deadline);
  throw Error(`timeout: ${read}\n${log}\n${JSON.stringify(dev('inspect'))}`);
}
async function pair(view, action = 'allow', scope = 'inspect', retries = 10) {
  const start = log.length;
  const cli = spawn(exe, ['dev','--view',view,'pair','--block',slot,'--scope',scope,'--json'], { env });
  let out = '', prompt = '';
  cli.stdout.on('data', data => { out += data; });
  cli.stderr.on('data', data => { prompt += data; });
  const code = await until(() => log.slice(start).match(/allow (\w{8})/)?.[1] || cli.exitCode !== null);
  if (code === true) {
    assert.equal(JSON.parse(out).error.kind, 'busy');
    await delay(250);
    assert.ok(retries > 0, 'pairing stayed busy');
    return pair(view, action, scope, retries - 1);
  }
  await until(() => prompt.includes(code));
  server.stdin.write(`${action} ${code}\n`);
  await until(() => cli.exitCode !== null);
  assert.equal(cli.exitCode, action === 'allow' ? 0 : 3, out);
  assert.equal(JSON.parse(out).token, undefined);
}

(async () => {
  const browser = await chromium.launch();
  try {
    const url = await until(() => log.match(/http:\/\/127\.0\.0\.1:\d+/)?.[0]);
    const good = `import { mount, Text } from 'nsh'; import { View } from 'ewe/ui';
      mount(() => <View testID="session-count"><Text>会话 2</Text></View>);`;
    const original = fs.readFileSync(src);
    const page = await browser.newPage();
    page.on('pageerror', err => console.error(err.message));
    page.on('console', msg => { if (msg.type() === 'error' && !msg.text().includes('SECRET_SENTINEL')) console.error(msg.text().slice(0, 300)); });
    await page.goto(url);
    const views = () => dev('instances').instances[0]?.views;
    const first = await until(() => views()?.[0]);
    assert.equal(dev('inspect').error.kind, 'denied');
    await pair(first);
    assert.equal(dev('capabilities').granted[0], 'inspect');
    assert.equal(dev('mods','list').items.length, 1);
    assert.equal(dev('layout','tree').authored[0].hidden, true);
    assert.equal(dev('inspect','--block','pane-chat').error.kind, 'denied');
    const inspect = () => dev('inspect','--block',slot).mod;
    await until(() => inspect()?.instance.state === 'mounted');
    assert.equal(inspect().instance.visible, false);
    const create = ['draft','create','--block','workspace-side','--mod','session-stats'];
    assert.equal(dev(...create).error.kind, 'denied');
    if (defaultsMode) {
      const info = dev('inspect');
      assert.equal(info.mod.source, 'defaults');
      assert.equal(info.mod.path, `${source}/mods/${modKey}`);
      assert.equal(info.paths.frame, `${source}/frame`);
      assert.deepEqual(dev('instances').instances[0].scopes, ['inspect']);
      assert.equal(dev('pair','--block',slot,'--scope','inspect,draft').error.kind, 'denied');
      const layout = `${source}/layouts/main.json`;
      const authored = JSON.parse(fs.readFileSync(layout));
      const update = await page.request.post(`${url}/api/layout`, { data: {raw: JSON.stringify(authored)} });
      assert.equal(update.status(), 400);
      await page.evaluate(() => runCommand('theme.toggle'));
      assert.deepEqual(fs.readFileSync(`${source}/settings.json`), fs.readFileSync('defaults/settings.json'));
      assert.equal(fs.existsSync(`${source}/mods/installed.json`), false);
      assert.equal(fs.existsSync(`${root}/.config/ewe`), false);
      assert.equal(fs.existsSync(`${root}/.local/share/ewe`), false);
      await page.evaluate(() => runCommand('workspace.panel.open', { slot: 'workspace-side', panelId: 'toolbox' }));
      await until(() => inspect()?.instance.visible);
      const old = inspect().builtRevision;
      fs.writeFileSync(src, good);
      await until(() => { const m = inspect(); return m.builtRevision !== old && m.instance.mountedRevision === m.builtRevision; });
      const text = page.frameLocator('[data-node-id="panel-toolbox"] iframe').getByTestId('session-count');
      assert.equal(await text.innerText(), '会话 2');
      fs.writeFileSync(src, 'const broken = <View');
      await until(() => inspect()?.latestAttempt?.status === 'failed');
      assert.equal(await text.innerText(), '会话 2');
      await page.evaluate(() => runCommand('frame.open', { screen: 'settings' }));
      const frame = page.frameLocator('#frame-box iframe');
      await page.waitForFunction(() => iframePool.get('frame:settings')?.state === 'mounted');
      fs.writeFileSync(`${source}/frame/settings/index.tsx`, good.replace('会话 2','设置预览'));
      assert.equal(await frame.getByTestId('session-count').innerText(), '设置预览');
      console.log('defaults: layout, mod and frame hot reload, last good frame, no config writes or user data');
      return;
    }
    await pair(first, 'allow', 'inspect,draft');
    assert.deepEqual(dev('capabilities').granted, ['inspect','draft']);
    assert.ok(!dev('capabilities').unsupported.includes('preview'));
    assert.equal(dev('preview','open','--draft','missing','--revision','r1').error.kind, 'denied');
    const config = `${root}/.config/ewe`;
    function production() {
      return fs.readdirSync(config, {recursive:true}).sort().map(key => {
        const path = `${config}/${key}`;
        return [key, fs.statSync(path).isFile() ? fs.readFileSync(path, 'utf8') : null];
      });
    }
    const before = production();
    const draft = dev(...create, '--operation-id', 'first');
    assert.equal(draft.status, 'editing', JSON.stringify(draft));
    assert.equal(dev(...create, '--operation-id','first').draftId, draft.draftId);
    assert.equal(dev(...create.slice(0,-1),'other','--operation-id','first').error.kind,'invalid_params');
    assert.equal(dev(...create.slice(0,-1),'../outside').error.kind, 'invalid_params');
    assert.equal(dev(...create.slice(0,-1),'navigator').status,'failed');
    assert.ok(fs.existsSync(draft.skill) && fs.existsSync(draft.sdk));
    const id = ['--draft',draft.draftId];
    const check = () => dev('check',...id);
    const status = () => dev('draft','status',...id);
    const entry = `${draft.workDir}/index.tsx`;
    const manifest = `${draft.workDir}/mod.json`;
    const code = fs.readFileSync(entry,'utf8');
    const spec = JSON.parse(fs.readFileSync(manifest,'utf8'));
    const initialCheck = dev('check',...id,'--operation-id','build-1');
    assert.equal(initialCheck.status,'checked',JSON.stringify(initialCheck));
    assert.equal(initialCheck.mounted,false);
    assert.equal(dev('check',...id,'--operation-id','build-1').revision,initialCheck.revision);
    assert.equal(status().revision,initialCheck.revision);
    const candidate = r => `${root}/.cache/ewe/devtools/candidates/${r}`;
    const snapshot = candidate(initialCheck.revision);
    assert.equal(fs.readFileSync(`${snapshot}/index.tsx`,'utf8'),code);
    const derived = JSON.parse(fs.readFileSync(`${snapshot}/layout.json`,'utf8'));
    const derivedSide = derived.root.children[1].children[2];
    assert.equal(derivedSide.profiles.default.defaultPanel, 'session-stats');
    assert.equal(derivedSide.hidden, false);
    fs.unlinkSync(`${snapshot}/bundle.js`);
    assert.equal(status().status,'stale');
    const secondCheck = check();
    assert.equal(secondCheck.status,'checked');
    assert.notEqual(secondCheck.revision, initialCheck.revision);
    fs.writeFileSync(entry,'const broken = <View SECRET_SENTINEL');
    assert.equal(status().status,'stale');
    const failure = check();
    assert.equal(failure.status,'failed');
    assert.ok(!JSON.stringify(failure).includes('SECRET_SENTINEL'));
    assert.equal(failure.revision,null);
    assert.match(failure.diagnostics[0].message,/index\.tsx:1:\d+/);
    fs.writeFileSync(entry, "import '../outside';");
    assert.equal(check().status, 'failed');
    assert.ok(!fs.existsSync(snapshot));
    fs.writeFileSync(entry,code);
    for (const [field, value, phase] of [['entry','../index.tsx','manifest'],['capabilities',{host:['*']},'permission']]) {
      fs.writeFileSync(manifest, JSON.stringify({...spec,[field]:value}));
      assert.equal(check().diagnostics[0].phase,phase);
    }
    fs.writeFileSync(manifest,JSON.stringify(spec));
    fs.unlinkSync(entry);
    fs.symlinkSync(src,entry);
    assert.equal(check().diagnostics[0].phase,'snapshot');
    fs.unlinkSync(entry);
    fs.writeFileSync(entry,code);
    const fixed = check();
    assert.equal(fixed.status,'checked',JSON.stringify(fixed));
    assert.notEqual(fixed.revision,initialCheck.revision);
    assert.equal(dev('draft','discard',...id).status,'discarded');
    assert.ok(!fs.existsSync(draft.workDir) && !fs.existsSync(candidate(fixed.revision)));
    // M3：授权 inspect,draft,preview 后在隔离预览帧挂载草稿并测试固定夹具 2 -> 3 -> 0 与主题切换。
    await pair(first, 'allow', 'inspect,draft,preview');
    assert.deepEqual(dev('capabilities').granted, ['inspect','draft','preview']);
    const previewDraft = dev(...create, '--operation-id', 'm3-draft');
    assert.equal(previewDraft.status, 'editing', JSON.stringify(previewDraft));
    const previewIdArgs = ['--draft', previewDraft.draftId];
    const previewCheck = dev('check', ...previewIdArgs, '--operation-id', 'm3-check');
    assert.equal(previewCheck.status, 'checked', JSON.stringify(previewCheck));
    const opened = dev(
      'preview', 'open',
      '--draft', previewDraft.draftId,
      '--revision', previewCheck.revision,
      '--operation-id', 'm3-open'
    );
    assert.equal(opened.state, 'loading', JSON.stringify(opened));
    assert.equal(
      dev('preview', 'open', '--draft', previewDraft.draftId, '--revision', previewCheck.revision, '--operation-id', 'm3-open').previewId,
      opened.previewId
    );
    await until(() => {
      const st = dev('preview', 'status', '--preview', opened.previewId);
      return st.state === 'mounted' && st.visible;
    });
    const previewFrame = page.frameLocator(`[data-preview-id="${opened.previewId}"] iframe`);
    const previewCount = previewFrame.getByTestId('session-count');
    await previewCount.waitFor({ state: 'visible', timeout: 10000 });
    assert.equal(await previewCount.innerText(), '会话 2');
    const fx3 = dev('fixture', 'apply', '--preview', opened.previewId, '--name', 'three-sessions', '--operation-id', 'm3-fx-3');
    assert.equal(fx3.sent, true);
    assert.equal(fx3.fixtureSeq, 2);
    await until(async () => (await previewCount.innerText()) === '会话 3');
    const fx0 = dev('fixture', 'apply', '--preview', opened.previewId, '--name', 'empty-sessions', '--operation-id', 'm3-fx-0');
    assert.equal(fx0.fixtureSeq, 3);
    await until(async () => (await previewCount.innerText()) === '会话 0');
    const fxTheme = dev('fixture', 'apply', '--preview', opened.previewId, '--name', 'theme-light', '--operation-id', 'm3-fx-light');
    assert.equal(fxTheme.fixtureSeq, 4);
    assert.equal(dev('fixture', 'apply', '--preview', opened.previewId, '--name', 'not-a-fixture').error.kind, 'invalid_params');

    // M4：在隔离预览上测试 ui tree/get/wait、screenshot 降级、固定验收场景 session-count-reactivity 及反例（固定数字、重复 testID、隐藏、过期）。
    const uiTree = dev('ui', 'tree', '--preview', opened.previewId);
    assert.equal(uiTree.evidenceSource, 'frame_dom');
    assert.ok(uiTree.tree && uiTree.nodeCount > 0);
    const uiMissing = dev('ui', 'get', '--preview', opened.previewId, '--test-id', 'missing-node');
    assert.equal(uiMissing.status, 'failed');
    assert.equal(uiMissing.reason, 'not_found');
    assert.equal(dev('screenshot', '--preview', opened.previewId).error.kind, 'denied');
    const verifyPass = dev('verify', '--preview', opened.previewId, '--operation-id', 'm4-verify-pass');
    assert.equal(verifyPass.status, 'passed', JSON.stringify(verifyPass));
    assert.equal(verifyPass.scenario, 'session-count-reactivity');
    assert.ok(['browser', 'frame_dom'].includes(verifyPass.evidenceSource), JSON.stringify(verifyPass));
    assert.ok(Array.isArray(verifyPass.unverified) && verifyPass.unverified.includes('theme_readability'));
    assert.equal(verifyPass.checks.find(c => c.name === 'initial')?.observed, '会话 2');
    assert.equal(verifyPass.checks.find(c => c.name === 'reactive_update')?.observed, '会话 3');
    assert.equal(verifyPass.checks.find(c => c.name === 'empty_state')?.observed, '会话 0');
    assert.equal(verifyPass.checks.find(c => c.name === 'theme_switch')?.status, 'passed');
    assert.equal(verifyPass.checks.find(c => c.name === 'theme_readability')?.status, 'needs_review');
    const verifyStatus = dev('verify', 'status', '--run', verifyPass.runId);
    assert.equal(verifyStatus.runId, verifyPass.runId);
    assert.equal(verifyStatus.status, 'passed');
    const uiGot = dev('ui', 'get', '--preview', opened.previewId, '--test-id', 'session-count');
    assert.equal(uiGot.status, 'ok');
    assert.equal(uiGot.node.text, '会话 0');
    assert.equal(uiGot.node.visible, true);
    const uiWaited = dev(
      'ui', 'wait', '--preview', opened.previewId,
      '--test-id', 'session-count', '--state', 'text', '--expected-text', '会话 0',
      '--timeout-ms', '1000', '--operation-id', 'm4-wait-ok'
    );
    assert.equal(uiWaited.status, 'ok');

    // M4 反例 1：修改草稿使当前预览候选过期，verify/ui 必须返回 stale。
    const previewEntry = `${previewDraft.workDir}/index.tsx`;
    const previewOrigCode = fs.readFileSync(previewEntry, 'utf8');
    fs.writeFileSync(previewEntry, `import { mount, Text } from 'nsh'; import { View } from 'ewe/ui';
      mount(() => <View testID="session-count"><Text>会话 2</Text></View>);`);
    assert.equal(dev('ui', 'get', '--preview', opened.previewId, '--test-id', 'session-count').error.kind, 'stale');
    assert.equal(dev('verify', '--preview', opened.previewId, '--operation-id', 'm4-verify-stale').error.kind, 'stale');
    const closed = dev('preview', 'close', '--preview', opened.previewId, '--operation-id', 'm3-close');
    assert.equal(closed.state, 'closed');
    assert.equal(await page.locator(`[data-preview-id="${opened.previewId}"]`).count(), 0);

    // M4 反例 2：固定数字不随夹具更新 -> reactive_update 必须 failed。
    const staticCheck = dev('check', ...previewIdArgs, '--operation-id', 'm4-static-check');
    assert.equal(staticCheck.status, 'checked');
    const staticPreview = dev('preview', 'open', '--draft', previewDraft.draftId, '--revision', staticCheck.revision, '--operation-id', 'm4-static-open');
    const staticVerify = dev('verify', '--preview', staticPreview.previewId, '--operation-id', 'm4-static-verify');
    assert.equal(staticVerify.status, 'failed', JSON.stringify(staticVerify));
    assert.equal(staticVerify.checks.find(c => c.name === 'reactive_update')?.status, 'failed');
    assert.equal(staticVerify.checks.find(c => c.name === 'reactive_update')?.observed, '会话 2');
    dev('preview', 'close', '--preview', staticPreview.previewId, '--operation-id', 'm4-static-close');

    // M4 反例 3：重复 testID -> failed (duplicate_test_id)。
    fs.writeFileSync(previewEntry, `import { mount, Text } from 'nsh'; import { View } from 'ewe/ui';
      mount(() => <View><View testID="session-count"><Text>会话 2</Text></View><View testID="session-count"><Text>会话 2</Text></View></View>);`);
    const dupCheck = dev('check', ...previewIdArgs, '--operation-id', 'm4-dup-check');
    assert.equal(dupCheck.status, 'checked');
    const dupPreview = dev('preview', 'open', '--draft', previewDraft.draftId, '--revision', dupCheck.revision, '--operation-id', 'm4-dup-open');
    const dupVerify = dev('verify', '--preview', dupPreview.previewId, '--operation-id', 'm4-dup-verify');
    assert.equal(dupVerify.status, 'failed', JSON.stringify(dupVerify));
    assert.equal(dupVerify.checks.find(c => c.name === 'initial')?.reason, 'duplicate_test_id');
    dev('preview', 'close', '--preview', dupPreview.previewId, '--operation-id', 'm4-dup-close');

    // M4 反例 4：隐藏节点 -> failed (not_visible)。
    fs.writeFileSync(previewEntry, `import { mount, Text } from 'nsh'; import { View } from 'ewe/ui';
      mount(() => <View testID="session-count" style={{ opacity: 0 }}><Text>会话 2</Text></View>);`);
    const hiddenCheck = dev('check', ...previewIdArgs, '--operation-id', 'm4-hidden-check');
    assert.equal(hiddenCheck.status, 'checked');
    const hiddenPreview = dev('preview', 'open', '--draft', previewDraft.draftId, '--revision', hiddenCheck.revision, '--operation-id', 'm4-hidden-open');
    const hiddenVerify = dev('verify', '--preview', hiddenPreview.previewId, '--operation-id', 'm4-hidden-verify');
    assert.equal(hiddenVerify.status, 'failed', JSON.stringify(hiddenVerify));
    assert.equal(hiddenVerify.checks.find(c => c.name === 'initial')?.reason, 'not_visible');
    dev('preview', 'close', '--preview', hiddenPreview.previewId, '--operation-id', 'm4-hidden-close');

    fs.writeFileSync(previewEntry, previewOrigCode);
    // M5：提交启用确认提案，由宿主交互终端确认启用、正式窗口复核、再由宿主终端回退并确认生产配置恢复原样。
    const actCheck = dev('check', ...previewIdArgs, '--operation-id', 'm5-check');
    assert.equal(actCheck.status, 'checked');
    const actLogStart = log.length;
    const actReq = dev(
      'activate', 'request',
      '--draft', previewDraft.draftId,
      '--revision', actCheck.revision,
      '--operation-id', 'm5-req'
    );
    assert.equal(actReq.status, 'pending_confirmation', JSON.stringify(actReq));
    const actCode = await until(() => log.slice(actLogStart).match(/activate (\w{8})/)?.[1]);
    assert.equal(actCode, actReq.code);
    server.stdin.write(`activate ${actCode}\n`);
    await until(() => dev('activate', 'status', '--code', actCode).status === 'activated');
    assert.ok(fs.existsSync(`${config}/mods/session-stats/mod.json`));
    assert.ok(fs.existsSync(`${config}/layouts/main-session-stats.json`));
    assert.equal(dev('layout', 'tree').name, 'main-session-stats');
    server.stdin.write('rollback\n');
    await until(() => dev('layout', 'tree').name === 'main');
    assert.ok(!fs.existsSync(`${config}/mods/session-stats`));
    assert.ok(!fs.existsSync(`${config}/layouts/main-session-stats.json`));
    assert.equal(dev('draft', 'discard', ...previewIdArgs, '--operation-id', 'm3-discard').status, 'discarded');
    console.log('M3+M4+M5: isolated preview, verify pass & negative cases, trusted activation & rollback');
    // 恢复 M2 剩余检查（基线变化与旧草稿清理）
    await pair(first, 'allow', 'inspect,draft');
    const freshDraft = dev(...create, '--operation-id', 'm2-after-m3');
    const freshId = ['--draft', freshDraft.draftId];
    const freshCheck = dev('check', ...freshId, '--operation-id', 'm2-after-m3-check');
    assert.equal(freshCheck.status, 'checked');
    const events = dev('events','--mod',slot,'--since','0');
    assert.ok(JSON.stringify(events).includes('draft.checked'));
    assert.ok(JSON.stringify(events).includes('preview.opened'));
    assert.ok(JSON.stringify(events).includes('fixture.sent'));
    assert.ok(!JSON.stringify(events).includes(draft.workDir));
    assert.deepEqual(production(),before);
    assert.equal(inspect().instance.visible,false);
    await page.evaluate(() => runCommand('workspace.panel.open', { slot: 'workspace-side', panelId: 'toolbox' }));
    await until(() => inspect()?.instance.visible);
    assert.equal(dev('draft', 'status', ...freshId).status,'stale');
    assert.equal(dev('check', ...freshId).error.kind,'base_changed');
    assert.equal(dev('draft','discard',...freshId).status,'discarded');
    assert.ok(!fs.existsSync(freshDraft.workDir) && !fs.existsSync(candidate(freshCheck.revision)));
    assert.equal(dev('draft', 'status', ...freshId).error.kind,'target_unavailable');
    assert.deepEqual(production(),before);
    assert.deepEqual(fs.readFileSync(src),original);
    console.log('M2: isolated draft, real bundle, permissions, stale checks, discard and unchanged production');
    const old = inspect().builtRevision;
    fs.writeFileSync(src, good);
    await until(() => {const mod=inspect(); return mod.builtRevision !== old && mod.instance.mountedRevision === mod.builtRevision;});
    assert.equal(dev(...create).status, 'failed');
    const initial = inspect();
    assert.equal(initial.instance.mountedRevision, initial.builtRevision);
    const text = page.frameLocator('[data-node-id="panel-toolbox"] iframe').getByTestId('session-count');
    await text.waitFor({ state: 'visible', timeout: 10000 });
    assert.equal(await text.innerText(), '会话 2');
    fs.writeFileSync(src, 'const broken = <View SECRET_SENTINEL');
    await until(() => inspect()?.latestAttempt?.status === 'failed');
    const failed = inspect();
    assert.notEqual(failed.sourceRevision, initial.sourceRevision);
    assert.deepEqual(failed.instance, initial.instance);
    assert.equal(await text.innerText(), '会话 2');
    const diagnostics = dev('diagnostics','--mod',slot);
    assert.equal(diagnostics.items.at(-1).revision, failed.sourceRevision);
    assert.ok(!JSON.stringify(diagnostics).includes('SECRET_SENTINEL'));
    assert.match(diagnostics.items.at(-1).message, /index\.tsx/);
    // 同一版编译错误，新页面没有上一帧，不能套用第一个页面的挂载证据。
    const other = await browser.newPage();
    await other.goto(url);
    const second = await until(() => views().find(id => id !== first));
    assert.equal(dev('inspect').error.kind, 'target_ambiguous');
    assert.equal(dev('--view',second,'inspect').error.kind, 'denied');
    await pair(second);
    await until(() => dev('--view',second,'inspect').mod.instance.state === 'error');
    assert.equal(dev('--view',second,'inspect').mod.instance.mountedRevision, null);
    assert.equal(dev('--view',first,'inspect').mod.instance.mountedRevision, initial.builtRevision);
    await other.close();
    await until(() => views().length === 1);
    await page.bringToFront();
    fs.writeFileSync(src, good.replace('会话 2', '会话 3'));
    await until(() => {
      const mod = inspect();
      return mod.instance.mountedRevision === mod.sourceRevision && mod.sourceRevision !== initial.sourceRevision;
    });
    assert.equal(await text.innerText(), '会话 3');
    // 无效布局不能覆盖已运行的布局。
    fs.writeFileSync(`${root}/.config/ewe/layouts/main.json`, '{invalid');
    await until(() => dev('layout', 'tree').hasError);
    assert.equal(await text.innerText(), '会话 3');
    const follower = spawn(exe, ['dev','events','--follow','--json'], { env });
    let feed = '';
    follower.stdout.on('data', data => { feed += data; });
    await until(() => feed.includes('mount.confirmed'));
    assert.equal(dev('unpair').revoked, true);
    await until(() => follower.exitCode !== null);
    assert.equal(follower.exitCode, 3);
    assert.equal(JSON.parse(feed.trim().split('\n').at(-1)).error.kind, 'denied');
    assert.equal(dev('inspect').error.kind, 'denied');
    await pair(first, 'deny');
    assert.equal(dev('inspect').error.kind, 'denied');
    await page.close();
    await until(() => dev('instances').instances[0]?.views.length === 0);
    assert.equal(dev('inspect').error.kind, 'target_unavailable');
    console.log('Web DevTools: hidden → visible → failed build keeps old frame → repaired → revoked → disconnected');
  } finally { await browser.close(); }
})().catch(err => { console.error(err); process.exitCode = 1; }).finally(async () => {
  server.stdin.end('\x03');
  if (server.exitCode === null) await new Promise(done => server.once('exit', done));
  fs.rmSync(root, { recursive: true, force: true });
});
