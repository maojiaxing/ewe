# ewe (`/juː/`) — Your Personal Shell

ewe 是基于 `longbridge/nsh 0.11.0` 的跨平台个人工作台与单树扩展（Extensions）宿主，面向 macOS、Windows 和 Web，通过 `ewe-bridges` 对接 `sheepcote` 等后端系统。

## Workspace 架构（核心 Crate + 单一 VM 单渲染树双端适配）

1. **`crates/ewe-core`（业务领域核心 + 宿主能力总线）**
   - `host.rs`：去中心化 `HostModule` 与唯一 `HostRegistry`（Desktop 与 Web 共享同一套 `v1.*` 分发总线，零重复路由）。
   - `bridge.rs`：后端无关的 `Bridge` trait、`DomainEvent`、`TerminalStatus`、`AgentTurnState` 与 `TurnControlDecision`。
   - `snapshot.rs` & `copy_store.rs`：**`LiveSnapshotStore`** 按需脏检测与 **`COPY_SEQ`** 副本存储隔离（`store-<hash>.json` + `CopyCommandRouter`，保留历史 `mods-data/` 路径兼容）。
   - `project.rs` / `bot.rs` / `terminal.rs` / `agent.rs` / `trust.rs`：核心业务域（Projects、`@tag` Bots、终端会话、Agent 对话、权限审批状态机与工作区 `.ewe/extensions/` 独立信任校验）。
2. **`crates/ewe-shell`（跨端统一 UI 壳层，Desktop & Web 复用）**
   - `paths.rs`：遵循 XDG Base Directory 规范的目录体系（`$XDG_CONFIG_HOME/ewe`、`$XDG_DATA_HOME/ewe`、`$XDG_STATE_HOME/ewe`、`$XDG_CACHE_HOME/ewe`）与默认配置种子初始化。
   - `layout.rs` / `theme.rs` / `keys.rs`：声明式布局树（`PaneFrame`、XDG state 调和、`options/set`、`last_good` 回滚，兼容 `"extension"` 与历史 `"mod"` 字段）、`light` / `night` 双主题与 23 个语义 Token 自动推导、统一 `keys.json` 快捷键绑定。
   - `mods/`：`ExtensionBuilder` 共享运行时构建与 `SdkMode::Runtime` / `SdkMode::Shim` SDK、`.installed-extensions.json` 指纹同步、`ExtensionApprovalStore` 批准记录、`frame/` 强制重建、桌面 `.nshpkg` 签包与版本防回滚。
   - `engine.rs` & `module.rs`：`ShellEngine` 与 `ShellModule`（将全部 UI 壳层能力注册到 `HostRegistry`）。
3. **`crates/ewe-bridges`（可插拔外部系统桥接层）**
   - `feature = "sheepcote"`：`sheepcote` OpenRPC（Channel 0 + 15s 心跳）与 `Ch >= 1` 帧化二进制流桥接，实现 `ewe_core::bridge::Bridge` 与 `SheepcoteModule`。
4. **`crates/ewe-platform` & 根包 `ewe`（薄组装层 + 单一 VM 单渲染树双端宿主）**
   - `src/bootstrap.rs`：统一装配 `ewe-core`、`ewe-shell`、`ewe-bridges` 与 `HostRegistry`，优先执行崩溃事务恢复再同步 `defaults/extensions/`。
   - `crates/ewe-platform/src/desktop/host.rs`（`feature = "desktop"`）：桌面工作台宿主（单顶层 NSH Surface、单 QuickJS VM + 单 `HostChannel`），由 NSH 原生 `Extensions` 运行已签 `.nshpkg`；审批与隔离审阅窗口由按需拉起的 `ewe _trusted-ui` 子进程承载。
   - `crates/ewe-platform/src/web/host.rs`（`feature = "web"`）：Web 工作台宿主（薄顶层同源 `index.html`，持有 WS、`shell_nonce`、`#trusted-approval-bar` 与隔离预览停靠区 + 唯一全屏 `<iframe sandbox="allow-scripts" src="/app-frame.html">` 运行单 WASM `defaults/app` 与 Blob 扩展，无分槽 `iframe`）。
   - `defaults/app/`（单树主应用与统一顶栏）、`defaults/extensions/*`（9 个内置面板扩展）与 `defaults/frame/*`（5 个跨布局框架扩展：`devtools`、`palette`、`panel-launcher`、`search`、`settings`）。

## Sheepcote 本机节点

