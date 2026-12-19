---
name: ui-spec
description: 在 ewe 中编写或评审 NSH + ewe SDK 界面代码（defaults/mods、defaults/frame 或草稿 workDir/index.tsx）。修改任何 TSX 界面文件前读取；纯 Rust 或仅改布局 JSON 时不用读。
---

# ewe UI 编写规范

## 1. 动手前先读声明

- 先读只读 `ewe.d.ts`（工作树 `defaults/ewe.d.ts`、宿主注入的 `sdk_path` 或草稿目录中的 `ewe.d.ts`），不要凭印象猜测 API 或字段名。
- 复用已有模式：先看同类默认组件（`defaults/mods/`、`defaults/frame/`），不要另造一套控件或状态管理。

## 2. 模块导入与组件边界

- 仅允许静态导入 `nsh` 及内置模块 `ewe`、`ewe/ui`、`ewe/agent`、`ewe/theme`。禁止动态 `import()`、第三方 npm 包、外部脚本或额外运行时依赖。
- 主题适配后的控件与布局原语从 `ewe/ui` 导入：`View`、`Image`、`Button`、`Icon`、`Input`、`Link`、`Select`、`TextView`（以及 `Animated`、`createMotion`、`Easing`、`effect`）。
- 未封装的基础原语（`mount`、`Text`、`signal` 等）从 `nsh` 导入。
- 主题与 Agent 状态从 `ewe`（或子模块 `ewe/theme`、`ewe/agent`）导入 `theme()`、`themeMeta()`、`agent`。

## 3. 容易踩坑的规则

- **必须在响应式上下文读取**：`agent.sessions()`、`theme()`、`themeMeta()` 须在 JSX 表达式、派生计算或 `effect` 中读取；不要在组件外缓存快照，也不要用固定数字/静态文本代替响应式读取。
- **不要把裸文本直接放进 `<View>`**：NSH Web 运行时下，裸文本作为 `View` 子节点会渲染为空元素；文本必须包裹在 `nsh` 的 `<Text>` 中：
  ```tsx
  <View testID="session-count" class="flex-1 p-4" style={{ backgroundColor: colors.chrome }}>
    <Text style={{ color: colors.foreground }}>{`会话 ${agent.sessions().length}`}</Text>
  </View>
  ```
- **主题一律走语义色**：使用 `theme()` 返回的语义色（`background`、`canvas`、`chrome`、`surface`、`popover`、`raised`、`hover`、`selected`、`border`、`input`、`foreground`、`muted`、`dim`、`accent`、`accent_foreground`、`solid`、`solid_foreground`、`selection`、`working`、`blocked`、`done`、`idle`、`unknown`）和 `ansi0`..`ansi15`，不要硬编码十六进制颜色，确保亮/暗主题切换即时生效。
- **权限最小化且与代码一致**：凡调用宿主方法或通过 `agent` 触发的底层 `v1.*` 调用，必须在 `mod.json` 的 `capabilities.host` 中显式声明（例如读取会话与主题对应 `v1.agent.active.get`、`v1.theme.get`），不得多申或漏申。

## 4. 可观测与可验收性

- 需要被查询、交互或验收的核心区域，在 `ewe/ui` 的 `View` 或交互控件上设置稳定且在当前视图内唯一的 `testID`。
- 完成修改后，按 [ui-inspect](../ui-inspect/SKILL.md) 核验渲染、状态与诊断。
