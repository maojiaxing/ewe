# ewe 仓库开发指引

当前优先完善随 ewe 发布的默认工作台。用户要求改聊天、会话列表、侧栏、设置、搜索、布局或主题时，默认修改当前 Git 工作树中的已有实现，不另建独立 Mod，也不修改用户的 XDG 副本。

**凡涉及默认界面，动手前先读取 [defaults/AGENTS.md](defaults/AGENTS.md)。** 即使当前工作目录是仓库根目录、工具没有自动加载子目录指引，也要主动读取。下文路径均相对仓库根目录。

## 从哪里开始

- 界面与布局：先看 `defaults/layouts/main.json` 的槽位映射，再查 `defaults/app/`（单树主应用与顶栏）、`defaults/extensions/`（面板扩展）或 `defaults/frame/`（跨布局框架扩展）。默认界面开发不需要 `draft create`。
- 自进化协调角色：`.agents/bots/ewe.md` 定义硬只读的 `@ewe` Bot（只评估、选路、动态派发通用子 Agent 并验收，不亲自修改代码），启动时由宿主自动加载到 `BotStore` 供 Conversation `@ewe` 选择与提及。
- 多个界面共用的组件、主题与 Agent API：先查 `crates/ewe-shell/sdk/`。共享运行时与 Shim 注入逻辑在 `crates/ewe-shell/src/mods/sdk/runtime.rs`，声明生成逻辑在 `crates/ewe-shell/src/mods/sdk.rs`。
- 宿主能力：业务域在 `crates/ewe-core/`，布局与构建在 `crates/ewe-shell/`，平台适配在 `crates/ewe-platform/` 和 `assets/web/`，Sheepcote 接入在 `crates/ewe-bridges/`。现有 SDK 能满足需求时，不新增宿主接口。

## 默认界面源码开发模式（仅仓库开发）

从受信任的 ewe 工作树根目录启动桌面或 Web 宿主（非 Release 构建在检测到仓库 `defaults/` 时默认开启 `--dev-defaults`、DevTools 与 Sheepcote Bridge，数据/状态隔离到 `target/ewe-dev/`，缓存复用 XDG `cache_dir`）：

```bash
# 桌面宿主（默认已开启 --dev-defaults 与按需 _dev-preview 子进程）
cargo run
# 纯 Web 宿主（离线示例会话请追加 --mock）
cargo run --no-default-features --features web -- web --dev-defaults
```

- `--dev-defaults` 同时支持桌面端与 Web 端，直接只读监听当前工作树的 `defaults/`，并默认开启 DevTools 与真实 Sheepcote Bridge（不再污染个人 `~/.config/ewe`）。如需离线示例会话与临时状态，追加 `--mock`；如需测试用户配置同步或独立扩展草稿，追加 `--no-dev-defaults`（默认仍隔离在 `target/ewe-dev/config`，加 `--xdg` 回退真实 XDG 目录）。
- 桌面端开启 DevTools 且未指定 `--web-addr` 时，不会在启动时开启常驻 Web 服务，而是按需拉起独立 `_dev-preview` 子进程承载无头预览/验证并在空闲时回收。
- 通过[本机配对流程](README.md#开发默认界面当前优先unix-web)检查时，确认 `instances` 的 `mode=defaults`、`inspect` 的 `mod.source=defaults` 和 `mod.path` 指向目标工作树。不要读取配对凭据或替用户批准操作。
- 修改默认组件后可运行 `cargo test -p ewe-platform --features web compiles_all_shipped_mods_and_frames_for_web`。具备本机 Chromium 和 NSH 0.11.0 Web 运行时的 Linux 环境可用 `EWE_TEST_NSH=/path/to/nsh-web node tests/workbench-web.cjs` 与 `EWE_TEST_NSH=/path/to/nsh-web node tests/devtools-web.cjs --defaults`（零 Playwright/npm 依赖，直连原生 CDP）检查工作台渲染、热加载与 `--dev-defaults` 内置 CDP 主工作台自检（`ewe dev workbench check`）。`--mock` 示例数据不能证明真实 Agent 链路可用。

## 开发与验收

1. 先看 `git status --short`，保留已有修改。确认要改变的用户行为和验收条件。
2. 验证默认界面时使用上面的源码开发模式，按 `defaults/AGENTS.md` 核对实际行为。
3. 运行与修改相关的最小测试。Rust 核心和壳层用 `cargo test -p ewe-core -p ewe-shell`，Web 平台用 `cargo test -p ewe-platform --features web`。界面变化还要核对实际渲染与交互；若无法验证，说明未验证项。
4. 检查 `git diff` 和新增文件，报告变更与验证结果。未经用户要求，不提交、不发布、不覆盖个人配置。
