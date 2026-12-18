# ewe 默认工作台开发指引

本指南适用于 ewe 默认工作台。下列路径相对于本文件所在目录。优先复用已有组件和布局，修改前先确认实际生效的文件及用户授权范围。

## 按用户需求定位源码

| 需求 | 先读 |
|---|---|
| 聊天消息、工具活动、输入框 | `mods/chatbox/message-row.tsx`、`activity.tsx`、`composer.tsx`；状态见同目录 `store.ts` |
| 会话列表、左栏与右栏 | `mods/sidebar/session-rail.tsx`、`mods/sidebar/index.tsx`、`mods/right-sidebar/index.tsx` |
| 设置、搜索、命令面板 | `frame/settings/`、`frame/search/`、`frame/palette/` 的 `index.tsx` |
| 布局、主题、默认设置、快捷键 | `layouts/main.json`、`themes/`、`settings.json`、`keys.json` |

## 确认目标与验证界面

- 随应用提供的默认文件不一定是正在使用的副本。不要覆盖用户定制，也不要直接修改启动时重建的 Frame 副本或自动生成的 SDK 声明。
- 若已启用 DevTools，由用户在本机确认配对并提供检查结果。多实例或多页面时明确选择目标，不读取或传递配对凭据。以 `ewe dev inspect --block chatbox --json` 为例，`mod.path` 是目标组件目录，`paths.config`、`paths.mods`、`paths.frame`、`paths.sdk` 分别指向配置、面板、框架界面和类型声明。
- `layout.authored` 和 `layout.effective` 分别表示声明布局、应用交互状态后的布局；`layout.rendered` 来自页面回执。编译失败时旧界面可能仍在显示，核对 `latestAttempt`、`builtRevision` 和 `instance.mountedRevision`。
- 在实际页面重现用户操作。右栏默认隐藏，需展开后验证；修改 Frame 时打开对应弹层。挂载成功不等于行为正确。

## 独立扩展（按需）
- 仅在明确要求独立扩展时使用 [ewe-mod-development](skills/ewe-mod-development/SKILL.md)：由用户在本机另行授权 `inspect,draft`，按 `draft create → check → draft status` 准备右栏统计 Mod。只在获准的 `workDir` 编辑，未隔离的 Agent 只提供补丁。`checked` 不是预览或上线，不得自动写入正式配置。

## 目录规范
- `layouts/<name>.json`：声明窗口树结构（`row`、`column`、`stack`、`block`）。
- `mods/<name>/`：每个 UI 面板一个目录，包含 `mod.json` 与入口文件 `index.tsx`（或 `index.ts`）。
- `keys.json`：将快捷键映射到命名命令。
- `ewe.d.ts`：宿主内置 `ewe` SDK 模块的类型声明（自动同步，请勿手动编辑）。

## `ewe` SDK
在任意 Mod 中直接 `import` 后同步调用主题与公共组件：
```tsx
import { agent, theme, themeMeta } from "ewe";
import { Button, Input, Link, Select } from "ewe/ui";

const colors = theme(); // 23 个语义色 + ansi0..ansi15，随主题切换响应式更新
const sessions = agent.sessions(); // 响应式会话列表；或调用 agent.send / agent.steer / agent.setActive 等
```
Mod 和 Frame 从 `ewe/ui` 导入 `View`、`Image`、`Animated`、`createMotion`、`Easing`、`effect` 及已有的主题控件。SDK 负责主题适配，`Spinner` 等业务组件由各 Mod 组合实现。未封装的能力（如 `mount`、`signal`）仍从 `nsh` 导入。

## 可用宿主命令（通过 `host.call("v1.command.run", { name, args })` 调用）
- `layout.switch` `{ "name": "main" | "<custom>" }`：切换当前激活布局。
- `layout.toggle` `{ "id": "<node-id>" }`：切换指定布局节点的 `hidden` 状态（如 `sidebar`）。
- `stack.select` `{ "stackId": "<stack-id>", "blockId": "<child-id>" }`：切换 `stack` 节点当前显示的页签。
- `theme.toggle` `{}`：切换宿主亮/暗色主题并透传到所有活跃 Mod。
- `frame.open` / `frame.close` `{ "screen": "search" | "palette" | "settings" }`：打开或关闭跨布局框架界面。

## Agent 与业务域方法
- 推荐使用 `import { agent } from "ewe"`（或 `"ewe/agent"`）调用 Agent 能力（底层对应 `v1.agent.*` 权限，仍需在 `mod.json` 的 `capabilities.host` 中声明所需方法）。
- `v1.projects.*` / `v1.bots.*`：管理项目上下文与 `@bot` 角色。

## 沙箱与热重载规则
- 已加载布局热重载校验失败时保留旧布局。Web DevTools 模式下，已挂载的 Mod 在新版编译失败时保留旧帧；新页面无旧帧可用，换帧后挂载失败也不保证回退。不要将保存文件或编译通过当成已显示。
- Mod 仅支持纯 TSX/JS 与静态资源，不支持包含 `Cargo.toml` 或 Rust 代码；所有宿主调用必须在 `mod.json` 的 `capabilities.host` 中显式声明。
