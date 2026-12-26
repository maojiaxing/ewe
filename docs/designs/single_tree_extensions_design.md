# ewe 单一 VM 单渲染树与 NSH Extensions 架构改造设计文档

**状态**：Phase 0–5 全部代码实现与文档/技能更新已完成，并在 Linux 无头 QuickJS 与真机 Chromium（Playwright + CDP）下完成全量验证：
- **Phase 4B（默认入口切换与 §3.8 迁移）**：`ewe` / `ewe web` 默认走单一 VM 单渲染树入口，支持 `--dev-defaults` 与用户配置模式、`.installed-extensions.json` 指纹同步与冲突保留、`ExtensionApprovalStore` 持久化批准、`.ewe/extensions/` 独立信任（不继承旧 `.ewe/mods/` 授权）、启动前崩溃事务恢复与旧 `mods/` 只读保留；修复了 `ewe-devtools` 的 `runtime_digest` 重复哈希瓶颈与 `empty_state` / `ui wait` 回归。
- **Phase 5（旧多 VM 路径清理与文档对齐）**：已移除 `slot_windows.rs` / `slot_macos.rs` / `renderer.rs` / `bridge.rs` / `mod_registry.rs`、`web/mods.rs`、`mods/pool.rs`、`assets/web/mod-frame.html`、`defaults/mods/` 与 `--legacy-multi-vm` 开关；将 `assets/web/single-tree.html` 晋升为 `assets/web/index.html`，将 `defaults/frame/*/` 统一为 `extension.json` + `index.tsx`；已更新 `README.md`、`AGENTS.md`、`defaults/AGENTS.md` 与 4 份 Skill。
- **未验证项**：按用户指令跳过 Windows / macOS 实机验证（系统三键、`HTTOP` 缩放热区、原生 `WindowDrag`、Win32/AppKit 原生菜单与 IME、`_trusted-ui` 桌面弹窗实机渲染仍待在目标平台补齐）。Phase 0 的 Linux QuickJS 与 Chromium [验证记录](../../tests/single-tree-p0/README.md)已归档。

**基线**：改造前为 `nsh 0.10.1`，Phase 1A 升级至 `nsh 0.11.0`。下文区分发布源码可确认的接口与需要在目标平台验证的行为。

**本期目标**：
- 每个工作台视图只有一棵 NSH 业务树。Desktop 不再为面板创建子窗口，Web 不再分槽创建 iframe；顶栏可以通顶、拖窗和跨栏弹出菜单，但不得覆盖系统控件与审批 UI。
- 一份共享 SDK，14 个默认 Extension / Frame 使用组件导出；保留配置监听、桌面本机签包、双端热更新和失败恢复。
- 主树仅接纳内置或明确批准以完整业务权限运行的代码。审批与未验证草稿在主树之外；旧授权不自动升级。

**本期不做**：跨扩展 `@ewe-ext/*` 导入、依赖图与独立依赖热更；不删除 `ewe/ui` 的 7 个包装组件。公共 UI 继续放在 SDK，原生替换与跨扩展复用另案评估。

---

## 1. 背景与现状问题

当前 `ewe` 采用「宿主外壳 + 每 Mod 一个独立运行槽位」的多 VM 架构：
- **Desktop**：每个槽位在 `slot_windows.rs` / `slot_macos.rs` 中挂载独立 `AppView`（独立 QuickJS 引擎、独立 `HostChannel`、独立 Taffy 树）；Windows 侧每个槽位还是独立 Win32 `WS_CHILD HWND` 与 DXGI `SwapChain`。
- **Web**：每个槽位在 `assets/web/index.html` 中挂载独立 `<iframe sandbox="allow-scripts">`（`mod-frame.html`），各自加载 1 份 `nsh-platform-web` WASM 实例。

这带来了三类结构性限制：
1. **TitleBar 被迫收归宿主硬编码（Airspace 与 `iframe` 裁切）**：
   - Windows 上子 `WS_CHILD HWND` 无法参与主窗口 Direct2D 合成与 `chrome::nc_hit_test`，会遮盖 Win11 `— □ ×`、吞掉 `HTTOP` 缩放热区并导致子 Mod 的 `windowDrag` 失效（详见 `docs/designs/thread_subagent_workspace_design.md` §6.2）；
   - Web 上 40px 顶栏 `iframe` 会裁切向下展开的下拉菜单；
   - 因此当前被迫在 `renderer.rs` 与 `assets/web/index.html` 双端重复硬编码 40px 融合顶栏，所有 Mod 只能排在 `y >= 40` 下方。
2. **资源开销随面板数量线性放大**：
   - 桌面端挂 `N` 个面板即产生 `N` 个 QuickJS VM、`N` 条引擎线程、Windows 上 `N` 套 DXGI `SwapChain` 与 `2N` 个 `HWND`；
   - Web 端挂 `N` 个面板即产生 `N` 个 `iframe` 与 `N` 份独立 WASM 线性内存；
   - 桌面端已按批次计算增量事件，但仍须向每条活跃通道克隆、分发；Web 父页也需向多个槽位转发。
3. **跨端维护双倍壳层胶水**：
   - 布局树渲染、分屏拖拽、顶栏、级联菜单、池化保活（Windows `HWND_MESSAGE` 停放窗口 / macOS `removeFromSuperview` / Web `iframePool`）在 Rust 与 2500 行 `index.html` 中各自维护一套。

### 为什么选「NSH v0.11.0 单一 VM 单渲染树」而非修补 Windows 子槽位
保留多 `AppView` 意味着仍需解决跨窗口合成、命中测试、IME 和可访问性路由。将业务面板挂到一个顶层 Surface，可以消除由分槽窗口带来的边界；系统三键、缩放热区和原生弹层行为仍须实测。

`nsh-js 0.11.0/src/extensions.rs` 已实现同一 QuickJS VM 内的激活、热安装、卸载和旧版再激活。Web 需要单独的模块加载适配器。两端共享组件契约和状态语义，不假设 Web 提供同名安装 API。

---

## 2. 目标架构

```text
┌───────────────────────────────────────────────────────────────────────────┐
│                         Rust 宿主层（复用核心业务域）                        │
│  ewe-core   : Agent / Bot / Project / Task / Memory / HostRegistry /      │
│               CopyStore / LiveSnapshotStore                               │
│  ewe-shell  : ShellEngine / Layout / Theme / Watcher / ExtensionCatalog / │
│               LocalSigner / TopChromeViewModel（纯状态计算）               │
│  ewe-devtools: 独立草稿预览（/__dev/preview.html + CDP）/ 配对与审批状态    │
└───────────────────────────────────┬───────────────────────────────────────┘
                                    │ 每个工作台视图一条业务通道
            ┌───────────────────────┴───────────────────────┐
            ▼ Desktop（macOS + Windows）                     ▼ Web（Browser）
  主进程：run_app(AppSource::Bundle(app))             薄顶层 `index.html`（同源，持有 WS /
  1 个顶层 NSH Surface（TitleBarStyle::Hidden）       `shell_nonce` / `#trusted-approval-bar`）
  1 个 QuickJS VM + 1 条 HostChannel                  └─ 唯一 1 个全屏 `<iframe sandbox="allow-scripts">`
  └─ NSH 原生 `Extensions.activate / install /           运行单 WASM `app`（零分槽 iframe）
     uninstall`（验签 .nshpkg + 激活失败尝试恢复）          └─ `WebExtensionLoader`（父页代拉 + Blob import）
  按需子进程：`ewe _trusted-ui`（AppSource::Rust）
  └─ 独立进程承载审批确认窗 & D1 预览审阅窗（stdin/stdout 私有管道）
            │                                               │
            └───────────────────────┬───────────────────────┘
                                    ▼
             【同一棵 NSH 视图树（零 Airspace / 零 iframe 裁切，两段通顶）】
             ├─ Side（<Navigator />，展示时通顶渲染左侧 40px <TitleBarRegion inset="left" />）
             ├─ Workspace（通顶渲染右侧 40px <TitleBarRegion inset={sidebarHidden ? "both" : "right"} />）
             │  ├─ <WorkspacePrimary /> (conversation / review / tasks / devtools)
             │  └─ <Details /> / <WorkspaceSide /> (PanelSlot)
             └─ <FrameOverlay />  (palette / search / settings / devtools / panel-launcher)
