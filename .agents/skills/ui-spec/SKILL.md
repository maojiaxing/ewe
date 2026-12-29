---
name: ui-spec
description: 在 ewe 中编写或评审单树 NSH + ewe SDK 界面代码（defaults/app、defaults/extensions 或草稿 workDir/index.tsx）。修改任何 TSX 界面文件前读取；纯 Rust 或仅改布局 JSON 时不用读。
---

# ewe 单树 UI 编写规范

## 1. 动手前先读声明

- 先读只读 `ewe.d.ts`（工作树 `defaults/ewe.d.ts`、宿主注入的 `sdk_path` 或草稿目录中的 `ewe.d.ts`），不要凭印象猜测 API 或字段名。
- 复用已有模式：先看同类默认组件（`defaults/extensions/`、`defaults/app/`），不要另造一套控件或状态管理。

## 2. 组件契约与模块导入边界

- **组件导出契约**：所有 Extension 与 Frame 入口文件必须通过 `export default function Panel()` 导出响应式组件（可选 `export function setup()` 做一次性初始化），**禁止在扩展或草稿内调用 `mount()`**（仅主应用 `defaults/app/` 调用 `mount()`）。
- **静态导入白名单**：仅允许静态导入 `nsh`、`nsh/base` 及内置模块 `ewe`、`ewe/ui`、`ewe/agent`、`ewe/theme` 以及同扩展目录内的相对模块。禁止动态 `import()`、第三方 npm 包、跨扩展 `@ewe-ext/*`、父目录越界导入、外部脚本或额外运行时依赖。
- 基础原语与动效直接从 `nsh` 导入：`View`、`Text`、`Image`、`signal`、`effect`、`ErrorBoundary`、`Animated`、`createMotion`、`Easing` 等。
- 基础交互控件直接从 `nsh/base` 导入：`Button`、`Input`、`Link`、`Popover`、`Select`、`TextView`、`TitleBar` 等（不自包装基础组件；注意 `nsh/base` 事件回调统一接收单个事件对象，如 `Input`/`Select` 的 `onChange={(e) => e.value}`、`Popover` 的 `onOpenChange={(e) => e.open}`）。
- `ewe/ui` 仅保留 `nsh` 与 `nsh/base` 未提供的组件（当前仅 `Icon` / `IconName` / `IconProps`）。
- 主题、Agent 与组合式扩展 API 从 `ewe`（或子模块 `ewe/theme`、`ewe/agent`）导入 `theme()`、`themeMeta()`、`agent`、`useStorage()`、`usePanelProps()`、`onHostEvent()`、`runCommand()`。

## 3. 容易踩坑的规则

- **必须在响应式上下文读取**：`agent.sessions()`、`theme()`、`themeMeta()` 须在 JSX 表达式、派生计算或 `effect` 中读取；不要在组件外缓存快照，也不要用固定数字/静态文本代替响应式读取。
- **不要把裸文本直接放进 `<View>`**：NSH Web 运行时下，裸文本作为 `View` 子节点会渲染为空元素；文本必须包裹在 `nsh` 的 `<Text>` 中：
  ```tsx
  import { Text, View } from "nsh";
  import { agent, theme } from "ewe";

  export default function SessionStats() {
    const colors = theme();
    return (
      <View testID="session-count" class="flex-1 p-4" style={{ backgroundColor: colors.chrome }}>
        <Text style={{ color: colors.foreground }}>{`会话 ${agent.sessions().length}`}</Text>
      </View>
    );
  }
  ```
- **主题一律走语义色**：使用 `theme()` 返回的语义色（`background`、`canvas`、`chrome`、`surface`、`popover`、`raised`、`hover`、`selected`、`border`、`input`、`foreground`、`muted`、`dim`、`accent`、`accent_foreground`、`solid`、`solid_foreground`、`selection`、`working`、`blocked`、`done`、`idle`、`unknown`）和 `ansi0`..`ansi15`，不要硬编码十六进制颜色，确保亮/暗主题切换即时生效。
- **使用 `useStorage()` 保持槽位状态隔离**：面板持久化状态应通过 `useStorage()` 读写，确保热更新或切换会话后按槽位路径隔离保留。
- **清单与安全边界**：扩展清单使用 `extension.json`（不需要旧 `mod.json` 的 `capabilities.host`）；主树内扩展运行在单树完整业务权限下，未验证草稿通过 Preview Harness 在隔离预览中仅接收合成夹具。

## 4. 可观测与可验收性

- 需要被查询、交互或验收的核心区域，在 `nsh` 的 `View` 或 `nsh/base` 交互控件上设置稳定且在当前视图内唯一的 `testID`（主应用外层槽位自动带有 `ewe-slot:<blockId>`）。
- 完成修改后，按 [ui-inspect](../ui-inspect/SKILL.md) 核验渲染、状态与诊断。
