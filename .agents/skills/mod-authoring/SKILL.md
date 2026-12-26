---
name: mod-authoring
description: 在 ewe 中选路并编写单树 Extension、Frame、主应用或布局改动（区分仓库默认工作台热加载与独立扩展草稿）。新建或修改面板、Frame、布局或 extension.json 前读取；仅微调单个 TSX 组件可直接读 ui-spec。
---

# ewe 扩展与默认工作台开发

## 1. 先选对路径

| 场景 | 正确做法 | 禁止事项 |
|---|---|---|
| 改进默认工作台（顶栏、聊天、会话列表、左右侧栏、设置、搜索、命令面板、布局、主题、快捷键） | 直接修改当前 Git 工作树的 `defaults/`；非 Release 构建启动桌面（`cargo run`）或 Web（`cargo run --no-default-features --features web -- web`）默认已开启 `--dev-defaults`（数据/状态隔离在 `target/ewe-dev/`、默认接入真实 Sheepcote Bridge，离线示例会话追加 `--mock`）观察热加载 | 不要执行 `draft create`、不要另建独立扩展、不要覆盖用户 XDG 配置 |
| 用户明确要求新增独立扩展 | 按 [mod-evolution](../mod-evolution/SKILL.md) 走隔离草稿闭环（非 Release 构建需加 `--no-dev-defaults --devtools`，默认隔离在 `target/ewe-dev/config`，加 `--xdg` 回退真实 XDG），只编辑宿主返回的 `workDir` | 不要改 `defaults/`、用户 `extensions/`、`layouts/`、`frame/` 或自动生成的 `ewe.d.ts` |

## 2. 仓库目录映射

- `defaults/app/`：单树主应用与统一融合顶栏（`index.tsx`、`chrome.tsx`、`web.tsx`、`desktop.tsx`），随二进制分发，不复制到用户配置目录。
- `defaults/layouts/main.json`：窗口树结构（`row`、`column`、`stack`、`panel_slot`、`block`）与槽位映射（槽位使用 `"extension": "<key>"`，兼容历史 `"mod"` 字段）；动界面前先确认目标槽位。
- `defaults/extensions/<name>/`：每个 UI 面板扩展一个目录，包含 `extension.json` 与入口 `index.tsx`（`export default` 响应式组件，禁止调用 `mount()`）。
- `defaults/frame/<screen>/`：跨布局框架扩展（`search`、`palette`、`settings`、`devtools`、`panel-launcher`），包含 `extension.json` 与 `index.tsx`，由宿主启动同步，不要直接改运行时重建的副本。
- `defaults/themes/`、`defaults/settings.json`、`defaults/keys.json`：主题、默认设置与快捷键映射。
- `defaults/ewe.d.ts`：宿主生成的 SDK 类型声明，请勿手动编辑（修改 SDK 请改 `crates/ewe-shell/sdk/` 与 `crates/ewe-shell/src/mods/sdk/runtime.rs`）。

## 3. 清单、组件与安全硬约束

- 扩展仅支持纯 TSX/JS 与静态资源，不支持 `Cargo.toml` 或 Rust 代码，禁止动态 `import()`、跨扩展 `@ewe-ext/*` 与父目录越界导入。
- 入口文件必须通过 `export default` 导出组件（可选 `export function setup()`），禁止调用 `mount()`。
- 清单使用 `extension.json`（不再维护旧 `mod.json` 方法级白名单）：进入工作台的扩展以共享运行时完整业务权限（`ewe.extension.full-business.v1`）运行，须经用户明确批准；未验证草稿只在隔离预览页 `/__dev/preview.html`（Preview Harness）中以合成夹具运行。
- 独立草稿工作区只接受模板允许的普通文件（`extension.json` ≤ 16 KiB、`index.tsx` ≤ 256 KiB），禁止新增其他文件、符号链接、越界路径或擅改模板的 `id` / `version` / `entry`。
- 用户的旧 `~/.config/ewe/mods/` 与工作区 `.ewe/mods/` 只读保留不删除；工作区 `.ewe/extensions/` 需重新信任，不继承旧 `mods` 授权。

## 4. 下一步

- 编写或改动 TSX 组件前，读 [ui-spec](../ui-spec/SKILL.md)。
- 改动完成后，按 [ui-inspect](../ui-inspect/SKILL.md) 获取真实观测与验证证据。
- 独立扩展的完整授权、预览、提案与复核流程见 [mod-evolution](../mod-evolution/SKILL.md)。