```

---

## 3. 核心改造细节

### 3.1 升级 NSH 依赖至 `v0.11.0`
- Phase 0 先在隔离样例验证；Linux 无头引擎与 Web 通过后更新根目录和 `crates/ewe-platform/Cargo.toml`、锁文件及 WASM/JS 配套产物。升级本身不改变默认入口、用户目录或现有鉴权。
- `nsh-platform-web 0.11.0/web/browser/runtime.js` 静态导入了新增的 `rewrite.js`。同步更新 `web/runtime_builder.rs` 和 `ewe-devtools/src/preview_worker.rs` 的资源清单、`web/mod.rs` 的嵌入与路由、`tests/handoff_e2e.rs` 的夹具。磁盘、内嵌、独立预览都要验证版本一致且无资源缺失，不复用旧版残缺缓存。
- 回归 `Select` / `Combobox` / `List` 的弹层宽度、焦点和键盘导航，按实际差异调整，不批量改样式。

### 3.2 跨端单树主应用：`defaults/app/`
新建唯一主应用入口 `defaults/app/index.tsx`。共享 TSX 只处理布局与交互，Desktop / Web 分别注入加载适配器，避免 Web 静态导入 `nsh/extensions`。Rust 的 `ShellEngine` 仍是布局、命令和断点状态的唯一权威；视口和 insets 按视图计算，不能由一个 Web 客户端覆盖其他视图。
1. **唯一 `mount()`**：全应用仅在 `app` 调一次 `mount()`，订阅宿主推送的 `LayoutDocument`、`Theme`、`Settings`、`Keys`、`TopChromeViewModel` 与业务状态。
2. **完整布局渲染、槽位打标与交互态**：
   - 将 `row` / `column` / `stack` / `block` / `panel_slot` 直接映射为 NSH 视图树，补齐原 `renderer.rs` 承载的全部布局态：
     - `panel_slot` 渲染宽窄态 Tab Bar（与顶栏合并阈值联动）及 `<960px` 窄屏覆盖抽屉（`sideOverlay`）；
     - 维护 `focused_pane_id` 分屏焦点态与相邻节点 `resizable !== false` 的拖拽分隔条（拖拽结束/节流调用 `layout.resize`）；
     - `stack` 子页首次显示时挂载，此后隐藏保活。隐藏时移出焦点、命令和命中测试范围，关闭所属弹层并暂停高频任务；切 Tab、折叠或变更宽窄态不改变实例标识；
     - 渲染 `doc.floating` 悬浮层与跨布局 `frame` 模态框（`palette`、`search`、`settings`、`devtools`、`panel-launcher`，经 NSH `<overlay>` 挂载，保留原有模态尺寸如 `settings: 900×640` / `devtools: 960×660` 及遮罩点击关闭）；
   - 槽位容器使用 `testID={"ewe-slot:" + blockId}`（Web 映射为 `data-testid="ewe-slot:<blockId>"`），供 DevTools 定位。
3. **注册与降级**：
   - 主应用按 `extKey` 维护响应式注册表，接收宿主已筛选的扩展列表；各扩展独立激活，失败不阻塞其他槽位。
   - 首次加载无可用版本时展示 Loading / Missing / Error。编译或导入失败保留仍受信任的旧版，撤销信任时不得回退到该版本。
   - 每个槽位用 `<ErrorBoundary>` 捕获渲染错误，显示重试入口并上报 `runtime_error`。渲染失败不等于激活失败；边界不能隔离无限循环、进程崩溃或任意异步异常。
4. **宿主级能力接管（原 `renderer.rs` 职责）**：
   - **初始化与热装卸**：先建立事件订阅、同步初始快照和主题，将冻结的 SDK 导出表挂到 `globalThis[Symbol.for("ewe.sdk.v1")]`，再激活扩展。按 §3.6 串行处理同一 ID 的变更。重连后以宿主最新清单及修订号重新核对，不仅依赖增量通知；
   - **全局快捷键与 `Escape` 优先级**：订阅 `v1.keys.changed` 动态绑定 `keys.json` 全局快捷键；处理 `Escape`（优先关闭 `frame` 浮层，其次退出 `workspace-side` 铺满态，并避开输入框聚焦冲突）；
   - **窗口状态与视口**：使用 `nsh/desktop` 的 `Menu.setApplicationMenu`、窗口标题和 `titleBar()` 等接口，节流回传视口与两侧 insets。以现有 `renderer.rs` 的菜单角色、原生外观、关闭最后窗口及 macOS 重开行为为验收基线；`QuitMode::LastWindowClosed`、`on_reopen` 是现有 Rust 调用，不能直接当作 JS API。Phase 0 验证等价实现，缺口未解决不切默认入口。
5. **分发、缓存与开发态刷新（不可被用户配置覆盖）**：
   - `defaults/app/` 是固定壳层，`seed_config_from_defaults` 和扩展同步都不得复制它到用户配置目录；发布版不从用户目录寻找主入口。
   - Release 从随版本发布的固定源码构建主 Bundle，缓存键包含源码、目标平台、SDK 指纹及 NSH 版本。Desktop 使用 `AppSource::Bundle`，Web 由父页获取 `/api/app.js`。主应用纳入双端编译测试；坏缓存可重建，启动失败由树外宿主报告。
   - `--dev-defaults` 下监听 `defaults/app/` 源码变更：Web 端推送 `v1.app.reload` 触发 `app-frame.html` 重载；Desktop 端若 `nsh 0.11.0` 不支持进程内重载主 Bundle，则记录提示由开发者重启进程（业务扩展仍保持零重启热更）。

### 3.3 Reactivity 风格 Extension 契约与共享 SDK
默认 9 个面板和 5 个 Frame 从独立 `mount()` 迁移为 ES 模块。业务作者导出组件，使用组合式 API；装卸协议由构建入口统一适配。配置迁移见 §3.8。

```tsx
// defaults/extensions/navigator/index.tsx（普通面板扩展）
import { Button, Icon, TitleBarRegion, View } from "ewe/ui";
import { call, onHostEvent, useInterval } from "ewe";

