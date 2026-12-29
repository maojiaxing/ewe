# ewe 默认工作台开发指引

本指南适用于 ewe 默认工作台。下列路径相对于本文件所在目录。优先复用已有组件和布局，修改前先确认实际生效的文件及用户授权范围。

## 按用户需求定位源码

| 需求 | 先读 |
|---|---|
| 主应用壳层、融合顶栏、布局槽位、热更新框架 | `app/index.tsx`、`app/chrome.tsx`、`app/web.tsx`、`app/desktop.tsx` |
| 聊天消息、工具活动、输入框 | `extensions/conversation/message-row.tsx`、`activity.tsx`、`composer.tsx`；状态见同目录 `store.ts` |
| 会话列表、左栏、右栏与面板扩展 | `extensions/navigator/session-rail.tsx`、`extensions/navigator/index.tsx`、`extensions/toolbox/index.tsx`、`extensions/tasks/index.tsx`、`extensions/review/index.tsx`、`extensions/details/index.tsx`、`extensions/activity/index.tsx`、`extensions/memory/index.tsx`、`extensions/subagent-pane/index.tsx` |
| 设置、搜索、命令面板、开发者工具、面板启动器、小羊伴侣 | `extensions/settings/`、`extensions/search/`、`extensions/palette/`、`extensions/devtools/`、`extensions/panel-launcher/`、`extensions/ewe-companion/` 的 `index.tsx` |
| 布局、主题、默认设置、快捷键 | `layouts/main.json`、`themes/`、`settings.json`、`keys.json` |

## 按需读取 Skill

| 任务 | Skill |
|---|---|
| 选路（默认工作台 vs 独立扩展）、目录与 `extension.json` 规范 | [mod-authoring](../.agents/skills/mod-authoring/SKILL.md) |
| 编写或评审 NSH + `ewe` SDK 界面代码（TSX、主题、响应式、`testID`） | [ui-spec](../.agents/skills/ui-spec/SKILL.md) |
| 用真实证据观测与核验界面（`inspect`、诊断、夹具、`verify`、截图） | [ui-inspect](../.agents/skills/ui-inspect/SKILL.md) |
| 仅用户明确要求独立扩展时：隔离草稿 → 预览 → 提案启用与复核 | [mod-evolution](../.agents/skills/mod-evolution/SKILL.md) |

## 确认目标与验证界面

- 随应用提供的默认文件不一定是正在使用的副本。不要覆盖用户定制，也不要直接修改自动生成的 SDK 声明。
- 若已启用 DevTools，已授权 Agent 会话使用 MCP 会话句柄（`ewe_dev_*`），人类终端按本机配对提供检查结果；多实例或多页面明确选择目标，不读取或传递配对凭据。
- 具体观测与验收纪律（五类事实、三层布局、隔离预览夹具与 `unverified` 汇报）见 [ui-inspect](../.agents/skills/ui-inspect/SKILL.md)；独立扩展只在获准的 `workDir` 编辑，不得自动写入正式配置，见 [mod-evolution](../.agents/skills/mod-evolution/SKILL.md)。

## 目录规范
- `app/`：单树主应用源码（`index.tsx`、`chrome.tsx`、`web.tsx`、`desktop.tsx`），内置随二进制分发，不复制到用户配置目录。
- `layouts/<name>.json`：声明窗口树结构（`row`、`column`、`stack`、`panel_slot`、`block`），槽位使用 `"extension": "<key>"`（同时兼容历史 `"mod"` 字段）。
- `extensions/<name>/`：每个 UI 扩展一个目录，包含 `extension.json` 与入口 `index.tsx`（`export default` 组件，可选 `export function setup()`，禁止调用 `mount()`）；跨布局覆盖层扩展（`search`、`palette`、`settings`、`devtools`）在 `extension.json` 中声明 `"frameOverlay": true`。
- `keys.json`：将快捷键映射到命名命令。
- `ewe.d.ts`：宿主内置 `ewe` SDK 模块的类型声明（自动同步，请勿手动编辑）。