ewe 支持两种本机 Sheepcote 连接模式，可通过 `EWE_CONNECTION_MODE=auto|managed|embedded`（默认 `auto`）控制：

- **Mode A（外部受管 Supervisor，`managed`）**：连接本机独立安装的 Sheepcote Launcher（`sheepcote supervisor start`；系统级部署可设置 `SHEEPCOTE_INSTALL_MODE=system`）。
- **Mode B（内置嵌入式独立进程，`embedded`）**：通过 `EmbeddedSupervisor` 按需拉起 detached `ewe _run-worker` / `ewe _run-holder` 进程承载本机 Agent 与终端（正常退出 ewe 不强杀后台 Worker/Holder）。`auto` 模式下优先复用已运行的受管 Sheepcote，未检测到时自动回退至内置嵌入式 Worker/Holder。

只指定远端 `--cloud-url` 时不主动启动本地服务。

**旧版迁移**：若切换至独立托管的 Sheepcote Supervisor，请先结束或处理旧后台任务与终端，停止旧节点并备份旧目录（通常为 `$XDG_STATE_HOME/ewe/sheepcote`，默认 `~/.local/state/ewe/sheepcote`），核对 `sheepcote.toml` 中 `[worker].state_dir`、目录权限、沙箱白名单与节点凭据后手动启动 Supervisor。ewe 不自动搬迁数据，不再接受 `--worker-state-dir`。详见[集成与迁移说明](docs/designs/sheepcote_integration_design.md)。

## 快速使用

```bash
# 1. 运行核心与壳层单元测试
cargo test -p ewe-core -p ewe-shell

# 2. 启动桌面宿主（可选通过 --cloud-url 上云与 --web-addr 开启 Web）
cargo run -- --web-addr 127.0.0.1:8080

# 3. 以纯 Web 服务模式运行（`web` 默认已包含 `bridge-sheepcote` 与内嵌 assets/web 资源）
cargo run --no-default-features --features web -- web --addr 0.0.0.0:8080
```

## 开发默认界面（桌面与 Web）

在受信任的 ewe 仓库根目录运行非 Release（debug）构建时，默认自动开启 `--dev-defaults`（桌面与 Web 均支持）：

```bash
# 桌面宿主（直接热加载 ./defaults，数据/状态写入 target/ewe-dev/，默认连接 Sheepcote）
cargo run

# 纯 Web 宿主（离线示例会话可追加 --mock）
cargo run --no-default-features --features web -- web --dev-defaults --addr 127.0.0.1:8080
# 打开页面后，在另一终端检查已有的聊天区域并运行内置 CDP 主工作台自检（零外部脚本）
target/debug/ewe dev instances --json
target/debug/ewe dev pair --block conversation --scope inspect --json
# 在启动宿主的终端核对并确认配对码
target/debug/ewe dev inspect --block conversation --json
target/debug/ewe dev workbench check --json
# 若需读取自检截取的整页 PNG，可用返回的 artifactId 执行：
# target/debug/ewe dev artifact read --artifact <ARTIFACT_ID> --json
```

`--dev-defaults` 已开启 DevTools（桌面未指定 `--web-addr` 时不常驻 Web 服务，仅在无头预览/验收时按需拉起独立 `_dev-preview` 子进程）。确认 `instances` 的 `mode` 和 `inspect` 的 `mod.source` 是 `defaults`。直接编辑当前 Git 工作区的 `defaults/app/`、`defaults/extensions/`、`defaults/frame/`、`defaults/layouts/`、主题或快捷键；保存后检查新版本、页面表现和 `git diff -- defaults`。其他工作树可通过 `--defaults-dir /path/to/defaults` 指定。

非 Release 构建默认把配置/数据/状态隔离在 `target/ewe-dev/`（复用 XDG `cache_dir` 以保留 `nsh-web` 运行时缓存），并保持 Sheepcote Bridge 可用；追加 `--mock` 可切换为离线临时目录与示例会话；追加 `--no-dev-defaults` 可测试用户配置同步或独立扩展草稿（追加 `--xdg` 使用真实 XDG 目录）。宿主不向 `defaults/` 源码目录同步文件或保存设置，拒绝布局写入和独立草稿授权。源码编辑本身会保留并热加载，**只用于可信源码，不是执行陌生代码的沙箱**。Release 构建仍默认使用用户 XDG 配置且关闭 DevTools。