export default function Navigator() {
  // 组件卸载时由 NSH owner 清理
  onHostEvent("v1.projects.changed", (list) => { /* ... */ });
  useInterval(() => { /* ... */ }, 30_000);

  return (
    <View class="flex-1 flex-col bg-sidebar">
      <TitleBarRegion inset="left">
        <Button
          variant="ghost"
          onPress={() => call("v1.command.run", { name: "layout.toggle", args: { id: "navigator" } })}
        >
          <Icon name="sidebar" size={16} />
        </Button>
      </TitleBarRegion>
      {/* 使用 ewe/ui 的 Popover，跨栏显示菜单 */}
    </View>
  );
}
```

```tsx
// 可选：扩展级初始化，不依赖某个面板实例
export function setup() {
  onHostEvent("v1.projects.changed", () => { /* ... */ });
}
```

SDK 与编译链路调整（`crates/ewe-shell/sdk/` 与现有 `crates/ewe-shell/src/mods/{sdk,builder}.rs`）：
- **Reactivity 组合式 API（全部直接从 `"ewe"` 导入）**：
  - `call(method, data)` 调用业务 RPC，不提供审批、配对或信任决策接口。异步回调可直接调用；面板相关操作先在组件内取得绑定实例的客户端。
  - `usePanelProps()` 返回响应式布局 props 与 `blockId`；`useStorage()` 返回绑定当前副本的客户端。二者只能在面板上下文中取得，不能从全局 `host.params` 推断实例；身份与持久化规则见 §3.8。
  - `onHostEvent`、`useInterval`、`useTimeout`、`onCleanup` 在组件同步执行期复用 NSH owner 和 `cleanup(fn)`，不另建面板作用域栈。原生已托管的订阅不重复注册清理。事件回调中需要重置的定时器（如草稿防抖）在组件内预先绑定取消和清理逻辑。
  - `setup()` 同步执行时由每代独立的 `ExtensionScope` 收集清理器；逆序执行、幂等且单个异常不阻断其他释放。禁止模块顶层订阅、计时或发起业务写入，避免导入失败留下副作用。
  - `agent` / `workspace` / `theme` 是应用级单例，订阅归主应用而非第一个消费面板。
- **编译期虚拟入口桥接（无感对接 NSH 0.11.0 `activate -> dispose`）**：
  - `builder.rs` 使用已校验的 `entry` 和 `extKey` 生成虚拟入口（以下以 `navigator` 为例），不要求作者手写 `activate` 或 `dispose`：
    ```ts
    import * as ext from "./index.tsx";
    import { __createExtension } from "ewe";
    export default __createExtension("navigator", ext);
    ```
  - `__createExtension` 返回激活函数。每次激活新建作用域，校验默认组件、执行可选 `setup()`，成功后才发布注册项。中途抛错先释放再向加载器抛出。返回的清理函数只撤下本代注册项，卸载所属组件并释放扩展级资源。
- **双模式 SDK 构建（`SdkMode::Runtime` + `SdkMode::Shim`）**：
  - 主应用和隔离预览各自包含一份 `SdkMode::Runtime`。Extension / Frame / 草稿使用 `BundleOptions::extension = Some(manifest.id)`、`split = false` 和 `SdkMode::Shim`；Shim 仅转发到当前 Realm 的 SDK，不创建 store 或注册监听。
  - 编译缓存区分 App / Extension、目标平台、源码与清单、SDK 指纹和 NSH 版本。旧独立应用的产物不能作为新扩展命中缓存。
  - 在 `sdk.rs` 补充单测校验 `Runtime` 与 `Shim` 导出符号表一一对应；`dev-preview.html` 的 Preview Harness 启动前同样挂载夹具版 `Symbol.for("ewe.sdk.v1")`，直接复用同一份 `Shim` 扩展包。
- **单树权限契约**：同一 VM 内不承诺按扩展隔离。新清单不再用 `capabilities.host` 表达细粒度授权；进入主树即有完整业务权限。旧运行路径的白名单与脱敏仍保留到退役，不能在 Phase 1 全局删除。宿主的业务校验、NSH 原生能力策略、DevTools 配对及审批授权独立保留，详见 §3.7。
- **跨端顶栏原语 `<TitleBarRegion inset?: "both" | "left" | "right" | "none">`**：
  - 按 `inset`（默认 `"both"`）响应式读取 `TopChromeViewModel` 的 `chromeInsetLeft` / `chromeInsetRight`（macOS 左侧红绿灯、Windows 右侧三键、Web 两侧均为 `0`），补齐对应内边距。
  - Desktop 空白区域附加 `desktop={{ windowDrag: true }}`；交互控件必须单独验证命中行为。Web 退化为普通容器。
- **统一主题：主应用调用 `setTheme`**：
  - `nsh-engine 0.11.0` 的 `set_tokens` 属于 `EngineControl`，不是 `HostChannel` 方法。两端统一从 `nsh` 导入 `setTheme`，无需额外的 WASM FFI。接口见 `nsh-js/src/env.rs` 和 `nsh-platform-web/web/browser/environment.js`。
  - Rust 继续用 `theme.rs` 解析已生效的 ewe 色表；在 `sdk/theme.ts` 集中映射 NSH 语义名，保留原 `theme()` 暴露的 ewe 语义色和 ANSI 色。两套命名分开，避免 `accent`、`muted` 同名异义。映射如下：
    - `background` / `foreground` → `background` / `foreground`
    - `surface` / `foreground` → `card` / `card-foreground`
    - `popover` / `foreground` → `popover` / `popover-foreground`
    - `accent` / `accent_foreground` → `primary` / `primary-foreground`
    - `raised` / `foreground` → `secondary` / `secondary-foreground`
    - `hover` / `muted` → `muted` / `muted-foreground`；`hover` / `foreground` → `accent` / `accent-foreground`
    - `blocked` → `destructive`；`border` / `input` / `accent` → `border` / `input` / `ring`
    - `chrome` / `foreground` / `border` → `sidebar` / `sidebar-foreground` / `sidebar-border`
  - 首帧挂载前及收到 `v1.theme.changed` 时，用已解析的当前色表生成 `vars`，调用 `setTheme({ cssVars: { light: vars, dark: vars } })`；随外观切换重新解析。成功后再发布同版 SDK 颜色和元信息，失败保留上一版并报告，不让原生控件和包装组件分裂。
  - 保留 `ewe/ui` 的按钮变体、`label`、`View.tone`、弹层回调和选择器行为。主题切换不能替代这些组件契约；新增 `TitleBarRegion`，不在本期批量改写业务 UI。
- **存量旧 `mount()` 扩展处理策略**：
  - 不在主单树引入旧 `mount()` 兼容垫片（避免二次 `mount()` 冲突）；打包期若检测到顶层调用 `mount(...)`，直接拦截并输出清晰提示（移除 `mount(...)`，改为 `export default` 组件），不阻塞其余面板启动。

### 3.4 ewe Extension 规范（开发者与 AI Agent 统一基线）
以下 5 条规范作为 `defaults/AGENTS.md` 与技能文档（`mod-authoring`、`ui-spec`）的权威约束：
1. **目录与清单（`extension.json`）**：
   - 目录结构为 `<root>/<name>/extension.json` + 入口文件（默认 `index.tsx` / `index.ts`）；
   - 必填 `id`、`name`、`version`；可选 `entry`、`panel: { title, icon, shortcut, expandable }`。`id` 沿用现有签名作用域（§3.6）；清单中的历史 `build` 不决定安装序号。首版不接受 `dependencies` 或 `capabilities.host`，遇到时给出迁移提示，不静默忽略。
   - 首版一个扩展对应一个默认组件，可在多个槽位实例化。`panel` 用于注册右栏面板；无此字段仍可作为普通 block 或 Frame。`workspace.rs::scan_panel_catalog` 和加载器使用同一份已选清单，保留标题、图标、快捷键、铺满能力和已有布局引用。
   - 同名优先级：已批准的用户扩展 > 已批准的项目扩展 > 内置默认。仅目录存在不代表已批准；默认分发副本不算用户覆盖。`frame/` 为保留命名空间。
2. **入口与自动生命周期**：
   - 导出 `export default function MyPanel()`，可选同步 `setup()`。不调用 `mount()`，不在模块顶层启动副作用。
   - 使用 `ewe` 的业务调用与生命周期 API，不裸调 `host`。作者规范不能代替宿主授权。
3. **UI 与主题**：优先复用 `ewe/ui`，未封装组件可用 `nsh` / `nsh/base`；使用主题语义色。草稿仍受独立导入白名单约束。
4. **多实例状态与复用**：使用 `usePanelProps()` 和 `useStorage()`，面板私有状态不写到模块全局；公共组件通过 `ewe/ui` 复用，不直接导入其他扩展。
5. **信任与安全边界**：
   - 严禁包含原生 Rust 代码（`Cargo.toml` / `ext/`）或外部未声明网络资源；
   - 未验证扩展草稿必须经断网隔离预览（`/__dev/preview.html`）与用户显式审批后方可进入主单树。

### 3.5 Side + Workspace 两段通顶顶栏（仿 Claude Desktop）
单渲染树不再受 `y >= 40` 限制，无需在 `defaults/layouts/main.json` 外层横切独立 `titlebar` 槽位，也不必新增独立的 `defaults/mods/titlebar/`：
- **保持 `defaults/layouts/main.json` 顶层 `row(navigator, workspace)` 不变**：左侧 `chrome` 背景与右侧 `background` 背景各自通顶到 `y = 0`，分屏分隔线一通到底，彻底消除传统横跨顶栏与下方分栏的 `sidebar_width` 像素对齐问题。
- **按侧栏显隐状态自然分担顶栏**：
  - **Side（`navigator` 展示时）**：`navigator` 顶部渲染 40px `<TitleBarRegion inset="left">`，自动避让 macOS 红绿灯并放置折叠侧栏按钮与导航头部控件；
  - **Workspace（`workspace` 容器顶部）**：由 `defaults/app/` 在 `workspace` 顶部统一渲染 40px 顶栏（覆盖 `workspace-primary` + `details` / `workspace-side`，避免 4 个子页面重复实现且天然兼容 `merge_side_tabs_in_header`）：
    - 侧栏展示时使用 `<TitleBarRegion inset="right">`（左侧紧贴分栏线，仅 Windows 右侧避让系统三键）；
    - 侧栏隐藏时自动切换为 `<TitleBarRegion inset="both">`，左侧让出 macOS 红绿灯并露出「展开侧栏」按钮（附带 `nav_dot` 后台状态圆点），右侧继续避让 Windows 三键；
  - 两侧空白区域支持拖窗，按钮、输入框和分隔条不可误触拖窗。顶边缩放、最大化按钮和 Win11 Snap Layouts 由系统命中测试处理；若 `navigator` 缺失或加载失败，固定壳层保留侧栏恢复入口和系统避让区。
- **精简 `crates/ewe-shell/src/chrome.rs`**：保留 `TopChromeViewModel` 作为纯状态计算器（三段视口断点裁决、`merge_side_tabs_in_header`、`nav_dot`、`sidebar_hidden` 与 `chrome_inset_{left,right}`），不再由平台层强行绘制，也不再强依赖 `sidebar_width` 做跨栏像素对齐。

### 3.6 配置目录监听、自动签包与双端热更新

#### 1) 扩展 ID 与 `.nshpkg` 签包（现有 `crates/ewe-shell/src/mods/`）
- **标识与证书**：`extKey` 是布局引用（如 `frame/settings`），`ext_id` 是 `manifest.id`（如 `frame.ewe.settings`）。首版沿用 `mod.local.*` / `frame.ewe.*`，新模板也使用 `mod.local.<name>`。现有 `release.cert` 不覆盖 `ext.local.*`，不因目录更名而重签或扩大作用域。若将来启用新前缀，单独设计证书迁移。校验 ID 合法性及证书范围；重复 ID、大小写别名或同优先级冲突应明确报错，不按扫描顺序选中。
- **附加 Extension 头（`builder.rs`）**：`build_extension_dir` 打包时为 `nsh_package::Contents` 附加：
  ```rust
  contents = contents.extension(nsh_package::Extension::new(
      "dev.ewe.desktop",
      nsh_package::ApiVersion::new(1, 0),
  ));
  ```
- **构建号与缓存**：按 `ext_id` 持久化 `u64` 高水位，按安装根加锁，为新构建预留大于已分配和已安装版本的序号；失败不复用，重启或时钟回拨不降级。未变更的已确认产物不重复签包。仅回收 ewe 自有缓存，不删除 NSH 管理的当前包、试运行包或仍被引用的资源。
- **监听与发布**：复用 `notify` 防抖；对同一 ID 串行编译、暂存和等待安装结果，期间的新变更合并到下一轮。只从已授权的同一源码快照构建，发布前复核来源、摘要和修订号。项目切换、撤销、目录删除或同名覆盖变化均先重算有效目录，再决定替换、回落到有效默认版或卸载。旧任务的迟到结果不能复活已撤销的版本。

#### 2) Desktop 端启用 NSH 运行时扩展（`crates/ewe-platform/src/desktop/`）
- 桌面主进程以 `run_app(AppSource::Bundle(app_bundle), options)` 启动。由 `AppOptions.host` 向主应用注入唯一业务 `HostChannel`。窗口使用隐藏标题栏和系统控件，避免重新引入分槽 `AppView`。
- **统一更新目录**：令 `support = EwePaths.data_dir`，`app_id = "dev.ewe.desktop"`。启动扫描使用 `updates::extensions_to_run(&mut bundle, None, Some(&support), &profile)`，其内部调用 `updates::updates_dir(&support, app_id)`；两端桌面显式设置 `AppOptions.data_dir = Some(support.join(app_id))`，运行时引擎再追加 `updates/`。Catalog 使用同一个 `updates_dir` 计算结果，原子写入 `extensions/<ext_id>/next.nshpkg`。这与 CopyStore 根目录无关。
- 例如 `--dev-defaults` 下，冷启动和热安装都读写 `target/ewe-dev/data/dev.ewe.desktop/updates/`。若将同一个裸 `data_dir` 同时传给扫描器和运行时，会相差一层应用 ID。依据为 `nsh-engine 0.11.0/src/{updates,lib}.rs` 和两端平台 `src/app.rs`。
- 仅运行本地扩展的宿主**不需要配置 `github` 或 `url`**（`Config::validate` 显式允许 `extensions.is_some()` 时两者皆空）。
- 主 `app` 的 `Bundle` 构造时注入：
  - `bundle.app_id = Some("dev.ewe.desktop".into())`
  - `bundle.updater_config`（由本机 `LocalSigner::root_pub` 动态生成）：
    ```json
    {
      "id": "dev.ewe.desktop",
      "version": "0.1.0",
      "extensions": {
        "api": "1.0",
        "roots": ["<LocalSigner.root_pub base64>"]
      }
    }
    ```
  - **冷启动**：先根据当前信任与来源清单核对磁盘包，隔离来源失效或无法对应已批准版本的残留包，再以注册 UI 集后的平台 `host_profile()` 调用上述扫描器。由 NSH 验签并选择版本，不把 `with_extensions` 当作验签。SDK 就绪后仅调用一次 `await Extensions.activate(api)`，逐项检查结果，再处理排队中的热更新。
- **热更新**：
  1. 宿主暂存候选包，推送 `v1.extension.hot_install { id, rev }`。应用调用 `await Extensions.install(id)`，同时处理 Promise 拒绝和返回 `{ ok: false }`。
  2. NSH 先验签、导入候选模块并检查默认导出，失败不销毁旧版。通过后才清理旧版、激活新版。若激活抛错，NSH 尝试重新激活旧模块；旧版也失败则降级，不承诺恢复任意内存状态或业务写入。
  3. `Event::Restored` 是引擎内部事件，不假设业务 JS 可订阅。根据实际重新注册的版本和槽位挂载回执报告恢复；激活成功、首次渲染成功、磁盘 Trial 确认是不同状态。冷启动失败需单独验证下次启动的选版。
  4. 撤下时推送 `v1.extension.hot_uninstall { id, rev }` 并调用 `Extensions.uninstall(id)`。卸载失败时标记不可用并阻止下次自动载入，不能把目录删除等同于运行中代码已停止。

#### 3) Web 端同构单树（`assets/web/` & `crates/ewe-platform/src/web/`）
- **顶层 `assets/web/index.html`**：保留一条 WebSocket、鉴权、`shell_nonce` 和受信任审批层。只创建一个全屏业务 `<iframe sandbox="allow-scripts" src="app-frame.html">`，不加 `allow-same-origin`。NSH 内部 Realm 和独立草稿预览不计入业务槽位数量。
- **`app-frame.html`**：初始化一个 WASM 实例。沿用沙箱页的独立 CSP，允许必要的 `/nsh/` 静态资源及本地 Blob 模块，不放松顶层策略。父页校验消息来源、当前加载代次与消息类型；业务消息只转发业务 RPC，不能代理审批请求。
- **模块加载**：同源父页代取 `/api/app.js`、`/api/extensions` 及有效版本的源码和可选 source map，通过已绑定通道传给沙箱，不向其传递鉴权信息。`app` 注册 Runtime 后，按稳定的 ID 顺序加载扩展。不由业务 Realm 直接访问宿主 API 地址。
- **不透明源适配**：`nsh-platform-web 0.11.0/web/browser/runtime.js` 在无法访问隐藏子帧时改用当前页面的 Realm。此时未预链接模块走 `rewrite.js` 的 `createModuleRewriter`，而不是动态注入 import map。把 `import(blobUrl)` 写在经该运行时处理的 Web 入口中，验证最终打包结果能解析 `nsh`、`nsh:rt` 和 `nsh/base`；不能假定外层 HTML 的裸导入也能工作。保留 `sourceURL` 与可选内联映射，在 `finally` 释放自建 Blob URL。失败则暂停切换，不以取消沙箱作为后备方案。
- **热更新**：`v1.extension.reloaded { id, rev }` 触发父页代拉；校验返回版本仍是目标版本后，先导入并检查默认导出，再清理旧版并调用 `default(api)`。保持旧模块引用供激活失败时重新调用，恢复失败则显示错误卡。收到 `v1.extension.removed { id, rev }` 注销对应实例，丢弃更早版本的在途响应。整页重载后以宿主清单为准，不把内存回滚当作持久化恢复。

### 3.7 安全边界与 `ewe-devtools` 调整
同一业务 VM 共享状态和权限，不能靠扩展自报的标识建立隔离。需要把以下检查放在业务树之外：

1. **执行前授权**：
   - 内置发布内容按随版本分发的基线识别；`--dev-defaults` 只在开发者信任的工作树内热更。其他用户目录、项目目录与启用草稿必须明确告知“可读取全部业务状态并调用业务 API”，由用户批准。原先仅允许读取会话数和主题的草稿不能自动继承新权限。
   - 授权绑定规范来源、内容摘要和权限模型版本。沿用 `ProjectTrustStore` 的项目摘要检查及 DevTools 启用事务；用户自定义扩展同样需要审批记录。代码或清单变化需重新批准，受信开发模式不扩展到其他来源。目录出现、缓存命中、本机自签均不是用户同意。
   - 撤销时宿主立即停止分发该来源。由于同 VM 无法证明已清除全部副作用，真正撤权需断开旧业务通道，用剩余有效清单重建 VM（桌面必要时重启，Web 重载业务 iframe）。普通开发热更与撤权不是同一操作。
   - `__extKey` 等字段只能辅助诊断与路由。宿主只接受当前视图已登记的实例，不按调用者提供的任意路径打开文件。配对、项目信任、启用决策不得进入普通业务 RPC；DevTools 自身的访问范围与预览夹具限制不随清单变更放宽。
2. **宿主不可绕过保护层（Desktop 独立受信任子进程 `ewe _trusted-ui`）**：
   - Windows `TitleBarControls::System`（或顶层系统三键）与 macOS `NSThemeFrame` 红绿灯继续由平台顶层保护，防止故障扩展锁死关闭按钮；
   - `TrustedApprovalSnapshot` 不进入业务 QuickJS VM。桌面复用 `ewe _dev-preview` 的按需子进程模式，新增隐藏子命令 **`ewe _trusted-ui`**：
     - **运行形态**：子进程独立调用 `run_app(AppSource::Rust(trusted_root), ...)`，提取并复用原 `renderer.rs` 中已实现的 `render_trusted_approval_bar`（配对确认、项目信任、扩展启用审批、活跃 Agent 授权提示）以及 D1 桌面预览审阅弹窗 `preview_window`（内嵌 `web_view` 仅加载本机合法 loopback `/__dev/preview.html?ticket=...`），用户决策只由受信任的 Rust 控件发出，预览内容不参与决策；
     - **窗口表现与防孤儿机制**：审批窗置顶显示（always-on-top）避免被主窗遮挡；macOS 下子进程采用 `Accessory` 激活策略，避免 Dock 出现第二个 `ewe` 图标与菜单栏跳动；子进程持续监听 `stdin` EOF，父进程异常退出时立即自毁不留孤儿进程；
     - **进程级隔离与私有通道**：父进程通过 `std::env::current_exe()` 拉起子进程，仅用 stdin/stdout JSON Lines 传递审批快照、审阅窗状态与决策。父进程按请求 ID、候选摘要和有效期复核，一次性消费决策；子进程异常退出、陈旧回复或超时均不批准。
     - **按需回收**：无待审批项、活跃授权提示或审阅窗时不启动，全部关闭后退出。没有终端的桌面启动方式也必须能完成审批。
   - Web 端采用「薄顶层同源 `index.html` + 唯一 1 个全屏 `<iframe sandbox="allow-scripts">`（不透明源）承载单 WASM `app`」：审批层 `#trusted-approval-bar` 与 `shell_nonce`（配合 `/__dev/shell/*` 的 `x-ewe-shell-nonce` + `Sec-Fetch-Site: same-origin` 校验）仅驻留在顶层 `index.html` 且置于全屏 `iframe` 之上；业务扩展与 `app` 运行在不透明源沙箱内，浏览器内核级禁止访问 `window.parent.document`、无法窃取 `shell_nonce` 或遮挡审批条，与 Desktop 端 `ewe _trusted-ui` 形成对称的强隔离边界。
