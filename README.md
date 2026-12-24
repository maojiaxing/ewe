# ewe (`/juː/`) — Your Personal Shell

ewe 是基于 `longbridge/nsh 0.10.1` 的跨平台个人工作台与 Mod 宿主，面向 macOS、Windows 和 Web，通过 `ewe-bridges` 对接 `sheepcote` 等后端系统。

## Workspace 架构（3 核心 Crate + 薄双端适配）

1. **`crates/ewe-core`（业务领域核心 + 宿主能力总线）**
   - `host.rs`：去中心化 `HostModule` 与唯一 `HostRegistry`（Desktop 与 Web 共享同一套 `v1.*` 分发总线，零重复路由）。
   - `bridge.rs`：后端无关的 `Bridge` trait、`DomainEvent`、`TerminalStatus`、`AgentTurnState` 与 `TurnControlDecision`。
   - `snapshot.rs` & `copy_store.rs`：**`LiveSnapshotStore`** 按需脏检测与 **`COPY_SEQ`** 副本存储隔离（`store-<hash>.json` + `CopyCommandRouter`）。
   - `project.rs` / `bot.rs` / `terminal.rs` / `agent.rs`：核心业务域（Projects、`@tag` Bots、终端会话、Agent 对话与权限审批状态机）。
2. **`crates/ewe-shell`（跨端统一 UI 壳层，Desktop & Web 复用）**
   - `paths.rs`：遵循 XDG Base Directory 规范的目录体系（`$XDG_CONFIG_HOME/ewe`、`$XDG_DATA_HOME/ewe`、`$XDG_STATE_HOME/ewe`、`$XDG_CACHE_HOME/ewe`）与默认配置种子初始化。
   - `layout.rs` / `theme.rs` / `keys.rs`：声明式布局树（`PaneFrame`、XDG state 调和、`options/set`、`last_good` 回滚）、`light` / `night` 双主题与 23 个语义 Token 自动推导、统一 `keys.json` 快捷键绑定。
   - `mods/`：`installed.json` 指纹同步、`frame/` 强制重建、`ModInstancePool` 保活池、跨端 Mod 编译与权限审计（默认 `bundler` 输出 JS bundle，桌面端可选 `nshpkg` 签包）。
   - `engine.rs` & `module.rs`：`ShellEngine` 与 `ShellModule`（将全部 UI 壳层能力注册到 `HostRegistry`）。
3. **`crates/ewe-bridges`（可插拔外部系统桥接层）**
   - `feature = "sheepcote"`：`sheepcote` OpenRPC（Channel 0 + 15s 心跳）与 `Ch >= 1` 帧化二进制流桥接，实现 `ewe_core::bridge::Bridge` 与 `SheepcoteModule`。
4. **根包 `ewe`（薄组装层 + 双端适配）**
   - `src/bootstrap.rs`：统一装配 `ewe-core`、`ewe-shell`、`ewe-bridges` 与 `HostRegistry`。
   - `src/desktop/`（`feature = "desktop"`）：NSH 原生布局渲染、macOS/Windows 槽位与 `HostChannel <-> HostRegistry` 桥接。
   - `src/web/`（`feature = "web"`）：Axum HTTP/WS 协议适配（控制面委派 `HostRegistry`）+ 编译期内嵌 `assets/web/`（支持 `--web-dir` 覆盖热调试）。
   - `defaults/mods/*`（`navigator`、`conversation`、`toolbox`）与 `defaults/frame/*`（`search`、`palette`、`settings`、`devtools`）。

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
# 打开页面后，在另一终端检查已有的聊天区域
target/debug/ewe dev instances --json
target/debug/ewe dev pair --block conversation --scope inspect --json
# 在启动宿主的终端核对并确认配对码
target/debug/ewe dev inspect --block conversation --json
```

`--dev-defaults` 已开启 DevTools（桌面未指定 `--web-addr` 时不常驻 Web 服务，仅在无头预览/验收时按需拉起独立 `_dev-preview` 子进程）。确认 `instances` 的 `mode` 和 `inspect` 的 `mod.source` 是 `defaults`。直接编辑当前 Git 工作区的 `defaults/mods/`、`defaults/frame/`、`defaults/layouts/`、主题或快捷键；保存后检查新版本、页面表现和 `git diff -- defaults`。其他工作树可通过 `--defaults-dir /path/to/defaults` 指定。

非 Release 构建默认把配置/数据/状态隔离在 `target/ewe-dev/`（复用 XDG `cache_dir` 以保留 `nsh-web` 运行时缓存），并保持 Sheepcote Bridge 可用；追加 `--mock` 可切换为离线临时目录与示例会话；追加 `--no-dev-defaults` 可测试用户配置同步或独立扩展草稿（追加 `--xdg` 使用真实 XDG 目录）。宿主不向 `defaults/` 源码目录同步文件或保存设置，拒绝布局写入和独立草稿授权。源码编辑本身会保留并热加载，**只用于可信源码，不是执行陌生代码的沙箱**。Release 构建仍默认使用用户 XDG 配置且关闭 DevTools。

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

## Web DevTools：隔离草稿与检查（M2）

仅支持默认 `main` 布局未定制的 `toolbox`。先按上面的方式启动宿主、打开页面，在另一终端申请包含草稿操作的新授权：

```bash
ewe dev pair --block toolbox --scope inspect,draft --json
# 在宿主终端核对并确认，随后创建独立草稿
ewe dev draft create --mod session-stats --block toolbox --json
# 用返回的 draftId 替换 D；只在 workDir 内编辑 index.tsx
ewe dev check --draft D --json
ewe dev draft status --draft D --json
# 确认不再需要草稿及其候选时才执行
ewe dev draft discard --draft D --json
```

- 创建返回 `workDir`、只读 `sdk` 和 [Skill](.agents/skills/mod-evolution/SKILL.md) 路径（编译期内嵌进可执行文件，运行时同目录落盘 `mod-authoring`、`ui-spec`、`ui-inspect`）。模板只允许 `mod.json` 和 `index.tsx`，不支持安装包或外部资源。检查使用现有 Web 运行时文件，不自动触发运行时下载。
- `checked` 仅表示已生成隔离的源码、派生布局、权限与真实 bundle 快照，**未做 TS 类型检查、未运行、未发布**。检查失败返回 `failed` 和诊断（退出码 1）；输入、基线或候选变化后 `status` 报 `stale`（退出码 4）。每次新检查会清除上一次候选，成功才生成新 `revision`。布局基线变化需要重新创建草稿。
- M3 预览能力当前标记为 `unsupported`，夹具接口尚未实现：同页 sandbox iframe 不能提供候选代码所需的网络、导航及 CPU / 内存隔离。真实 NSH + Chromium 的 M2 回归不是预览验收证据；不要将候选复制到正式 Mod 目录运行。
- 同一授权中，创建、检查和丢弃按 `--operation-id` 去重。超时先查询状态，不要直接重放。页面重连、过期、撤销、重新配对或宿主退出后，旧草稿不自动接管；磁盘文件保留在 `<state>/devtools/drafts/` 和 `<cache>/devtools/candidates/`。如需通过 CLI 清理，请在授权仍有效时丢弃。
- 当前只开放人工调用和补丁审阅。不要把宽权限 Shell 当成草稿沙箱；也不要将候选复制进实际 Mod 监听目录来代替预览。
