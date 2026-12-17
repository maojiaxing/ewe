# 宿主扩展指南（供开发者与 AI Coding Agent 阅读）

本应用仿照 `herdr-app` 的设计：**Rust 内核只提供基础能力，所有 UI 由 `layouts/*.json` 与 `mods/*` 组合实现**。

## 目录规范
- `layouts/<name>.json`：声明窗口树结构（`row`、`column`、`stack`、`block`）。
- `mods/<name>/`：每个 UI 面板一个目录，包含 `mod.json` 与入口文件 `index.tsx`（或 `index.ts`）。
- `keys.json`：将快捷键映射到命名命令。
- `ewe.d.ts`：宿主内置 `ewe` SDK 模块的类型声明（自动同步，请勿手动编辑）。

## `ewe` SDK（仿 `herdr-app`）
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
- 保存 `layouts/*.json` 或 `mods/*` 时宿主自动热重载；若校验或编译失败，自动保留上一个可用版本（`last_good`）并在状态栏报告错误。
- Mod 仅支持纯 TSX/JS 与静态资源，不支持包含 `Cargo.toml` 或 Rust 代码；所有宿主调用必须在 `mod.json` 的 `capabilities.host` 中显式声明。