3. **草稿强隔离预览、`dev.ui.*` 与 `Observations` 迁移（`ewe-devtools`）**：
   - **草稿契约与 Preview Harness 对齐**：
     - 同步修改 `ewe-shell/src/draft.rs`、`bundle_draft`、`ewe-devtools/src/{drafts,drafts/files,activation,preview}.rs`：严格校验 `extension.json` 和 `index.tsx` 文件清单、大小、静态导入、候选摘要与基线。允许默认组件导出，不因改用 Shim 自动放宽草稿导入白名单。
     - 独立 `/__dev/preview.html` 先安装夹具版 Runtime，再加载同一份 Shim 扩展包并挂载面板。仅提供夹具能力，保持断网、无生产通道；覆盖无头 CDP、Web 人工审阅和桌面 D1。替换原 Web 预览对 `mod-frame.html` 的依赖后才能删旧文件。
     - 启用事务把原权限对比改成来源、内容摘要和权限模型版本复核。保留配置锁、新增式发布、挂载确认、失败回退和中断恢复。发布中候选不可被监听器抢先执行；只有事务指定的验证视图收到候选，正式确认后才向其他视图发布。
   - **Web 端 `dev.ui.{tree,query,interact}`**：迁移 `buildUiTree / findByTestId / interact`，先按 `blockId` 定位可见槽位，再执行遮挡检测和交互。挂到树根的弹层须记录所属槽位；归属不明时不退化为全页面搜索。
   - **观测**：通过 `v1.devtools.slot.report` 分别记录加载、激活、可见、挂载、恢复与错误。以 `(viewId, blockId, loadId, revision)` 关联 `Observations`，拒绝过时代次。只有目标槽位实际挂载才确认成功；应用报告不能代替用户审批。