> **旧版 Mod 目录迁移说明**：升级到单树扩展架构后，新扩展同步至 `$XDG_CONFIG_HOME/ewe/extensions/`；原有的 `$XDG_CONFIG_HOME/ewe/mods/` 与项目 `.ewe/mods/` 保留在磁盘只读不删除也不自动加载，项目内 `.ewe/extensions/` 需重新信任（不继承旧 `.ewe/mods/` 授权）。

## Web DevTools：本机只读检查（Unix）

在交互终端启动 `ewe web --devtools --addr 127.0.0.1:8080`，打开对应页面。另开本机终端：

```bash
ewe dev instances --json
ewe dev pair --block toolbox --scope inspect --json
# 对照两个终端的校验码，在启动宿主的终端输入 allow <校验码> 或 deny <校验码>
ewe dev inspect --block toolbox --json
ewe dev capabilities --json
ewe dev layout tree --json
ewe dev mods list --json
ewe dev mods inspect toolbox --json
ewe dev diagnostics --mod toolbox --since 0 --json
ewe dev events --mod toolbox --since 0 --json  # 加 --follow 持续输出 NDJSON
ewe dev unpair --json
```

多实例或多页面时，使用 `ewe dev --instance ID --view ID …` 指定目标；页面控制台会显示 view ID。授权只覆盖该页面的一个槽位，30 分钟过期，重连后需重新配对。宿主终端输入 `revoke` 可撤销全部授权。没有交互终端时拒绝配对。凭据保存在当前用户的私有运行目录中，**不能隔离同账户下拥有任意 Shell 权限的程序**，请勿共享给 Agent。

`mod.sourceRevision`、`mod.builtRevision` 和 `mod.instance.mountedRevision` 分别表示观测到的源码、最近成功构建和该页面已确认挂载的版本。结合 `latestAttempt`、`instance.visible` 判断新版失败时是否仍显示旧版。未收到回执时不推断成功。详见[设计与当前限制](docs/designs/devtools_design.md)。

## Web DevTools：隔离草稿、预览与单树启用（M2–M5）

仅支持默认 `main` 布局未定制的 `workspace-side` / `toolbox`。先按上面的方式启动宿主（非 Release 构建加 `--no-dev-defaults --devtools`）、打开页面，在另一终端申请包含草稿与预览操作的新授权：

```bash
ewe dev pair --block toolbox --scope inspect,draft,preview --json
# 在宿主终端核对并确认，随后创建独立扩展草稿
ewe dev draft create --mod session-stats --block workspace-side --json
# 用返回的 draftId 替换 D；只在 workDir 内编辑 index.tsx（export default 响应式组件，禁止调用 mount()）
ewe dev check --draft D --json
ewe dev draft status --draft D --json
ewe dev preview open --draft D --revision <R> --json
ewe dev verify --preview <P> --json
ewe dev preview close --preview <P> --json
# 验收通过后提交启用提案，由宿主终端或顶层受信任审批栏人工确认
ewe dev activate request --draft D --revision <R> --json
# 确认不再需要草稿及其候选时才执行
ewe dev draft discard --draft D --json
```

- 创建返回 `workDir`、只读 `sdk` 和 [Skill](.agents/skills/mod-evolution/SKILL.md) 路径（编译期内嵌进可执行文件，运行时同目录落盘 `mod-authoring`、`ui-spec`、`ui-inspect`）。模板只允许 `extension.json` 和 `index.tsx`，不支持安装包或外部资源。检查使用现有 Web 运行时文件，不自动触发运行时下载。
- `checked` 表示已生成隔离的源码、派生布局与单树 `SdkMode::Shim` bundle 快照（**未做 TS 类型检查、未运行、未发布**）。隔离预览页 `/__dev/preview.html` 通过 `Preview Harness` 装载同一份 bundle 并仅注入合成夹具，不暴露生产业务通道。
- 正式启用前宿主会显式披露完整业务权限（`ewe.extension.full-business.v1`），仅在用户在宿主终端（`activate <CODE>`）或受信任壳层（Web 顶层 `#trusted-approval-bar` / Desktop `ewe _trusted-ui`）确认后才发布到 `extensions/<name>`、写入批准记录并完成热加载复核；失败或输入 `rollback` 时按事务日志回退清理。
- 同一授权中，创建、检查、预览、启用和丢弃按 `--operation-id` 去重。超时先查询状态，不要直接重放。页面重连、过期、撤销、重新配对或宿主退出后，旧草稿不自动接管；磁盘文件保留在 `<state>/devtools/drafts/` 和 `<cache>/devtools/candidates/`。如需通过 CLI 清理，请在授权仍有效时丢弃。
