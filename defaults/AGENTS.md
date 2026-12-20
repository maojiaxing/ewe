# ewe 默认工作台开发指引

本指南适用于 ewe 默认工作台。下列路径相对于本文件所在目录。优先复用已有组件和布局，修改前先确认实际生效的文件及用户授权范围。

## 按用户需求定位源码

| 需求 | 先读 |
|---|---|
| 聊天消息、工具活动、输入框 | `mods/conversation/message-row.tsx`、`activity.tsx`、`composer.tsx`；状态见同目录 `store.ts` |
| 会话列表、左栏与右栏 | `mods/navigator/session-rail.tsx`、`mods/navigator/index.tsx`、`mods/toolbox/index.tsx`、`mods/tasks/index.tsx` |
| 设置、搜索、命令面板 | `frame/settings/`、`frame/search/`、`frame/palette/` 的 `index.tsx` |
| 布局、主题、默认设置、快捷键 | `layouts/main.json`、`layouts/studio.json`、`themes/`、`settings.json`、`keys.json` |

## 按需读取 Skill

| 任务 | Skill |
|---|---|
| 选路（默认工作台 vs 独立扩展）、目录与 `mod.json` 权限 | [mod-authoring](../.agents/skills/mod-authoring/SKILL.md) |
| 编写或评审 NSH + `ewe` SDK 界面代码（TSX、主题、响应式、`testID`） | [ui-spec](../.agents/skills/ui-spec/SKILL.md) |
| 用真实证据观测与核验界面（`inspect`、诊断、夹具、`verify`、截图） | [ui-inspect](../.agents/skills/ui-inspect/SKILL.md) |
| 仅用户明确要求独立扩展时：隔离草稿 → 预览 → 提案启用与复核 | [mod-evolution](../.agents/skills/mod-evolution/SKILL.md) |

## 确认目标与验证界面

- 随应用提供的默认文件不一定是正在使用的副本。不要覆盖用户定制，也不要直接修改启动时重建的 Frame 副本或自动生成的 SDK 声明。
- 若已启用 DevTools，已授权 Agent 会话使用 MCP 会话句柄（`ewe_dev_*`），人类终端按本机配对提供检查结果；多实例或多页面明确选择目标，不读取或传递配对凭据。
- 具体观测与验收纪律（五类事实、三层布局、隔离预览夹具与 `unverified` 汇报）见 [ui-inspect](../.agents/skills/ui-inspect/SKILL.md)；独立扩展只在获准的 `workDir` 编辑，不得自动写入正式配置，见 [mod-evolution](../.agents/skills/mod-evolution/SKILL.md)。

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
- `layout.switch` `{ "name": "main" | "studio" | "<custom>" }`：切换当前激活布局。
- `layout.toggle_between` `{ "layouts": ["main", "studio"] }`：在给定布局列表中顺序往返切换（默认绑定 `mod+shift+l`）。
- `layout.toggle` `{ "id": "<node-id>" }`：切换指定布局节点的 `hidden` 状态（如 `navigator`、`toolbox`）。
- `layout.resize` `{ "id": "<node-id>", "px": <number> }`：调整指定布局节点的像素宽/高度并持久化到交互状态（Web 外壳面板分隔条拖拽自动调用）。
- `stack.select` `{ "stackId": "<stack-id>", "blockId": "<child-id>" }`：切换 `stack` 节点当前显示的页签。
- `theme.toggle` `{}`：切换宿主亮/暗色主题并透传到所有活跃 Mod。
- `frame.open` / `frame.close` `{ "screen": "search" | "palette" | "settings" }`：打开或关闭跨布局框架界面。

## Agent 与业务域方法
- 推荐使用 `import { agent } from "ewe"`（或 `"ewe/agent"`）调用 Agent 能力（底层对应 `v1.agent.*` 权限，仍需在 `mod.json` 的 `capabilities.host` 中声明所需方法）。
- `v1.projects.*` / `v1.bots.*`：管理项目上下文与 `@bot` 角色。

## 沙箱与热重载规则
- 已加载布局热重载校验失败时保留旧布局。Web DevTools 模式下，已挂载的 Mod 在新版编译失败时保留旧帧；新页面无旧帧可用，换帧后挂载失败也不保证回退。不要将保存文件或编译通过当成已显示。
- Mod 仅支持纯 TSX/JS 与静态资源，不支持包含 `Cargo.toml` 或 Rust 代码；所有宿主调用必须在 `mod.json` 的 `capabilities.host` 中显式声明。