### 3.8 存量配置、实例与数据兼容

#### 配置迁移（切换默认入口时生效）

| 对象 | 迁移规则 |
|---|---|
| 内置内容 | `defaults/mods/` → `defaults/extensions/`，`defaults/frame/` 保留；两者使用 `extension.json`。`defaults/app/` 不参与用户同步。`--dev-defaults` 不迁移、不写回源码。 |
| 用户目录 | 先按原格式恢复未完成的 `activation.json` 事务，再由 `src/bootstrap.rs` 初始化 `$XDG_CONFIG_HOME/ewe/extensions/`（默认 `~/.config/ewe/extensions/`） 和独立的 `installed.json`。只同步内置基线；沿用指纹区分官方与修改版，旧 `~/.config/ewe/mods/`、用户自改、`*-edited` 和旧清单只读保留。禁止覆盖新目录已有的非官方内容。 |
| 自定义与项目代码 | 报告旧目录、冲突和迁移说明，不自动执行或改写旧 `mount()`。用户改为默认组件导出、迁入新目录并批准后才能加载。保留 `.ewe/mods/`，项目只从新 `.ewe/extensions/` 发现候选，不自动修改项目或沿用旧代码授权。 |
| 布局与协议 | block、floating、panel_slot 各 profile 内的引用均支持旧 `mod` 别名，新写入用 `extension`，双字段冲突报错。不重写现有用户布局，保留原布局名、block ID、面板 ID 与交互状态。DevTools 对外字段如 `mod.path` 保持兼容，实际路径随来源更新。 |

