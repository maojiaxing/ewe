# ewe DevTools 实现方案

**状态：M1–M5（只读检查、右栏草稿与检查、隔离预览与固定夹具、UI 查询/受限交互与 `session-count-reactivity` 验收、受信任启用/脱敏投影/发布日志与回退恢复）已接入 Unix Web；M6 已接入桌面端统一 `SharedDevTools`、`DesktopModRegistry` 构建观测、`desktop/bridge` 调用观测、macOS/Windows 原生槽位实现、`ewe dev mcp` stdio 适配器及内置只读面板 `frame/devtools`。桌面与 Web 后续统一采用「Web 预览 + Rust 直连 CDP 无头浏览器验证 + 桌面原生签包与挂载复核」路线（Release 二进制不开启 `nsh-platform-*/dev`，宿主不引入 Playwright/Node 运行时）；当前剩余项见[§11.4 当前任务清单](#114-当前任务清单)。** 代码基线 `ewe@aeffb4b`、NSH 0.9.0。实际命令见 [README](../../README.md#web-devtools本机只读检查unix)，下文其余接口和限额为目标契约。本文细化[自进化总设计](rsi_design.md)中的 [P1：独立 Mod 闭环与项目信任](rsi_design.md#p1默认工作台热迭代独立-mod-闭环与项目信任)，以本文为 DevTools 接口和验收依据。

### 当前优先：仓库默认功能

通过 [`ewe web --dev-defaults`](../../README.md#开发默认界面当前优先unix-web) 运行受信任工作树里的真实 `defaults/`，不走独立草稿、安装或派生布局。通过 M1 的 `inspect`、`events` 和 `diagnostics` 观测源码热加载。示例会话与临时状态仅用于界面开发，不代表具备执行任意候选代码的隔离能力。运行下方浏览器回归时追加 `--defaults` 测试该路径。下文独立扩展 M3–M6 暂缓。

### 普通用户模式的实现与验证边界

- 仅 `ewe web --devtools` + loopback。Unix 私有 socket 文件名即发现记录，握手校验实例和协议。页面沿用 Web 鉴权，另校验 Host / Origin；开发授权只在宿主交互终端确认，不在网页或普通 Mod RPC 中批准。每个页面仅一份有效授权（`inspect` 或右栏的 `inspect,draft`），新配对替换旧配对。还没有 Agent 专用授权、Windows 管道或原生窗口观测。
- `layout tree` 只返回授权槽位到根的路径和页面观测，`mods list` 也只列该槽位。`diagnostics` 保留最近 500 条构建、挂载和运行时错误，单页 100 条；不返回原始编译器源码片段、异常正文或业务数据。布局错误暂以 `layout.hasError` 表示。版本是宿主代次内的观测编号，不能用于批准发布。
- [M2 草稿与检查](../../README.md#web-devtools隔离草稿与检查m2)：仅支持主布局的原厂右栏占位符和两个普通文件，`mod.json` ≤16 KiB、`index.tsx` ≤256 KiB。静态导入限 `nsh` 和内置 `ewe` SDK。独立临时目录真实打包，使用 BLAKE3 绑定源码、布局基线、SDK、Web 运行时文件、权限和产物。候选仅作检查证据，不执行；当前需可读的磁盘运行时。目录保护和摘要不等于同账户 Shell 隔离。仅人工配对，未提供 ACP 写入或凭据通道。
- 每份授权最多记录 256 个操作 ID；重复 ID 参数一致时返回当次结果，当前状态另查 `draft status`。草稿不跨授权自动恢复。`events` 单独保留最近 500 条摘要，每次最多 100 条；`--follow` 由 CLI 在同一连接上按游标持续拉取，每页复核授权。草稿事件按授权的生产槽位筛选，不提供业务参数、返回值、草稿路径或源码。
- [Linux 浏览器回归](../../tests/devtools-web.cjs)：先构建 Web 版 ewe 和官方运行时；通过内置零依赖原生 CDP 客户端（`tests/lib/cdp-browser.cjs`，无需 Playwright 或任何 npm 包）与本机 Chromium、util-linux `script` 执行 `EWE_TEST_NSH=/绝对路径/nsh-web node tests/devtools-web.cjs`（追加 `--defaults` 同时验收 `--dev-defaults` 专属内置 CDP 主工作台自检 `dev.workbench.check`）。测试使用临时 HOME，覆盖草稿去重、非法入口、越权、链接、TSX 失败修复、缓存丢失、基线失效、正式配置逐文件不变、隔离预览、验收反例、受信任启用与回滚。
- NSH 0.9.0 的实际 Web WASM 未导出 `nsh_test_answer`（`takesTests=false`）。Chromium 能定位 `<View testID="session-count"><Text>会话 2</Text></View>` 的真实可见文本；直接用裸文本作 View 子节点会得到空元素。此测试验证换版，不是同一实例的响应式夹具验收。

## 1. 独立扩展的交付目标与边界（非当前主线）

用户说“在右栏显示当前会话总数，新建会话后自动更新”。Agent 能找到**正在运行的** ewe，创建一个独立 Mod，看到真实编译和渲染结果，修复错误，向用户展示差异。只有用户确认后，宿主才新增 Mod 和派生布局、切换并复核。失败时仍能使用原聊天界面。

**首版闭环**：本机单个已授权 ewe 实例、一个明确的 Web 页面、一个新增 Mod、一个已有槽位、固定的会话统计测试。可以同时发现多个实例，但不得猜测目标。不要求 Sheepcote Supervisor 先上线。

**不在首版做**：覆盖现有 Mod、改 `frame/` 或 `main.json`、执行任意宿主方法、修改 Rust、自动合并或升级、远程控制其他机器、通用脚本引擎。独立 MCP、开发者面板、项目级扩展和原生双端按后续里程碑实现。DevTools 不替代 Agent 的文件工具或 Sheepcote 的进程监管、任务恢复。

### 1.1 不可破坏的约束

1. **只读检查不改变被观察对象。** 不启动 ewe、Worker 或浏览器，不触发打包、切换布局或隐式拉取用户历史。
2. **源码、构建、挂载、可见、行为正确是五种事实。** 无对应证据就报告未知；新版本失败不能被旧版成功掩盖。
3. **候选不接触生产业务。** 草稿不进正式监听目录，预览不接真实快照、存储、命令、凭据或审批。用户确认前不写正式配置。
4. **验证和确认绑定同一候选。** 不用草稿路径、文件时间、`mod.json.version` 或可变缓存代替版本身份。
5. **授权在宿主执行。** CLI、Skill、候选 UI、普通 Mod 或 Agent 描述都不是授权来源。没有可验证的隔离或身份时降低能力，不静默放宽。

## 2. 现状与具体改动点

| 现有入口 | 已有能力与限制 | DevTools 接入点 |
|---|---|---|
| [main.rs](../../src/main.rs)、[bootstrap.rs](../../src/bootstrap.rs)、[PlatformContext](../../crates/ewe-platform/src/context.rs) | 根包创建 `AppContext`，桌面与 Web 共享状态；可覆盖 XDG 路径 | `dev` 客户端在 `AppContext::init` 前返回。宿主只在显式启用时创建一个共享服务，返回实际解析路径 |
| [HostRegistry](../../crates/ewe-core/src/host.rs)、[ShellModule](../../crates/ewe-shell/src/module.rs) | 已有 `method_names()`、`module_names()` 和 `v1.*` 调用；`approved_host_methods` 从声明提取且有缺省项 | 复用查询和受控业务动作，不将 `dev.*` 注册为普通 Mod 方法。声明、缺省项不等于开发授权 |
| [ShellEngine](../../crates/ewe-shell/src/engine.rs)、[LayoutDocument](../../crates/ewe-shell/src/layout.rs) | 有 authored/effective 布局、点击状态、`validate()`；`apply_layout_json` 会写盘，启动优先 `main` | 只读检查与预览用副本；正式切换复用 `layout.switch`，不擅改启动偏好 |
| [SDK 注入](../../crates/ewe-shell/src/mods/sdk.rs)、[builder](../../crates/ewe-shell/src/mods/builder.rs)、[sync](../../crates/ewe-shell/src/mods/sync.rs) | 生成 `ewe.d.ts`、打包、签包、FNV 缓存指纹；暂存路径含名称和 PID | 复用实际 SDK 和构建路径，隔离每次暂存与产物目录，收集有版本的诊断；FNV 仅用于缓存 |
| [Web 注册表](../../crates/ewe-platform/src/web/mods.rs)、[Web 适配](../../crates/ewe-platform/src/web/mod.rs) | Watcher 移除缓存并发 `v1.mod.reloaded`；`get_or_compile` 可触发构建；WS 发送全量业务状态 | 区分源码变更与成功构建。增加不编译的状态读取、最近成功产物和专用预览通道，不能复用全量广播 |
| [外壳](../../assets/web/index.html)、[子帧](../../assets/web/mod-frame.html) | `ready`、`mounted`、`error` 已有；`settled` 同时表示成功和失败；`player.onError` 只写日志 | 为每次加载分配身份，向宿主回传明确结果。由外壳测量实际槽位，预览另建实例 |
| [桌面注册表](../../crates/ewe-platform/src/desktop/mod_registry.rs)、[macOS 槽位](../../crates/ewe-platform/src/desktop/slot_macos.rs)、[Windows 槽位](../../crates/ewe-platform/src/desktop/slot_windows.rs) | `Rebuilt` 表示构建成功；macOS 有池化 `AppView`，换版路径会先移除旧实例；Windows 注册函数仍为占位 | macOS 增加原生附着和错误回执，候选先建后换；Windows 先实现真实槽位。未实现不报通过 |

## 3. 进程、模块和数据流

```text
本机 Agent / 人类开发者                  用户本人
         │ ewe dev CLI                    │ 本机可信确认界面
         │ 限权本地 IPC                    │ 独立于候选和 Agent
         ▼                                ▼
  ┌────────────── 已运行的 ewe 宿主进程 ─────────────────┐
  │ DevService：身份、授权、参数校验、请求路由、取消       │
  │   ├─ 读取 ShellEngine / SDK / HostRegistry 公开元数据 │
  │   ├─ 观测状态 ← 构建器 / 页面 / 原生槽位事件          │
  │   ├─ 草稿 → 快照 → 构建 → 预览 → 验证报告            │
  │   └─ 受信任的启用事务 → 复核 / 回退                  │
  └─────────────┬───────────────────┬────────────────────┘
                │定向请求与回执       │平台主线程消息
                ▼                   ▼
        Web 外壳 + 独立预览帧     macOS / Windows 槽位
```

### 3.1 文件分工（拟新增，随里程碑拆分）

| 路径 | 实现职责 |
|---|---|
| `src/dev.rs`、`src/main.rs` | 解析 CLI、选择实例、发起本地请求、格式化输出和退出码。不得在 CLI 里重新加载一份 `ShellEngine` |
| `src/bootstrap.rs`、`crates/ewe-platform/src/context.rs` | 宿主创建、传递与关闭 `Option<Arc<DevService>>`；Desktop + Web 同开仍是同一个服务 |
| `crates/ewe-shell/src/devtools/` | 与平台无关的状态归并、诊断、草稿校验、候选身份、测试场景与报告。构建沿用 `bundler` / `nshpkg` 特性门控 |
| `crates/ewe-devtools/` | 独立 DevTools crate：通过 `runtime_hooks.rs` 与 `ewe-platform` 解耦，包含 `inspect_socket.rs`（本机 IPC 与对端校验）、`service.rs`（授权与分派）、`headless/{cdp,artifacts}.rs`、`preview.rs`、`drafts/{files}.rs`、`verify.rs`、`activation.rs`。仅原生宿主编译，不带入 wasm32 |
| `crates/ewe-platform/src/web/`、`assets/web/` | 定向窗口消息、隔离预览、NSH 适配、观测回执、可信外壳确认入口 |
| `crates/ewe-platform/src/desktop/` | 构建回执、主线程槽位生命周期、尺寸、原生预览和捕获；不把 `Rc<AppView>` 传给 Tokio 线程 |
| `defaults/AGENTS.md`、`.agents/skills/{mod-authoring,ui-spec,ui-inspect,mod-evolution}/SKILL.md` | 精简路由与按需读取的分层操作手册（仓库开发自动发现，编译期内嵌随发行版分发）；功能以运行时协商为准 |

不新建常驻进程、数据库、通用消息总线或单独 Crate。先实现 Web 的具体路径，第二个平台接入时再提取真正共用的适配接口。

### 3.2 并发与生命周期

- 读状态：短暂持有现有锁复制必要字段，释放后再序列化或等待平台回执。不同时持有多个管理器锁，不跨 `.await` 持有同步锁。跨来源读数处于切换中时标记 `transitioning`，不拼成虚假的同一时刻快照。
- 页面连接由宿主分配 `viewId`。定向请求用有界队列，按 `requestId` 等待一次回执；窗口断开、预览关闭或超时，移除等待项。观测队列丢失事件需报告缺口，不推断成功。
- 同一草稿一次只允许一个构建或变更操作；不同草稿的暂存目录独立。耗时文件操作移出 UI 线程。正式启用按**实际配置根目录**互斥，多进程共享配置时也要获得文件锁。无法确定独占写入权则拒绝启用。
- 关闭宿主时停止接单，撤销开发授权、取消等待、销毁预览、清理本代端点。草稿和未决启用记录保留；开发授权和挂载证据不跨进程恢复，不影响 Sheepcote 的生命周期。

## 4. 接入、授权和协议

### 4.1 开启与发现

1. 桌面 `ewe --devtools` 或 Web `ewe web --devtools --addr 127.0.0.1:8080` 显式开启本机开发入口。默认关闭，无额外监听、截图、事件采集。首版不在非 loopback 的 Web 服务上启用开发通道。
2. Unix 使用用户私有运行目录（优先 `$XDG_RUNTIME_DIR/ewe/`，不可用时使用经过所有者和权限检查的私有回退目录），目录 `0700`、socket `0600`；Windows 使用仅当前用户 SID 可访问、拒绝远程连接的 Named Pipe。复用可用的本地传输实现，不连接 Sheepcote 管理端点。
3. 每次宿主启动生成新 `instanceId`，写入私有运行记录，仅含协议版本、实例 ID、端点和可公开的目标摘要。客户端通过握手验证记录，不按 PID 猜测，不清理活进程端点。`instances` 只探测已有服务。
4. 目标唯一时可默认选中；多实例、多页面或多窗口时必须指定 `--instance` / `--view`，否则返回 `target_ambiguous`。页面重连产生新 `viewId`，旧授权不得自动转移到另一页面。

### 4.2 授权办法

- 本地端点先校验 OS 对端身份。**同一 OS 账户不等于同一 Agent 会话。** 用户通过可信入口选择目标、槽位、会话和操作范围。绑定 `instanceId + viewId + grantId + scope + expiry`，每次操作复核并支持即时撤销。实例 ID、草稿 ID 和 CLI 自报的会话名均不是凭据。
- 首版人类交互采用本机配对：`ewe dev pair --block toolbox --scope inspect,draft,preview` 向指定目标申请权限，双方显示同一短校验码、宿主展示请求范围，用户在可信入口确认；短码仅用于比对。宿主确认后在受保护连接上发放短期凭据，CLI 存入当前用户私有运行目录（文件仅所有者读写），不进入发现记录。后续连接用 `dev.auth` 认证，默认 30 分钟过期；`ewe dev unpair` 或宿主侧撤销会使关联预览关闭、连接失效。未配对只接受发现、握手、配对申请和认证，对配对申请限频。
- Agent 自动调用优先由已授权的执行方代理本地请求，或通过仅该开发会话可用的受限句柄传递短期授权。不得将人类 CLI 的授权文件共享给 Agent。不要把令牌写入仓库、会话文本、URL、进程参数或日志。
- 若 ACP 后端不能隔离草稿写入或安全传递授权，只开放手动调用和补丁导出；不能仅靠设置 `cwd`、隐藏路径或 Skill 指令声称隔离。同账户拥有任意 Shell 权限的程序不在纯 IPC 权限可防护的范围内。
- 范围按操作划分：`inspect`（脱敏结构）、`draft`（本次草稿）、`preview`（固定夹具与受限交互）、`capture`（指定预览裁剪）。正式启用、扩权和回退由用户在受信任的宿主界面单独确认，**没有面向 Agent 的批准命令**。
- Web 可信入口只在本机已配对的顶层外壳开放，必须校验页面会话、来源与一次性确认请求；生产 Web Token 不自动授予开发权。候选消息不能触发确认，控制按钮和差异内容由宿主渲染，不嵌入草稿 HTML。无法可靠区分确认主体时只允许预览。

### 4.3 CLI 与方法表

统一语法 `ewe dev [--instance ID] [--view ID] <命令> [参数] [--json]`。以下是规范名称，不另外保留早期设想的别名。`--json` 的 stdout 只含一个结果对象，订阅时每行一个事件；提示和调试日志走 stderr。

| 命令（省略 `ewe dev`） | JSON-RPC 方法 | 输入 / 输出要点 | 首批 |
|---|---|---|---|
| `instances` | 本机枚举 + `dev.hello` | 实例、协议、可用目标；不启动宿主 | M1 |
| `pair --block ID --scope LIST` / `unpair` | `dev.pair` / `dev.unpair` | 请求用户确认 / 撤销当前授权；`dev.auth` 由客户端自动执行。M1 只发放 `inspect` | M1 |
| `inspect [--block ID]` | `dev.inspect` | 平台、宿主版本、实际路径、布局与目标摘要 | M1 |
| `capabilities` | `dev.capabilities` | 已实现、当前获准、受平台限制的操作和 SDK 入口 | M1 |
| `mods list` / `mods inspect NAME` | `dev.mod.list` / `dev.mod.inspect` | 来源、版本、实例、状态、最近错误 | M1 |
| `layout tree [--block ID]` | `dev.layout.tree` | authored / effective / rendered 三层 | M1 |
| `diagnostics [--mod NAME] [--since N]` | `dev.diagnostics.list` | 有界记录、下一游标、是否缺口 | M1 |
| `events [--mod NAME] [--since N] [--follow]` | `dev.events.subscribe` | 事件与宿主调用摘要，关闭连接取消 | M2 |
| `draft create --mod NAME --block ID` / `draft status --draft D` | `dev.draft.create` / `dev.draft.status` | 草稿目录、基线、验收场景、当前结果 | M2 |
| `check --draft D` | `dev.build.check` | 成功返回候选 `revision`；失败返回逐项诊断 | M2 |
| `draft discard --draft D` | `dev.draft.discard` | 关闭关联预览，清理该草稿，不删除已启用文件 | M2 |
| `preview open --draft D --revision R` | `dev.preview.open` | 受理并返回 `previewId`，不表示已挂载 | M3 |
| `preview status --preview P` / `preview close --preview P` | `dev.preview.status` / `dev.preview.close` | 查询实际加载状态 / 销毁实例 | M3 |
| `fixture apply --preview P --name F` | `dev.fixture.apply` | 固定夹具名，返回发送序号，不等于渲染完成 | M3 |
| `ui tree --preview P` / `ui get --preview P --test-id T` | `dev.ui.tree` / `dev.ui.query` | 限深限量的可见树、文本、角色、尺寸和证据来源 | M4 |
| `ui click\|input\|scroll\|wait --preview P --test-id T …` | `dev.ui.interact` | 预览内枚举动作；等待指定状态有截止时间 | M4 |
| `screenshot --preview P` | `dev.ui.capture` | 授权后返回裁剪图的制品 ID、尺寸、版本，非任意路径 | M4 |
| `verify --preview P` / `verify status --run V` | `dev.verify.run` / `dev.verify.status` | 固定验收场景，逐项返回证据，运行中可查询 | M4 |

### 4.4 线协议与错误处理

本机采用 JSON-RPC 2.0，UTF-8 NDJSON，`dev.hello` 协商主版本 `1` 和能力子集。单行上限建议 256 KiB，树与事件分页，大制品通过宿主管理的 ID 读取，不在消息中内联图片。主版本不兼容拒绝执行，缺少可选能力返回 `unsupported`。不提供任意脚本、任意文件读写、通用 RPC 转发。

```json
{"jsonrpc":"2.0","id":7,"method":"dev.preview.open","params":{"viewId":"web-1","draftId":"d42","revision":"r15","operationId":"op-17"}}
```

```json
{"jsonrpc":"2.0","id":7,"result":{"previewId":"p7","revision":"r15","loadId":"l3","state":"loading"}}
```

```json
{"jsonrpc":"2.0","id":7,"error":{"code":-32004,"message":"布局基线已改变，请重新检查","data":{"kind":"base_changed","retryable":false,"draftId":"d42"}}}
```

- `id` 只关联请求与响应。创建草稿、打开预览、交互和执行验证等有副作用的请求使用 `operationId`，由 CLI 生成并在超时提示中保留。宿主在同一授权期内按 ID 与参数去重，同 ID 不同参数拒绝。超时先查状态，不能直接重放点击、输入或发布。跨宿主重启不承诺请求去重，正式变更另有持久化记录。
- 业务检查未通过仍返回正常 `result.status=failed` 和诊断；协议无效、未授权、目标失效等才返回 RPC `error`。`error.data.kind` 用稳定枚举：`not_running`、`target_ambiguous`、`target_unavailable`、`runtime_not_ready`、`denied`、`unsupported`、`busy`、`stale`、`base_changed`、`timeout`、`recovery_required`。CLI 不解析自然语言判断分支。
- CLI 退出码：`0` 请求成功（异步受理不代表验收通过），`1` 检查失败，`2` 参数或协议错误，`3` 目标不可用或拒绝授权，`4` 证据不足、过期、超时或需人工处理。`verify` 默认等到结束或超时；超时返回 `runId` 供继续查询，不产生第二次运行。

## 5. 自省与诊断的数据模型

### 5.1 区分目标、版本与证据

| 字段 | 谁产生 | 用途 |
|---|---|---|
| `instanceId / viewId` | 宿主进程 / 已认证页面连接或原生窗口 | 限定操作目标，不是 Mod 实例 ID |
| `blockId / modKey / modInstanceId` | 布局 / 注册表 / 平台实例池 | 一个 Mod 可被多个槽位、窗口重复使用 |
| `sourceRevision / builtRevision` | 文件扫描 / 构建器 | 文件变化与构建成功分开记录，失败保留最近成功构建事实 |
| `loadId / mountedRevision` | 宿主发起加载 / 对应平台回执 | 每次重新挂载都分配新 `loadId`，同一版本重挂也不同 |
| `draftId / revision / previewId / runId` | 草稿、候选快照、预览会话、验证运行 | 将编辑、执行、验收和审批关联，避免复用旧证据 |

采用按 `viewId + modInstanceId` 归并的内存记录，保存当前期望的 `loadId` 和最后已确认的实例。构建结果与挂载结果分开存储。新回执必须同时匹配来源连接、目标、版本与加载代次；旧版或已关闭目标的晚到结果只做诊断。窗口断开后状态为 `disconnected`，不沿用旧的可见性。卸载、停放、加载失败不能统一视为“空闲”。

```json
{
  "viewId":"web-1","blockId":"toolbox","modKey":"session-stats",
  "sourceRevision":"r15","builtRevision":"r14",
  "instance":{"modInstanceId":"slot-4","loadId":"l3","mountedRevision":"r14","state":"mounted","visible":true},
  "latestAttempt":{"revision":"r15","phase":"bundle","status":"failed","diagnosticId":104}
}
```

只有旧实例确实还在时才返回上例。若 iframe 已被刷新且新帧未挂载，`mountedRevision` 为 `null`，不得从旧缓存推断。源码状态来自 Watcher 和加载时的登记；未扫描、无平台回执时明确 `unknown`，读取列表不调用可能触发构建的 `list_summaries()`。

### 5.2 观测点与证据来源

- **源码与构建**：在两端 Watcher 标记 `source_changed`，在实际打包或已验证的缓存命中后登记 `built`。Web 不能把 `v1.mod.reloaded` 解释为构建成功。若要在正式开发时保留旧界面，先构建候选并准备替换帧，收到新帧成功回执后再交换；不得先刷新唯一可用的 iframe。
- **Web 挂载**：顶层外壳在投递 bundle 时绑定 `loadId` 与版本；子帧报告 `ready → mounted` 或 `error`，`onError` 继续报告运行错误。父端校验 `event.source`、本次通道和代次后，经绑定窗口连接的专用回执送达 Rust。回执不是 Mod 可调用的 `v1.*` 命令。`ready` 仅表示可接收 bundle，`mounted` 也不证明已经绘制。
- **布局**：分别取 `active_layout()`、`effective_layout()`、实际容器测量值。Web 用 `getBoundingClientRect()`、`ResizeObserver`、连接状态、可见样式和停放区判定；原生从容器附着、可见状态和几何取值。区分隐藏父节点、未选中 Stack、零尺寸、窗口不可见和无数据。无法证明不遮挡时不声称像素验证已通过。
- **能力**：列出当前构建特性、注册方法名、SDK 声明位置、已授权操作、每个目标的实测能力与缺失原因。SDK 以启动时 `sync_sdk_declarations` 的实际结果为准，不手写第二份 API Schema。注册、Mod 声明、用户授权和平台可实现性分别展示。

### 5.3 统一诊断和事件

`Diagnostic` 至少包括 `seq`、时间、阶段、严重性、目标、版本、错误码和简短消息；可选相对文件、行列、`loadId`、请求号和耗时。阶段覆盖 `manifest / permission / layout / bundle / mount / runtime / host / verification / activation`。有 source map 时映射 TSX，不能定位就保留原始摘要，不伪造行号。

记录 `source.changed → build.completed → load.requested → mount.confirmed → fixture.sent → render.observed` 等实际发生的步骤。调用日志记录方法名、允许/拒绝、结果与耗时，不记录参数、返回正文、终端内容、凭据或完整聊天记录。错误字符串视为不可信输入，截断、脱敏后按纯文本展示。

首版每个宿主使用有界 `VecDeque`（建议最多 500 条且合计不超过 1 MiB）。按 `instanceId + seq` 消费，游标过旧返回 `gap=true` 和最早可用序号，重新 `inspect`。增加订阅时复用现有 Tokio 机制，慢订阅者不能拖住 UI 或构建线程。默认不落盘、不全量跟踪业务事件。

## 6. 自修改：草稿、候选与构建

### 6.1 目录和写入权

```text
<state_dir>/devtools/
  drafts/<draftId>/meta.json           宿主管理的目标、基线和验收条件
  drafts/<draftId>/work/<mod>/         Agent 唯一可编辑的草稿目录
  activation.json                      仅有未完成的正式启用时存在
<cache_dir>/devtools/
  candidates/<revision>/               只读源码快照、派生布局和构建产物
  artifacts/<runId>/                   限定范围的诊断制品
<config_dir>/
  mods/<new-mod>/                      用户确认后才新增
  layouts/<new-layout>.json            引用已就绪的新增 Mod
```

用宿主解析的路径而非硬编码 `~/.config/ewe`。若用户覆盖目录导致草稿、暂存与生产监听树重叠，拒绝或显式隔离后再启用。配置根共享时只允许一个启用事务，记录绑定规范化配置根。缓存被清理后候选失效，必须重新 `check`；未批准的草稿绝不由正式注册表扫描。

### 6.2 `draft create` 与 `check`

1. 校验开发授权、Mod 单段名称、实际槽位、目标是否已有自定义内容以及布局/Mod ID 冲突。记录原布局文件、相关有效选项、目标槽位、SDK、用户指定验收条件的基线。首版只支持新增，不用 `--from` 覆盖现有源码。
2. 宿主提供最小 `mod.json`、`index.tsx` 模板、只读 SDK 声明和 Skill 位置。Agent 用原文件工具写 `work/`。不允许草稿自行指定输出路径、宿主命令或原始布局替换范围。
3. `check` 固定输入：限制文件类型、数量、深度和总字节；拒绝绝对路径、越界引用、符号链接、重解析点、设备文件、原生代码和自带包安装脚本。按受限目录句柄读取普通文件，复制期间检测变更，变化则中止重试。构建只读快照，解析入口、依赖和资源均限快照及宿主提供的 SDK，不运行项目钩子。
4. 在宿主内存中从原布局派生新名字、替换目标 `content.mod` 并显式展开右栏，保留其他区块。调用 `LayoutDocument::validate()`，再校验引用存在、Stack 选择及有效布局可见性。不得调用会写盘的 `apply_layout_json()`，不更改生产点击状态。
5. 校验声明权限与场景允许集合，检查构建器最终提取的 `declared_caps` 一致。首个会话统计场景只给必要的只读接口、主题和约定事件，不授予通配符、Cloud RPC、终端、发送、删除、审批和生产存储。未知能力拒绝并列出缺口。
6. 复用 `bundle_mod_dir`；桌面用 `build_mod_dir` 和独立产物目录。暂存按构建作业唯一命名，正常或异常退出均清理，避免 `folder_name + PID` 冲突。收集 bundle、source map、实际 SDK 与构建参数。打包通过不是完整 TS 类型检查，未执行的检查不能标记通过。
7. 每次成功检查生成不可复用的 `revision`，关联宿主持有的快照和完整性清单。对规范化相对路径与文件内容、派生布局、SDK、运行时、权限和产物计算强摘要（如 SHA-256）；发布前重验。缓存指纹、显示版本和 `build_number` 不作为审批身份。草稿或基线变化使旧验证和确认失效。

## 7. 隔离预览与数据流

### 7.1 Web 首版

**当前实现边界（已接入 M3 受控预览）**：需显式配对 `--scope inspect,draft,preview` 且仅对右栏已检查候选开放，通过按 `viewId` 绑定的有界定向通道在独立 `sandbox="allow-scripts"` iframe 挂载，不接入生产 `iframePool`、`modBundleCache` 或生产 WS RPC，仅以白名单模拟状态响应 `v1.agent.active.get` / `v1.theme.get`。注意：同页 iframe 仍不提供出站网络封锁或 CPU/内存配额，因此只适用于受控开发草稿，不宣称具备不受信代码沙箱隔离；未来若要运行不受信项目代码仍需独立受控浏览器进程。

以下是解除该门槛后的目标契约：

1. `preview open` 只接受已检查的 `draftId + revision`。对目标页面定向发送 `previewId + loadId` 与候选，不使用全局 `state_tx` 广播。页面不可达时返回 `target_unavailable`，不能启动其他页面代为通过。
2. 复用 `createPlayer`、`runModule` 和 NSH 资源加载逻辑，创建新的预览 iframe 与专用 `MessageChannel`。保留 `sandbox="allow-scripts"`，不授予同源、顶层导航、弹窗或下载。与生产 `iframePool`、`modBundleCache`、WS RPC 路由和 CopyStore 隔离。外壳单独跟踪预览容器的可见性、预览 ID 和加载代次。
3. 在受限来源加载固定运行时资源，禁止候选直接访问业务端点和外网。优先在启动前准备允许的静态资源，以预览专用 CSP、网络策略和受控资源加载器限制动态请求；不得把正式 Web Token、会话 Cookie、开发授权或原始配置传入预览。**iframe sandbox 本身不是网络或 CPU 隔离**；达不到限制时仅允许受信代码或保持预览不可用，不执行不受信的项目代码。
4. 预览只实现固定的假宿主接口，未知请求直接拒绝，无生产 `HostRegistry::call` 回退。使用独立内存存储，预览关闭即清掉。预览帧不可请求安装、改授权、切换生产布局或恢复生产凭据。
5. 每次新候选用新帧先加载；收到对应 `mounted` 且外壳确认可见后替换旧预览。超时、运行异常或关闭时注销等待、观测器和回调，撤销资源 URL，销毁候选，不干扰正式界面。若需要对不受信代码实现强资源隔离，改为单独受控浏览器进程，在此之前不承诺抵御任意脚本耗尽资源。

### 7.2 Fixture 要同时覆盖初始读取和事件更新

[当前 Agent SDK](../../crates/ewe-shell/sdk/agent.ts) 的 `agent.sessions()` 首次订阅 `v1.agent.changed`，并可能主动调用 `v1.agent.active.get`。若只发送事件，迟到的初次查询可能覆盖新夹具，或者误读真实数据。

- 预览启动前创建唯一的模拟 `AgentState`，包含 `activeConversationId`、`conversation` 和 `sessions`，按当前类型生成虚构数据。查询和事件都读这一份模拟状态。主题也只发送必要的语义色和元数据。
- 首次读取结束并确认初始渲染后才发送下一步；每步记录 `fixtureSeq`、发送时间与实际观测结果。新夹具替换状态后发送 `v1.agent.changed`，不重载 iframe，不改 `loadId`。事件“已发送”不是“已渲染”。
- 首版提供 `two-sessions`、`three-sessions`、`empty-sessions` 和亮/暗主题。以后再补超长标题、离线、等待审批、错误等。只允许约定夹具和受限字段，不提供对生产事件总线的任意注入。

### 7.3 原生平台

macOS 为候选创建独立 `AppView`、受限 `HostChannel`、临时存储和独立实例池。构建线程只传产物与数据；主线程完成视图挂接和测量。`AppView::load` 返回只意味着已请求加载，须另取运行结果。正式替换前不要驱逐唯一的旧实例。Windows 先实现实际 `host.mod_slot` 注册、子视图生命周期和回执，再启用对应能力。原生 JS 运行时若不能满足隔离要求，只对明确受信的候选开放。

### 7.4 架构决议：统一 Web 预览 + Rust 直连 CDP 无头验证

不在发行版桌面/Web 二进制中默认开启 `nsh-platform-*/dev`（避免引入 `nsh-dev`/`nsh-testing` 体积膨胀及合成输入、测试导出的攻击面），也不在宿主运行时引入 Node.js / Playwright 依赖。跨端开发预览与 Agent 自动化验收统一走 Web 预览 + Rust 轻量 CDP（Chrome DevTools Protocol）客户端，原生桌面端负责最终签包与槽位挂载复核：

1. **Rust 直连 CDP（`crates/ewe-devtools/src/headless/cdp.rs`）**：复用工作区已有 `tokio-tungstenite` / `tokio` / `serde_json`，按顺序探测本机浏览器（`EWE_CHROMIUM` → macOS Chrome/Chromium/Edge → Windows Edge/Chrome → Linux `chromium`/`google-chrome`）。未检测到浏览器时保持 `dev.ui.capture` 返回 `unsupported`。仅封装受限 CDP 原语（`Target.createBrowserContext` / `Target.createTarget`、`Emulation.setDeviceMetricsOverride`、`Page.navigate`、`Page.captureScreenshot(clip)`、`Fetch.enable`、`Runtime`/`Log` 异常捕获），不向 Agent 暴露任意 JS 执行。
2. **独立无头预览页路由（`/__dev/preview.html`）**：不依赖人类打开的生产 Web 标签页，通过绑定单个 `previewId` 的一次性短效 Ticket 访问；页面仅加载固定 NSH 运行时、单个候选 bundle 与模拟 `AgentState`/`Theme`，不携带正式 Web Token、Cookie、生产布局或业务快照。既供无头 Chromium 打开，也可在人工审阅时用系统浏览器打开（如需更一体化的桌面内审阅，未来可按需套轻量 `WKWebView`/`WebView2` 弹窗，但不把自动化与截图耦合到 WebView）。
3. **浏览器进程级强隔离与资源收敛**：
   - 独立 OS 进程（`--headless=new --remote-debugging-port=0 --user-data-dir=<临时空目录> --no-first-run`）+ 独立 `BrowserContext`；
   - 通过 CDP `Fetch.enable` 仅放行 `127.0.0.1:<当前端口>` 的静态运行时与本次候选 bundle，直接中止所有外网请求、本地其他端口及 `/api/*`、`/ws` 业务端点；
   - 启动、导航、单步、截图与关闭 Context 均有界超时；超时、断连或遇企业受管策略禁用远程调试时立即清理整个浏览器进程组并返回可定位诊断；
   - 运行时仍在构建时返回 `runtime_not_ready`，不误判为 Mod 故障。
4. **裁剪截图与独立验证证据**：
   - `dev.ui.capture` 需配对授予 `capture` 范围，按预览容器实际几何 `clip` 裁剪并限制最大分辨率/像素数（防大尺寸 OOM），仅写入 `<cache_dir>/devtools/artifacts/<artifactId>.png` 并返回制品 ID、尺寸与摘要，禁止指定任意路径；预览关闭或过期自动清理。
   - `verify_run` 优先通过无头 CDP 产出 `evidenceSource=browser` 证据并附亮/暗主题裁剪图 `artifactId`，无浏览器时显式降级为 `frame_dom` 并保留 `unverified` 标注。
5. **桌面端无缝联动与正式复核**：
   - 桌面开启 `--devtools` 时可按需自动拉起进程内 `127.0.0.1:0` loopback Web 服务并共享同一 `SharedDevTools`，用于跑 Web 预览与无头验证；
   - 用户确认启用后，桌面视图同步调用 `DesktopModRegistry::rebuild_one()` 签出 `.nshpkg`，通过桌面 `Observations` 复核真实原生槽位的构建、挂载、可见性与无运行错误，失败按既有事务日志回退。

## 8. 自验证：观测、交互和断言

### 8.1 NSH 0.9.0 的实现选择

已核查本机 Cargo Registry 中 `nsh-platform-web-0.9.0/web/nsh.js` 与 `src/lib.rs`：`testID` 映射为 `data-testid`；Player 有 `takesTests`、`testStart()`、`testSetup()`、`testStep()`。`nsh_test_start` / `nsh_test_answer` 等 WASM 导出受 `dev` 特性控制。[ewe-platform 的依赖](../../crates/ewe-platform/Cargo.toml) 当前只显式启用 `browser`。**JS 方法存在不代表当前 WASM 能执行测试，更不保证能查询全部渲染文本。**

1. **先做最小实验**：在 `ewe/ui` 的 `View` 上使用 `testID="session-count"`，验证经[属性透传](../../crates/ewe-shell/sdk/ui/primitives.tsx)后能否定位唯一的真实文本、尺寸和可见性。用实际 Web 构建测试数据更新、隐藏、重复标识和空列表。不得以模板源码或业务内存作为输出断言。
2. **无 `dev` 特性时**：预览帧内的受限适配器按 `testID` 查询实际渲染节点、文本、角色、禁用状态与几何；父窗口不能直接读取不透明来源 iframe 的 DOM。父级独立验证槽位是否可见。返回 `evidenceSource=frame_dom`，标明与候选共享环境，不作为安全授权证明。
3. **需要 NSH 测试模型时**：增加单独的开发 WASM 特性透传 `nsh-platform-web/dev`，让[运行时构建器](../../crates/ewe-platform/src/web/runtime_builder.rs)显式选择开发产物。缓存键区分 NSH 版本、特性、构建模式，JS 与 WASM 同版本，绝不覆盖生产包。仅对新预览 Player 在加载候选前探测 `takesTests`，验证协议后调用 `testStart/testSetup` 并使用受限的 `testStep` 映射。无支持则退回可验证的方式或报告缺失。
4. **独立证据**：真实浏览器集成测试从预览外独立定位 frame、读取可见文本、执行用户级操作并截取面板。原生端评估可访问性树和系统测试驱动。无法读取时返回 `needs_review` 或 `unsupported`，不制造成功回执。不要假定所有 NSH 控件都是 DOM 文本。

### 8.2 查询、操作与截图

- `ui tree/get` 返回限定范围的角色、`testId`、文本、可交互性和尺寸。目标缺失或同一 `testId` 重复时明确失败；禁止任意脚本、任意 CSS 表达式或跨预览选择。屏蔽密码和敏感输入。`visible` 至少要求有效挂载、非隐藏、尺寸非零、与当前预览视口相交。
- `ui click/input/scroll/wait` 只接受预览 ID、稳定标识、受限动作及参数。优先平台测试驱动；等待可见、可用或目标值，使用单调时钟截止时间，不用固定延时当作渲染完成。每次动作前后复核 `loadId`。首次不开放坐标点击和真实用户窗口操作。
- 截图由获准的外部浏览器驱动或原生捕获适配器按目标区域裁剪；不把其他窗口、聊天、终端或系统桌面拍入。仅保存到私有缓存并关联 `runId/revision`，退出预览或到期清理，禁止调用者指定任意文件路径。没有驱动时报告 `unsupported`。视觉可读性无法自动判定时交给用户。

### 8.3 首个内置验收场景

由宿主保存固定的 `session-count-reactivity`，本次草稿不可改写这份场景。首版用 Rust 内置数据和枚举步骤即可，不设计任意执行的测试语言。

| 步骤 | 动作 | 必须获得的证据 |
|---|---|---|
| 1 | 加载已检查的候选，初始两个会话 | 目标 `revision/loadId` 已挂载；右栏可见；唯一 `session-count` 显示“会话 2” |
| 2 | 在同一实例注入三个会话 | 不重载，实际文本变为“会话 3” |
| 3 | 注入空列表 | 同一实例显示“会话 0”，没有运行异常 |
| 4 | 切换亮暗主题 | 内容仍可见；无法证明配色可读时附裁剪图并交用户确认 |
| 5 | 关闭预览或请求用户保留 | 原生产会话和布局未被候选改写；保留后另做正式复核 |

建议挂载超时 10 秒、单步 3 秒、整轮 30 秒；运行时资源仍在准备时先返回 `runtime_not_ready`，不把等待下载当作 Mod 故障。以下是应能发现的典型错误：

```json
{
  "runId":"v8","previewId":"p7","revision":"r15","loadId":"l3","platform":"web",
  "status":"failed",
  "checks":[
    {"name":"mount","status":"passed","source":"host_receipt"},
    {"name":"initial","status":"passed","observed":"会话 2","source":"browser"},
    {"name":"reactive_update","status":"failed","fixtureSeq":2,"expected":"会话 3","observed":"会话 2","source":"browser"}
  ]
}
```

预期更新没有发生但能稳定读取相反的值，记 `failed`；完全无观测结果记 `timeout`。其他终态为 `passed`、`unsupported`、`needs_review`、`stale`。任何必测项未通过都不能自动判定整体通过。只有预先指定的视觉检查可由用户独立确认，报告保留人工记录，不改写自动化结果。旧版本、其他窗口或其他平台的通过结果不能复用。

## 9. 正式启用与失败恢复

### 9.1 信任边界与前置门槛

预览成功不代表可安全安装。展示新增文件、布局差异、声明权限、**正式运行时实际可见数据**、目标实例、未验证项和复核方式。当前生产 Mod 可能收到多域广播，不能只展示 `capabilities.host` 就声称只有会话数量权限。正式接入前须对新增 Mod 的查询响应与事件投递实施一致的数据范围限制；若无法满足已承诺的限制，不允许启用。在统计场景只提供计数所需的脱敏会话投影，验证 `agent.sessions().length` 与实际一致，不投递正文、项目、终端或审批。

用户确认绑定本次候选摘要、权限、基线和验收结果。取得配置根写锁后复核草稿、快照、产物、SDK、目标布局和槽位，目标目录及布局名称必须仍不存在；变化返回 `base_changed`，不得自动合并或重用旧批准。生产重新构建时必须使用获准的输入和相同构建约束，核对可执行内容与权限；无法确认一致时重新预览。

### 9.2 新增式发布顺序

```text
用户确认 → 重新校验 → 准备文件 → 发布新 Mod → 确认注册成功
        → 发布派生布局 → 切换 → 目标窗口复核 → 完成
```

1. 在目标文件系统上、正式监听器忽略的暂存目录准备完整文件。写入私有 `activation.json`，记录操作 ID、配置根、原布局、候选摘要、新路径与内容摘要、阶段及创建归属。关键动作前先记录意图，完成后记结果，使用同目录临时文件、落盘和原子替换。
2. 逐项使用不覆盖目标的发布原语，先完整发布新 Mod，显式请求目标注册表构建或加载并等待匹配版本。再发布派生布局、重新解析，确认引用可用后调用 `layout.switch`。Watcher 重复通知按版本归并，不依赖文件通知的先后顺序。
3. 复核正式 `viewId`、实际挂载版本、有效可见性、无关联运行错误和原活动会话未被此次操作改变。成功后标记完成，释放锁，移除未决记录。重开后新布局应**可选用**；当前引擎启动优先 `main`，本计划不承诺自动记住新布局。
4. 失败时仅在仍选中本次派生布局时切回原布局；用户已另选时不抢回。先解除新布局引用，再清理能证明由本次创建、内容未变且无其他引用的文件。主动使注册表和内存布局失效，不依赖删除事件。归属、锁或引用不明时保留现场、报告 `recovery_required`，不删用户文件。

### 9.3 中断后的处理

两个文件系统路径不是一个原子事务。启动时在扫描用户布局和 Mod **之前**检查未决记录与写锁；有活跃写入者则等待或只报告忙，不并行恢复。恢复不复用旧页面授权，不自动打开未确认代码。

| 最后阶段 | 恢复动作 |
|---|---|
| 仅准备 | 清理确认归属的暂存文件；不动生产目录 |
| 仅发布 Mod | 核对摘要和引用，能证明未被使用才撤销，否则保留并提示 |
| 已写布局、切换中、等待正式复核 | 不把磁盘存在当作成功。隔离未确认布局，优先使用原有布局；核对后提供重新验证或撤销 |
| 已完成 | 只清理未决记录和临时制品，不删除正式文件 |
| 记录损坏、路径不匹配、文件被用户修改 | 不猜测、不覆盖，停止自动恢复，提供原布局与人工处理指引 |

首版“回退”仅针对新增 Mod 和派生布局，不承担任意副作用或业务数据回滚。启用后的用户主动撤销也先检查当前引用、内容和用户变更。

## 10. Agent、Skill 与开发者界面

- `AGENTS.md` 保留架构、权限约束、开发入口与 Skill 路由表。内置 Skill 拆分为 `mod-authoring`（选路与清单约束）、`ui-spec`（NSH + `ewe` SDK 编写规范）、`ui-inspect`（观测与证据验收）与 `mod-evolution`（独立扩展 `inspect → draft create → check → preview open → verify → 用户决定 → inspect` 闭环，最多自动修复两轮；授权不足、基线冲突或同一错误重复出现时提前停止）。修复策略是 Skill 策略，授权和隔离是宿主强制规则。
- 当前 [Agent 提示词装配](../../crates/ewe-core/src/agent.rs) 汇总 Project、Bot 和用户消息。只在已授权开发会话提供短索引、实际可读的 Skill 与 SDK 路径及目标信息；不假设 ACP 自动读取 `defaults/`。安装时提供与宿主版本匹配的只读资源，不能覆盖用户项目的 `AGENTS.md`。不支持原生 Skill 发现时由文件工具按需读取。
- 后续 MCP 仅适配相同的操作、错误和授权；不复制构建或验证逻辑。DevTools Frame 可提供 Runtime、Mods、Layout、Console、Preview、Tests 等只读视图，授权与确认仍由可信宿主处理。DevTools UI 损坏不能妨碍本机 CLI 诊断。

### 10.1 端到端示例（拟议）

假设宿主已经开启开发模式，用户已将 CLI 配对到唯一目标 `web-1`，下面 ID 来自上一步响应，不是固定值。首次使用多实例时显式传 `--instance` 与 `--view`。

```bash
ewe dev instances --json
ewe dev inspect --block toolbox --json
ewe dev capabilities --json
ewe dev draft create --mod session-stats --block toolbox --json
# Agent 仅写返回的 work 目录，使用 SDK 和 testID 实现会话计数。
ewe dev check --draft d42 --json
ewe dev preview open --draft d42 --revision r15 --json
ewe dev preview status --preview p7 --json
ewe dev verify --preview p7 --json
# 若失败，检查诊断，编辑草稿；重新 check 后使用新的 revision 和 previewId。
ewe dev diagnostics --mod session-stats --json
# 若通过，用户在可信外壳中保留并切换。Agent 只复核结果。
ewe dev inspect --block toolbox --json
```

用户选择丢弃时执行 `ewe dev draft discard --draft d42`。只有正式实例复核成功才能说“已上线”；此前应分别报告“已构建”“已预览”“待人工确认”。

## 11. 实施顺序与验收门槛

| 里程碑 | 对应 P1 | 开发范围 | 可独立验收的结果 |
|---|---|---|---|
| M1 只读自省 | P1a | CLI 快速入口、实例发现、IPC 授权、构建/挂载回执、三层布局、诊断 | 无实例时无副作用；旧帧迟到不覆盖新帧；编译失败能区分旧实例仍在或已卸载；关闭开发模式不采集 |
| M2 草稿与检查 | P1b | Skill 发现、基线、快照、权限和实际打包、事件摘要 | 同名并发构建不串包；无效入口、TSX、越权、非法布局均有定位，生产目录零变更 |
| M3 隔离预览 | P1b | 专用 Web 通道、独立 iframe、夹具查询与推送、预览清理 | 真实宿主和模拟数据不混用，预览异常或关闭不改变正式会话；无法保证隔离时拒绝运行 |
| M4 行为验证 | P1c | `testID` 实验、结果提取、固定场景、按能力接入 NSH 测试与裁剪截图 | 同一实例 `2 → 3 → 0` 通过；固定数字、隐藏节点、重挂、超时和旧版本都不能误报通过 |
| M5 确认与启用 | P1c | 正式数据投递限制、受信任差异确认、发布日志、正式复核、回退 | 预览不能批准自身；冲突不覆盖；每个写入阶段中断均可重开原界面；启用后新布局可选 |
| M6 平台扩展 | P1d | macOS 原生槽位、Windows 实际挂载、平台自动化；按需补 MCP、可视化工具、项目来源 | 各平台分别提供真实证据；不支持的操作明确降级。项目来源必须另行取得信任 |

### 11.1 测试分层

- **Rust 单元测试**：状态归并、过期回执、授权过期、诊断游标缺口、路径与名称、候选绑定、权限比较、布局派生、验收状态聚合。控制时钟，不依赖任意休眠。
- **真实进程 IPC 测试**：临时 XDG 根目录下启动两个宿主；校验错误实例、用户拒绝、撤销、断开、超限消息和操作重试。无实例调用 `ewe dev` 不创建配置、不连接 Worker。跨平台分别检查 socket / Named Pipe 权限。
- **浏览器集成测试**：使用实际 NSH WASM、正式聊天页面和独立候选。夹具与真实会话放不同哨兵值，断言候选未收到真实数据，正式界面未被夹具污染；测试挂载错误、迟到首读、双窗口、主题、不可见、重复 `testID` 和测试能力缺失。不得只验证模拟回执。
- **恢复与竞争测试**：在发布 Mod、发布布局、切换、复核各阶段终止宿主；并发修改原布局、派生文件或切换页面；验证不覆盖、不误删、不重复安装。实机验证 macOS、Windows；Web 通过不替代原生测试。

### 11.2 实施后的基础回归命令

```bash
cargo fmt --all -- --check
cargo test -p ewe-core -p ewe-shell
cargo test -p ewe-platform --features web
cargo test -p ewe --no-default-features --features web
# 在对应原生平台验证桌面构建与挂载
cargo check -p ewe --no-default-features --features desktop
```

还须单独跑真实浏览器、故障注入和平台进程测试；上述 Cargo 命令不能替代 UI 验收。

### 11.3 第一批技术验证与退路

| 在何时回答 | 实验 | 若不成立 |
|---|---|---|
| M1 前 | 在真实 `nsh-platform-web` 上验证 `testID`、可见文本、加载代次；记录 `takesTests` 和实际 WASM 特性 | 先做只读自省；用独立浏览器或人工确认，不依赖假想的渲染 API |
| M2 前 | 确认选定 ACP 后端可限定草稿写入、只读 SDK 和安全授权传递 | 改为人工运行 CLI、审查补丁，不授予自动写入与启用 |
| M3 前 | 验证预览资源策略、事件隔离和运行时能否共存 | 禁止不受信代码预览；需要时改用隔离浏览器进程 |
| M5 前 | 验证正式快照裁剪、用户确认来源、无覆盖发布和恢复行为 | 只交付隔离预览与变更摘要，不允许正式启用 |

### 11.4 当前任务清单

#### 已完成基线（M1–M6 核心主干）
- [x] **M1 只读自省**：`ewe dev` 快速 CLI、Unix 私有 socket 发现与配对、宿主终端确认与撤销、`inspect` / `capabilities` / `layout tree` / `mods` / `diagnostics` / `events`、三层布局与编译失败保留旧帧观测。
- [x] **M2 草稿与检查**：隔离草稿目录、防链接/越界快照、权限白名单、内存派生布局校验、独立暂存真实打包、BLAKE3 候选绑定、操作 ID 去重与 `ewe-mod-development` Skill。
- [x] **M3 隔离预览与夹具**：Web 定向预览通道、独立 `sandbox="allow-scripts"` iframe、模拟 `AgentState`/`Theme` 白名单与 `two-sessions` / `three-sessions` / `empty-sessions` / `theme-*` 夹具。
- [x] **M4 行为验收（`frame_dom`）**：`ui tree` / `ui get` / `ui click|input|scroll|wait`、`session-count-reactivity` 固定场景（`2 → 3 → 0` + 亮暗主题 + 生产会话未改写）。
- [x] **M5 受信任启用与恢复**：脱敏会话计数投影、宿主终端 `activate` / `reject` / `rollback`、`ConfigLock` 文件锁、`activation.json` 预写日志、不覆盖发布、正式复核与崩溃恢复。
- [x] **M6 桌面观测、MCP 与只读面板**：`SharedDevTools`（Desktop + Web 共享）、`DesktopModRegistry` 构建观测、`desktop/bridge` 调用观测、macOS 先建后换槽位回执、Windows `host.mod_slot` 槽位实现、`ewe dev mcp` stdio 适配器、只读可视化面板 `frame/devtools`。

#### 后续任务（按实施优先级排序）

**Phase A：独立无头预览与 Rust CDP 截图闭环**
- [x] **A1. Rust 轻量 CDP 客户端（`crates/ewe-devtools/src/headless/cdp.rs`）**：复用 `tokio-tungstenite` 实现浏览器自动探测（含 `EWE_CHROMIUM`）、懒启动与进程组回收、独立 `BrowserContext`、受限命令封装与全链路超时控制；显式识别受管浏览器禁调试错误。
- [x] **A2. 独立无头预览路由（`/__dev/preview.html` + 一次性 Ticket）**：解耦生产 Web 标签页，不传递正式 Web Token / Cookie；在 CDP 层启用 `Fetch.enable` 仅放行当前端口静态运行时与目标候选 bundle，阻断外网与生产业务接口；检查 Web 运行时就绪并返回 `runtime_not_ready`。
- [x] **A3. 补齐 `dev.ui.capture` 裁剪截图与制品生命周期**：配对增加 `capture` scope，按预览容器 `clip` 裁剪并限制最大像素数，写入 `<cache_dir>/devtools/artifacts/` 返回 `artifactId` + 尺寸 + 摘要；新增只读制品读取接口（CLI / MCP 受限输出），预览关闭或过期自动清理。
- [x] **A4. 独立浏览器验证证据（`verify.rs`）**：`verify_run` 优先使用无头 CDP 产出 `evidenceSource=browser` 断言、捕获浏览器 console/runtime 异常并附亮/暗主题裁剪图 `artifactId`；无可用浏览器时明确降级为 `frame_dom` 并保留 `unverified` 项。

**Phase B：桌面端统一闭环与原生复核**
- [x] **B1. 桌面内置 loopback 预览服务**：`ewe --devtools` 未显式指定 `--web-addr` 时可按需自动绑定 `127.0.0.1:0`（带随机内部鉴权）挂载到共享 `SharedDevTools`，让桌面宿主也能直接跑 Web 草稿检查与无头预览验收。
- [x] **B2. 桌面正式启用与原生复核（`activation.rs`）**：扩展启用事务支持桌面目标——发布新 Mod 后触发 `DesktopModRegistry::rebuild_one()` 签出 `.nshpkg`，切换派生布局后复核桌面 `viewId` 的挂载/可见/无错误回执，失败按同一事务日志回退。
- [ ] **B3. 实机验证 macOS 与 Windows 原生槽位**：**macOS 已验证**：`slot_macos.rs` 原生槽位挂载确认与可见性/几何、`frame/devtools` 原生弹层挂载、本机 Unix socket IPC 配对及原生启用复核与回退；期间修复原生槽位几何/可见性刷新、首帧 `host.call` 登记顺序与 FSEvents 路径规范化热重载问题。**剩余待实机**：真实 Windows 环境验证 `slot_windows.rs`、Named Pipe 与原生启用回退流程。

**Phase C：跨平台传输与安全边界收口**
- [x] **C1. Windows 本机 IPC 与文件安全原语**：在 `crates/ewe-devtools/src/inspect_socket.rs` 实现仅当前用户 SID DACL 且拒绝远程连接的 Named Pipe；在 `drafts/files.rs` 与 `activation.rs` 补齐 Win32 重解析点拒绝（`FILE_FLAG_OPEN_REPARSE_POINT`）和独占锁（`LockFileEx`），解除 `#[cfg(unix)]` 门控。
- [x] **C2. Agent 独立授权句柄与提示词按需装配**：将 `ewe dev mcp` / Agent 会话授权与人类 CLI 凭据分离（仅受控会话句柄传递短期权限，不共享人类 token 文件）；在 `crates/ewe-core/src/agent.rs` 仅对已授权开发会话注入 Skill/SDK 路径与目标提示。

**Phase D：按需增强（不阻塞主闭环）**
- [x] **D1. 桌面内嵌 WebView 实时预览弹窗（可选）**：仅当需要留在桌面窗口内人工交互审阅预览时，借 `WKWebView`/`WebView2` 加载 `/__dev/preview.html`（不承载自动化与截图）。
- [ ] **D2. 项目级 `.ewe/` 来源与首次信任确认**：支持仓库级扩展发现与独立信任授权，未获明确信任前不执行项目代码，不覆盖个人配置。
- [ ] **D3. 真机/真实浏览器回归补全**：补充 CDP 断网拦截、截图裁剪与尺寸上限、僵尸浏览器回收、桌面启用中断恢复及 `--dev-defaults` 浏览器回归测试。
