---
name: ui-inspect
description: 用真实证据观测与核验 ewe 的界面改动（源码热加载、隔离预览、诊断、UI 树、夹具、验收与截图）。修改任何用户可见界面后、汇报完成或发起启用提案前必读。
---

# ewe 界面观测与核验

没有对应阶段的真实观测证据，不宣称界面已生效或行为正确。

## 1. 五类事实不可混淆

1. **源码变更**（`mod.sourceRevision`）≠ 构建成功；
2. **构建成功**（`mod.builtRevision`）≠ 页面挂载；
3. **实例挂载**（`mod.instance.mountedRevision`）≠ 有效可见；
4. **有效可见**（`mod.instance.visible`）≠ 行为正确；
5. **行为正确**必须由对应交互、状态变化、主题切换和无新增错误证明。

Web DevTools 模式下新版编译失败时旧帧可能仍在显示；必须同时核对 `latestAttempt`、`builtRevision`、`instance.mountedRevision` 与 `diagnostics`。

## 2. 工具通道与目标选择

- **已授权 Agent 会话**：通过 MCP 工具调用 `ewe_dev_*`（`ewe_dev_inspect`、`ewe_dev_capabilities`、`ewe_dev_layout_tree`、`ewe_dev_mods_inspect`、`ewe_dev_diagnostics`、`ewe_dev_events`、`ewe_dev_preview_*`、`ewe_dev_fixture_apply`、`ewe_dev_ui_*`、`ewe_dev_verify_*`、`ewe_dev_screenshot`、`ewe_dev_artifact_read`）。
- **人类本机终端**：使用 `ewe dev [--instance ID] [--view ID] <命令> --json`。
- 动手查状态前先查 `capabilities`，核对 `platform`、`previewMode`、`granted` 与 `unsupported`。多实例或多页面时必须显式传入 `instanceId` / `viewId`，不得猜测目标。

## 3. 运行中页面核验（默认工作台 `--dev-defaults` / 桌面与 Web 宿主）

1. **前置确认**：
   - 先用 `instances` 和 `inspect` 核对目标宿主与加载来源（非 Release 构建在仓库根目录默认以 `--dev-defaults` 启动桌面与 Web，确认 `mode=defaults`、`mod.source=defaults` 且 `mod.path` 指向目标工作树，数据/状态隔离在 `target/ewe-dev/`；Release 或 `--no-dev-defaults` 用户模式确认实际 `mod.path` 与已获准槽位）。不擅自重编译或替换用户正在运行的宿主进程。
   - 桌面宿主开启 DevTools 且未传 `--web-addr` 时不会常驻 Web 服务，无头预览/截图/验收由宿主按需拉起独立 `_dev-preview` 子进程并在空闲时自动回收。
   - 若接口或页面提示 Web 运行时未就绪（`runtime_not_ready` / `503`），先确认宿主自带或 XDG 缓存的 `nsh-web` 运行时状态，不要死等页面挂载。
2. **结构与诊断核对**：
   - 用 `layout tree` 核对 `authored`（声明）、`effective`（交互后）与 `rendered`（页面回执）三层布局，用 `diagnostics` 与 `events` 确认无编译/挂载/运行错误。
3. **无头 Chromium CDP 实渲染与交互验证**：
   - 拉起本机 `chromium` / `chrome`（`--headless=new --remote-debugging-port=<CDP_PORT>`）打开目标 Web 页面并直连 CDP WebSocket：
     1. 开启 `Page.enable`、`Runtime.enable` 与 `Target.setAutoAttach({ autoAttach: true, waitForDebuggerOnStart: false, flatten: true })`。
     2. Web 面板运行在 `sandbox="allow-scripts"` 的隔离 `iframe` 中，在已附加的子会话中按 `location.href` 匹配 `mod=<name>`。
     3. 确认目标可见可交互后触发点击/拖拽并按状态轮询结果，再用 `Page.captureScreenshot` 截屏并肉眼检查布局、裁切、溢出与亮/暗主题，同时确认 `Runtime.exceptionThrown` 与 `console.error` 为空。
   - 在实际页面重现用户操作：右栏默认隐藏需先展开；修改 Frame（`search` / `palette` / `settings`）需打开对应弹层。注意追加 `--mock` 时的示例数据不能证明真实 Worker/Agent 链路可用；验证真实 Agent 链路请使用默认接入 Sheepcote Bridge 的 `--dev-defaults`（不加 `--mock`）。

## 4. 隔离预览核验（独立扩展）

1. 打开预览后，先用 `preview status` 确认加载与挂载就绪，不要靠盲等固定时间。
2. 驱动并检查状态：
   - 用 `fixture apply` 注入固定夹具（如 `two-sessions`、`three-sessions`、`empty-sessions`、`theme-light`、`theme-dark`）；
   - 用 `ui tree` / `ui get` 检查可见节点与文本，用 `ui click|input|scroll|wait` 按状态等待（不硬写 sleep）；
   - 用 `verify`（`ewe_dev_verify_run`）执行固定场景验收；超时返回 `runId` 时改用 `verify status` 续查，不要重复触发。
3. 若获准 `capture` scope 且浏览器可用，执行 `screenshot` 并通过 `artifact read` 读取裁剪图，核对亮/暗主题显示与控件布局。

## 5. 汇报纪律与降级透明

- 核对清单：初始态、数据变化态、空态、亮/暗主题、`diagnostics` 无新增错误。
- 明确标注证据来源：`evidenceSource=browser`（独立无头 CDP 浏览器）或 `frame_dom` 降级。
- 凡未覆盖或受环境限制无法验证的项（如无可用 Chromium 导致无截图、仅 Web 预览未做 macOS/Windows 真机复核、`--mock` 示例数据未走真实 Worker），必须在结论中明确列为 `unverified` 并给出原因。