迁移须可重复执行。发布前用一份包含自改文件、同名目录、未完成事务和历史草稿的临时配置，验证启动两次不重复备份、不丢内容，旧版本仍可读取原目录。恢复失败时停止迁移并报告，不强行清理。

#### 实例身份不等于持久化键

- `extKey` 沿用布局中的旧 Mod 名，不能改用签包 ID。`copyKey` 沿用原 `instanceId`：普通和悬浮区块为其 ID，Frame 为 `frame:<screen>`。宿主按视图、`extKey`、`copyKey` 和挂载代次分配运行期 `CopyId`，用于快照和 `v1.command.next`。隐藏时 `set_shown(false)`，卸载时清理队列与订阅，旧异步结果不能写入新实例。
- 持久化必须按平台保留原 `CopyStorage::open` 的三个实参。`copy_store_path` 自身还会追加一次 `mods-data`。以下路径以 `EwePaths.data_dir` 为根，名称和哈希均复用 `ewe-core/src/copy_store.rs`，不在 JS 重算：

| 平台与原调用方 | 根参数 / 扩展名 / 哈希输入 | 原磁盘位置 |
|---|---|---|
| Desktop：`slot_macos.rs`、`slot_windows.rs` → `mods/pool.rs` | `paths.mods_data_dir()` / `extKey` / 原布局 props（不含运行时注入字段） | `mods-data/mods-data/<safeKey>/store-<hash>.json`；空对象或 null 为 `store.json` |
| Web：`index.html` → `gateway.rs::get_or_open_copy_storage` | `paths.data_dir` / `extKey` / `{ "copyId": copyKey }` | `mods-data/<safeKey>/store-<hash>.json` |

Desktop 的双层目录是现有行为。本期不合并平台文件、不扁平化路径。相同持久化路径复用同一存储句柄，不混用运行期命令队列。切换到不同存储键或热卸载前，先把防抖中的草稿提交到旧句柄；失败要保留可恢复内容并提示。用 `pane-chat` 和同扩展多实例分别验证旧文件读写、props 切换和重启恢复。

---

## 4. 代码清理与变更清单

下表描述最终状态。删除项统一留到 Phase 5；此前旧入口及其 SDK、鉴权和默认源文件必须能一起运行。