## `ewe` SDK（单一 VM 共享运行时）
主应用在单一 NSH VM 中初始化一份 `ewe` 运行时，所有扩展通过 `SdkMode::Shim` 共享同一份响应式状态与主题：
```tsx
import { Text, View } from "nsh";
import { Button, Input, Link, Select } from "nsh/base";
import { agent, theme, themeMeta, useStorage, usePanelProps, runCommand } from "ewe";
import { Icon } from "ewe/ui";

export default function MyPanel() {
  const colors = theme(); // 23 个语义色 + ansi0..ansi15，随主题切换响应式更新
  const sessions = agent.sessions(); // 响应式会话列表
  const storage = useStorage(); // 按槽位路径自动隔离的副本存储
  return (
    <View testID="my-panel" class="flex-1 p-4" style={{ backgroundColor: colors.chrome }}>
      <Text style={{ color: colors.foreground }}>{`会话 ${sessions.length}`}</Text>
    </View>
  );
}
```
基础原语（`View`、`Text`、`Image`、`signal`、`effect`、`ErrorBoundary`、`Animated`、`createMotion`、`Easing` 等）直接从 `nsh` 导入；基础交互控件（`Button`、`Input`、`Link`、`Popover`、`Select`、`TextView`、`TitleBar` 等）直接从 `nsh/base` 导入；`ewe/ui` 仅保留 NSH 未提供的组件（当前为 `Icon`）。**扩展内禁止调用 `mount()`**。

## 可用宿主命令（通过 `runCommand(name, args)` 或 `host.call("v1.command.run", { name, args })` 调用）
- `layout.switch` `{ "name": "main" | "<custom>" }`：切换当前激活布局。
- `layout.toggle` `{ "id": "<node-id>" }`：切换指定布局节点的 `hidden` 状态（如 `navigator`、`pane-details`）。
- `layout.resize` `{ "id": "<node-id>", "px": <number> }`：调整指定布局节点的像素宽/高度并持久化到交互状态。
- `stack.select` `{ "stackId": "<stack-id>", "blockId": "<child-id>" }`：切换 `stack` 节点当前显示的页签。
- `workspace.panel.open` / `workspace.panel.close`：打开或关闭 `workspace-side` 侧栏中的指定面板扩展。
- `theme.toggle` `{}`：切换宿主亮/暗色主题并即时响应到单树全部扩展。
- `frame.open` / `frame.close` `{ "screen": "search" | "palette" | "settings" | "devtools" }`：打开或关闭跨布局框架界面。

## Agent 与业务域方法
- 推荐使用 `import { agent } from "ewe"`（或 `"ewe/agent"`）调用 Agent 能力；业务事件订阅使用 `onHostEvent(name, fn)`，命令调用使用 `runCommand(name, args)`。
- `v1.projects.*` / `v1.bots.*` / `v1.tasks.*` / `v1.memory.*`：管理项目上下文、`@bot` 角色、任务与记忆。

## 安全边界、热更新与迁移规则
- **共享运行时完整业务权限**：进入工作台的扩展共享主应用业务通道（`ewe.extension.full-business.v1`）；审批 UI 与未验证草稿运行在主应用之外（Desktop `ewe _trusted-ui` 子进程，Web 顶层 `#trusted-approval-bar` + `shell_nonce` + 隔离预览 `/__dev/preview.html`）。
- **热更新与失败恢复**：布局热重载校验失败时保留旧布局；扩展编译失败或 `setup()` 抛错时保留旧版本；渲染阶段异常由槽位 `ErrorBoundary` 隔离，不影响同树其他面板。不要将保存文件或编译通过当成已显示。
- **源码限制**：扩展仅支持纯 TSX/JS 与静态资源，不支持 `Cargo.toml` / Rust 代码、动态 `import()`、跨扩展 `@ewe-ext/*` 或父目录越界导入。
- **历史兼容**：用户已有 `~/.config/ewe/mods/` 与 `.ewe/mods/` 只读保留不删除；工作区 `.ewe/extensions/` 需重新信任。