| 类别 | 路径 | 变更说明 |
|---|---|---|
| **删除** | `crates/ewe-platform/src/desktop/slot_windows.rs` | 移除 Win32 `WS_CHILD HWND`、`ParkingWindow` 与子槽位容器 |
| **删除** | `crates/ewe-platform/src/desktop/slot_macos.rs` | 移除 AppKit 子 `NSView` 槽位容器 |
| **删除** | `crates/ewe-shell/src/mods/pool.rs` | 移除多 `AppView` VM 实例池 |
| **改造** | `assets/web/mod-frame.html` → `assets/web/app-frame.html`、`assets/web/dev-preview.html` | 多槽 `mod-frame.html` 收敛为唯一全屏沙箱 `app-frame.html`（配置独立 `blob:` CSP 与单树 `dev.ui.{tree,query,interact}` 子树查询）；`dev-preview.html` 补轻量 Preview Harness 支持 Reactivity 扩展草稿 |
| **删除** | `crates/ewe-platform/src/desktop/renderer.rs` | 移除原主窗口 Rust 布局渲染器、40px 硬编码顶栏与 `MenuBar`（审批 UI 与 D1 预览窗迁入 `trusted_ui.rs`） |
| **新增** | `crates/ewe-platform/src/desktop/trusted_ui.rs` | 实现按需子进程 `ewe _trusted-ui`（`AppSource::Rust`）：承载 `TrustedApprovalSnapshot` 审批窗、D1 `preview_window` 与父子 `stdin/stdout` JSON Lines 协议 |
| **改造** | `src/main.rs`、`crates/ewe-platform/src/desktop/mod.rs` | 主桌面入口切为 `run_app(AppSource::Bundle(app))`；新增内部隐藏子命令 `_trusted-ui` 与按需拉起/回收调度器 |
| **精简** | `crates/ewe-platform/src/desktop/bridge.rs` | 移除 `ActiveModChannels` 多通道路由，收敛为单一 `HostChannel` |
| **精简** | `assets/web/index.html` | 移除 DOM 布局引擎、分屏拖拽、级联菜单与 `iframePool`，仅留唯一 WS 代理、扩展源码代拉、全屏沙箱 `iframe` 容器与顶层 `shell_nonce` 安全审批层 |
| **新增** | `defaults/app/` | 双端共享布局、通顶顶栏、快捷键、槽位保活与错误边界；按目标选择加载适配器 |
| **保留并扩展** | `crates/ewe-shell/sdk/`、`crates/ewe-shell/src/mods/sdk.rs` | 保留 `ewe/ui`，新增 `TitleBarRegion`、主题映射、组合式 API 与 Runtime / Shim；同步生成声明 |
| **改造** | `crates/ewe-shell/src/mods/`、`crates/ewe-shell/src/{gateway,workspace,engine,layout,paths,watcher,chrome}.rs` | 新包管线、版本和监听、有效清单、布局别名、视图路由与旧存储兼容；内部重命名不与行为变更混做 |
| **迁移** | `src/bootstrap.rs`、`crates/ewe-core/src/{host,trust}.rs`、`crates/ewe-devtools/src/`、`crates/ewe-shell/src/draft.rs` | 启动同步、授权模型、草稿校验、预览、启用事务及旧记录恢复 |
| **升级与测试** | `Cargo.toml`、`Cargo.lock`、`crates/ewe-platform/{Cargo.toml,src/web/,tests/}`、`tests/` | NSH 版本、运行时资源、Web 宿主、交接、集成测试与浏览器夹具 |
| **迁移** | `defaults/mods/*` → `defaults/extensions/*`、`defaults/frame/*`、`defaults/layouts/main.json` | 9 个面板和 5 个 Frame 改为新清单与组件导出，保留 `main` 的 `row(navigator, workspace)` |

---

## 5. 分阶段实施路线与验收标准

**切换原则**：Phase 0–4A 的新入口仅供显式选择的开发/测试环境使用，不替换现有工作台。新旧路径各自运行，不在同一 VM 混挂两类入口。Phase 4B 验收通过后才能切换默认入口；旧代码在回退窗口结束后再删除。

### Phase 0：先验证不可替代的前提

用隔离目录、一个最小 App 和一个可故意失败的扩展做验证，不更名、不迁移真实配置。以下各项记录平台、版本、复现步骤和结果；源码存在不等于验证通过。

| 验证项 | 通过条件 |
|---|---|
| Desktop 运行与更新 | Windows、macOS 分别启动 `AppSource::Bundle`，验证唯一业务通道；冷启动 v1 → 热更 v2 → v3 激活抛错 → 恢复 v2 → 重启仍为 v2 → 卸载后重启不再加载。核对两条路径使用同一更新根，开发与正式目录隔离。 |
| 桌面窗口 | 系统三键、缩放边缘、拖窗、Snap Layouts、红绿灯与全屏避让、菜单、标题、外观、关闭与重开行为达到旧版基线。记录需要 Rust 承接的能力。 |
| Web 沙箱 | 真实 0.11.0 WASM、`rewrite.js` 和正式 CSP 下加载 App 与两个扩展，验证模块共享、Blob 热更、异常堆栈、恢复及重载；父页审批与沙箱保持隔离。 |
| 两端共享 API | 同一组件验证 `setTheme` 首帧、亮暗切换及无效主题回退；卸载再挂载后全局 store 仍更新，旧订阅和定时器不再执行。 |

缺平台记为未验证，延后至 Phase 4B 切换前补验。若更新目录、窗口行为、沙箱加载或生命周期任一不成立，先修订适配方案并重测，不开始批量迁移。

### Phase 1–5：按可独立回归的交付拆分

**Phase 1B 验证入口**（不启动用户工作台）：
- `cargo test -p ewe-shell --features nshpkg --lib`：新路径由 `mods::extensions` 选择已授权快照，`mods::builder::single_tree::SingleTreeBuilder` 生成 App、Shim 和候选签包。构建号写入安装根下的 `ewe-builds/`，编译缓存仅复用构建器持有的上一份产物。常规布局序列化继续输出 `mod`，新写入显式调用 `LayoutDocument::to_extension_json`。
- `cargo test -p ewe-platform --features desktop --test single_tree`：真实 QuickJS 加载两个本机签名扩展，验证初始快照、实例上下文、主题回退、失败清理和单扩展卸载。Linux 无头结果不替代系统窗口验收。
- 此阶段不发布候选、不从用户目录启动新应用。后续宿主需提供可信基线/批准记录，在发布时重核来源、摘要和授权，按视图登记实例并绑定存储客户端。

**Phase 2 开发入口**（只使用受信任的 defaults 工作树）：
- Web：`cargo run --no-default-features --features web -- web --dev-defaults --single-tree --mock`；仅监听回环地址。Desktop（Windows / macOS）：`cargo run -- --dev-defaults --single-tree --mock`。去掉 `--single-tree` 即走旧入口。此阶段不启用旧 DevTools、审批或用户/项目代码；`--mock` 默认使用临时数据，跨进程检查需显式指定隔离的 `--data-dir` 和 `--state-dir`。
- `cargo test -p ewe-platform --features desktop --lib desktop::single_tree`：Linux QuickJS 使用真实共享 App 和两份签包，验证菜单挂载、输入落盘、热装、编译失败、激活恢复、卸载和渲染隔离。为避免旧授权残留，P2 每次启动使用独立临时签包安装根；业务草稿仍走 §3.8 旧路径，跨启动的安装版本选择尚未接入。Desktop 主应用源码变更需重启。
- `cargo test -p ewe-platform --features web --lib web::single_tree`；构建 Web 宿主后运行 `EWE_TEST_NSH=/path/to/nsh-web node tests/single-tree-web.cjs`（Playwright，可用 `CHROMIUM=/usr/bin/chromium`）。测试在临时 defaults 副本覆盖单业务帧、可见槽位内查询、菜单跨栏、亮暗切换、侧栏开合、切会话、草稿、离线发送、热更失败与恢复、App 重载和移除重挂。查询仅为沙箱内 DOM 探针，不是已授权的 `dev.ui.*` 服务。
- Windows / macOS 的系统控件、跨栏弹层实际几何、拖窗、IME 及性能仍需真机验证；离线回归不代表真实 Agent 链路已验证。

**Phase 3 & Phase 4A 验证入口**（显式 `--single-tree`，默认入口仍保持旧工作台）：
- Web（含 DevTools 审批条、隔离预览与观测）：`cargo run --no-default-features --features web -- web --dev-defaults --single-tree --mock --devtools`。
- 桌面受信任审批子进程：隐藏入口 `ewe _trusted-ui`（按需由父进程 `TrustedUiSupervisor` 拉起，监听 `stdin` EOF 防孤儿）。
- 自动化回归：
  - `cargo test -p ewe-platform --features web --lib web::single_tree`：断言全部 14 个扩展（9 面板 + 5 Frame）编译 0 错误、草稿与 Preview Harness 双模式打包、`Observations` 槽位上报与旧 `loadId` 拒绝、§3.8 旧草稿路径与审批 RPC 拒绝。
  - `cargo test -p ewe-platform --features desktop --lib desktop::single_tree` & `desktop::trusted_ui`：Linux QuickJS 加载全部 14 份签包并验证热更/异常恢复；`TrustedDecisionGuard` 校验 `code`/`digest`/TTL/一次性消费与 loopback URL 白名单。
  - `EWE_TEST_NSH=/path/to/nsh-web cargo test --test single_tree_phase4a`：跨进程拉起真实 `ewe _trusted-ui` 验证按需启停与 `stdin` EOF 防孤儿；`ewe _dev-preview` 下真机 Chromium 挂载 `SdkMode::Runtime` Preview Harness + `SdkMode::Shim` 扩展草稿；§3.8 临时配置重复启动幂等性与历史草稿保留。
  - `EWE_TEST_NSH=/path/to/nsh-web node tests/single-tree-web.cjs` & `node tests/single-tree-phase4a-web.cjs`：真机 Chromium 验证 14 扩展、保活 Stack、抽屉/浮层/Escape/主题/热更/渲染错误边界，以及 `--devtools` 下顶层 `#trusted-approval-bar`、不透明源沙箱隔离、槽位级 `dev.ui.{tree,query,interact}` 与 `frame/devtools` 实时遥测。
- **Phase 4B 门禁**：在 Windows / macOS 真机补齐窗口系统控件、拖窗、IME、断点、真实 Agent 链路与 `_trusted-ui` 图形弹窗验收前，不切换默认入口，不删除旧槽位与旧渲染代码。

| 阶段 | 交付内容 | 退出条件 |
|---|---|---|
| **1A 依赖升级** | 升级 NSH、锁文件及 §3.1 全部资产链路；仅做旧工作台所需的兼容改动。 | 旧 Web 可启动；磁盘、内嵌和预览运行时均可加载。旧 Desktop 启动随实机验证补验。原编译与浏览器回归通过。 |
| **1B 契约与构建** | 并行支持新清单与布局别名、App / Extension 双管线、虚拟入口、SDK、版本序号、实例路由和授权判定。暂不运行迁移或删除旧鉴权。 | 覆盖旧证书作用域、新旧布局、ID 冲突、缓存隔离、历史存储路径、权限升级需重批及 Shim 无重复订阅。 |
| **2 双端最小闭环** | 共享 App、两段顶栏、`navigator` 与 `conversation`；并行接通 Desktop 热安装和 Web 薄外壳、沙箱加载器、槽位查询。仅加载内置样例，不接入待审批代码。 | 两端可输入、保存草稿和打开跨栏菜单。编译失败仍显示旧版，激活失败能恢复，渲染错误仅影响本槽；Web 从本阶段起持续跑单树浏览器回归。 |
| **3 工作台迁移** | 补齐布局、抽屉、保活、焦点、菜单、快捷键、浮层、观测。分批迁移剩余 **7 个面板 + 5 个 Frame**，保留 `ewe/ui`。 | 主应用和全部 14 个扩展可编译（Web 编译测试显式断言清单数量，避免空目录误通过）；验证 §3.8 多实例与旧草稿，流式会话、主题、分屏及隐藏面板回归通过。 |
| **4A 隔离预览与审批** | 新草稿模板、Preview Harness、桌面 `_trusted-ui`、Web 顶层审批及启用/回退事务一起接通。 | 无终端也可审阅、拒绝和批准；拒绝、超时、子进程退出或摘要变化不启用。预览无真实业务数据；验证失败回退及中断恢复。 |
| **4B 切换默认入口** | 在临时配置演练升级、重复启动与回退；通过后切换默认入口和目录同步，同步改动 CLI、测试、README、`defaults/AGENTS.md` 与相关技能。 | 未修改、自改、同名冲突、历史项目与待恢复事务均按 §3.8 处理。两平台桌面与 Web 验收齐全，保留可用的上一版本及原配置。 |
| **5 清理** | 回退窗口结束后删除旧槽位、池、渲染器和分槽页面，再独立整理 `mods/` → `extensions/` 内部命名与不再被调用的旧权限代码。 | 不再有旧入口调用者；历史配置读取与恢复测试仍通过。SDK 声明、开发指引、资源清单与发布产物一致。 |

**并行期源码策略**：Phase 2–4A 保留旧 `defaults/mods/` 和 Frame 入口。新面板使用 `defaults/extensions/`；Frame 在迁移期并列新清单与组件入口，由各自清单选择，旧入口保留 `mount()`。共用布局暂保留 `mod` 字段，由新解析器读别名，切换时再更新内置布局。两个构建模式使用隔离的输出及测试配置。Phase 4B 以后产品回退使用上一版本与保留的旧配置，不依赖新 VM 解释旧源码。

**最低回归集合**：
- `cargo test -p ewe-core -p ewe-shell`；涉及预览与启用时另跑 `cargo test -p ewe-devtools` 和 `cargo test -p ewe-platform --features web`。执行根包交接与 DevTools 集成测试，特别是资源清单和升级回退夹具。
- 使用真实运行时运行 `EWE_TEST_NSH=/path/to/nsh-web node tests/devtools-web.cjs --defaults`，另跑非 defaults 的隔离配置流程。并行期给测试显式选择入口，分别验证旧路径和单树，不跳过原断言来换取通过。
- Windows / macOS 实机回归不能由 Web 测试替代。覆盖 959/960、1359/1360 px 断点两侧、侧栏显隐、输入法、焦点与 Escape、模态弹层、不同宽度的并发视图。`--mock` 不作为真实 Agent 链路证据。

---

## 6. 剩余风险与回退条件

1. **单 VM 调度**：用相同长会话、流式更新和大 Diff 夹具对比旧版，记录启动至可交互时间、输入与顶栏点击延迟（P95）、峰值内存。Phase 0 记录基线，Phase 2 复测，Phase 4B 前解决可复现的明显卡顿或回退；不能仅凭 VM 数量推断性能提升。
2. **热更与常驻资源**：连续热更 100 次，穿插编译失败、激活抛错和卸载。逐轮检查一次事件只产生一次回调，卸载后无回调、无旧计时器，草稿不丢。记录模块缓存和堆增长；释放 Blob URL 不等于卸载 ES 模块。若持续增长不可接受，开发模式提示重载视图，不能宣称零泄漏。
3. **恢复边界**：载入失败优先保留仍受信任的运行版本；恢复失败显示错误卡。若主树无法启动、授权状态不确定或历史数据无法读取，停止默认切换，保留诊断和原配置，回到上一可用版本。不能通过放松沙箱、继承旧授权或清空用户数据来恢复。
