# ewe Studio 布局 1:1 还原设计文档（定稿）

**参考基准**：
- 参考截图：`https://danielgriesser.com/assets/ultimate/many-features-in-flight.webp`
- 参考实现：[HazAT/ultimate](https://github.com/HazAT/ultimate)（`web/src/app/*`、`extensions/sidebar/*`、`extensions/activity/*`、`extensions/status-line/*`、`extensions/agent/*`、`extensions/system/*`）
- 当前工作台基线：`defaults/layouts/studio.json`、`defaults/mods/*`、`defaults/frame/*`、`defaults/themes/{light,night}.json`、`defaults/keys.json`

**核心设计原则**：
1. **1:1 空间与信息密度还原**：复刻参考截图的「全宽顶栏 + 整屏 Surface 切换（`Agent` 为三栏工作台）+ 全宽底栏」外壳骨架、严格等高的三栏副栏头（`40px`）、终端开发者风格的工具卡片与高密度事件流。
2. **严格遵循 ewe Theme 语义系统**：零硬编码十六进制色，全部颜色走 `theme()` 的 23 个语义 Token 与 `ansi0..ansi15`，确保 `light` / `night` 及任意用户自定义主题即时无缝切换。
3. **TopBar 与右栏职责彻底分离、零重叠**：TopBar 负责全局/跨会话的 4 个整屏 Surface（`Agent` / `Tasks` / `System` / `Review`）；右栏负责跟随当前会话的 4 个窄栏伴随面板（`Activity` / `Memory` / `Toolbox` / `Context`）。
4. **Main 与 Studio 隔离**：`defaults/layouts/main.json` 保持简洁日常对话形态不受破坏；Studio 特性通过布局树与 `props: { variant: "studio" }` 激活。
5. **安全边界与真实数据**：`Review` Surface 仅处理跨会话 `PendingPermission` 与 `Memory Candidate Diff`，严守 `rsi_design.md` 红线（项目信任审批仅由受信任外壳审批栏处理）；禁止造假数据或无效占位按钮。

---

## 1. 整体空间网格与声明式布局树

### 1.1 视口宏观线框图（`Agent` 默认工作面）

```text
┌─────────────────────────────────────────────────────────────────────────────────────────────────┐
│ [TopBar · 38px · bg: chrome · border-b · resizable: false]                                      │
│ [✦] EWE              │  Agent*   Tasks   System   Review             │           commands [⌘K] │
├───────────────────────┬───────────────────────────────────────────────┬─────────────────────────┤
│ [Navigator · 280px]   │ [Conversation · flex: 1 · min: 360px]         │ [Right Stack · 360px]   │
│ bg: chrome · border-r │ bg: background                                │ bg: chrome · border-l   │
├───────────────────────┼───────────────────────────────────────────────┼─────────────────────────┤
│ CONVERSATIONS    [✎]  │ [◧] branch · coordinator  Title #id       [◨] │ [⚡ Activity][🧠][⊞][ℹ] │ ← 三栏 40px 齐平
├───────────────────────┤                                               ├─────────────────────────┤
│ [E] EWE @ewe          │   ┌───────────────────────────────────────┐   │ ACTIVITY       System ↗ │
│     idle         now  │   │  > system prompt · 3 sections · +361  │   │ [all|landed|branches|…] │
│ ───────────────────── │   │                                       │   │              [24h|7d|…] │
│ ⚓ Tasks / Worker      │   │  ┌─────────────────────────────────┐  │   │ ─────────────────────── │
│   ▾ LANDED 17         │   │  │ ✓ $ command        target 11.7s │  │   │ ⑂ [Tag] #id from #… 15m │
│     [Tag]  +42 -8  2m │   │  └─────────────────────────────────┘  │   │ ⑂ [Tag] #id from #… 18m │
│     +12 more          │   │                                       │   │ ⑂ [Tag] #id from #… 31m │
│ ───────────────────── │   │  Narrative markdown paragraph...      │   │ ⑂ [Tag] #id from #… 39m │
│ 🧠 Memory     42/150  │   │                                       │   │ ⑂ [Tag] #id from #… 56m │
│   25 dec · 12 fact…   │   │  ┌─────────────────────────────────┐  │   │ ⑂ [Tag] #id from #…  1h │
│   scope: ewe · 2h ago │   │  │ ✓ tool · workflow   ↻ 41.4s   > │  │   │ …                       │
│ ───────────────────── │   │  │   [Tag] Task title #id          │  │   │                         │
│ ▾ IN FLIGHT 7         │   │  │   ▾ steps (timeline + time)     │  │   │                         │
│   ● Branch Title      │   │  └─────────────────────────────────┘  │   │                         │
│     [Tag] working now │   │                                       │   │                         │
│     └ ● worker   done │   │  ┌─────────────────────────────────┐  │   │                         │
│     └ ✓ reviewer done │   │  │ ✓ Final answer · from @ewe      │  │   │                         │
│   ● Active Branch     │   │  │   (done-tinted semantic border) │  │   │                         │
│     [Tag] landing now │   │  └─────────────────────────────────┘  │   │                         │
│     +112 -18 edits    │   │                                       │   │                         │
│     └ ✓ designer done │   │  ┌─────────────────────────────────┐  │   │                         │
│                       │   │  │ Ask ewe to change something...  │  │   │                         │
│ ───────────────────── │   │  │ ⚙ model ⌄  ⚡ high ⌄  [env] [↑] │  │   │                         │
│ Active branch summary │   │  └─────────────────────────────────┘  │   │                         │
│ ▸ CONCLUDED · 234     │   │  #id ↑24k ↓25k R5.2M ──  ▓▓░░ 14%/1M  │   │ Load older    52 shown  │
│ [ Main | Studio* ]    │   └───────────────────────────────────────┘   │                         │
├───────────────────────┴───────────────────────────────────────────────┴─────────────────────────┤
│ [StatusLine · 28px · bg: chrome · border-t · font-mono · resizable: false]                      │
│ ● 3 active  ↓46 tok/s  ↑92M ↓35M                   │  ⏹ Stop  ✓ up to date  ● live gen 4  sha  │
└─────────────────────────────────────────────────────────────────────────────────────────────────┘
```

### 1.2 Surface 整屏切换架构（`defaults/layouts/studio.json`）

与 Ultimate 的 `<TitleBar /> + <Surfaces />` 保持 1:1：`studio-topbar` 与 `studio-statusbar` 固定在最外层 `column` 首尾，中间由 `stack`（`id: "studio-surface"`）承载 4 个完整工作面：

```json
{
  "name": "studio",
  "title": "ewe · Studio",
  "options": {
    "compactNavigator": {
      "kind": "switch",
      "label": "紧凑导航栏",
      "default": false,
      "set": {
        "navigator": { "size": { "px": 224 } }
      }
    }
  },
  "root": {
    "type": "column",
    "id": "studio-root",
    "background": "background",
    "resizable": false,
    "children": [
      {
        "type": "block",
        "id": "studio-topbar",
        "size": { "px": 38 },
        "hidden": false,
        "background": "chrome",
        "content": { "mod": "studio-topbar", "props": { "surfaceStackId": "studio-surface" } }
      },
      {
        "type": "stack",
        "id": "studio-surface",
        "flex": 1,
        "background": "background",
        "active": "surface-agent",
        "children": [
          {
            "type": "row",
            "id": "surface-agent",
            "flex": 1,
            "resizable": true,
            "background": "background",
            "children": [
              {
                "type": "block",
                "id": "navigator",
                "size": { "px": 280 },
                "hidden": false,
                "background": "chrome",
                "content": { "mod": "navigator", "props": { "variant": "studio", "surfaceStackId": "studio-surface", "rightStackId": "toolbox" } }
              },
              {
                "type": "block",
                "id": "conversation",
                "flex": 1,
                "background": "background",
                "content": { "mod": "conversation", "props": { "variant": "studio", "rightStackId": "toolbox" } }
              },
              {
                "type": "stack",
                "id": "toolbox",
                "size": { "px": 360 },
                "hidden": false,
                "background": "chrome",
                "active": "studio-activity",
                "children": [
                  { "type": "block", "id": "studio-activity", "flex": 1, "background": "chrome", "content": { "mod": "activity", "props": { "embedded": true, "stackId": "toolbox", "surfaceStackId": "studio-surface" } } },
                  { "type": "block", "id": "studio-memory", "flex": 1, "background": "chrome", "content": { "mod": "memory", "props": { "embedded": true, "stackId": "toolbox", "surfaceStackId": "studio-surface" } } },
                  { "type": "block", "id": "studio-toolbox", "flex": 1, "background": "chrome", "content": { "mod": "toolbox", "props": { "embedded": true, "stackId": "toolbox", "surfaceStackId": "studio-surface" } } },
                  { "type": "block", "id": "studio-context", "flex": 1, "background": "chrome", "content": { "mod": "context", "props": { "embedded": true, "stackId": "toolbox", "surfaceStackId": "studio-surface" } } }
                ]
              }
            ]
          },
          {
            "type": "block",
            "id": "surface-tasks",
            "flex": 1,
            "background": "background",
            "content": { "mod": "tasks", "props": { "embedded": false, "surfaceStackId": "studio-surface" } }
          },
          {
            "type": "block",
            "id": "surface-system",
            "flex": 1,
            "background": "background",
            "content": { "mod": "frame/devtools", "props": { "embedded": false, "surface": true, "surfaceStackId": "studio-surface" } }
          },
          {
            "type": "block",
            "id": "surface-review",
            "flex": 1,
            "background": "background",
            "content": { "mod": "review", "props": { "surfaceStackId": "studio-surface", "rightStackId": "toolbox" } }
          }
        ]
      },
      {
        "type": "block",
        "id": "studio-statusbar",
        "size": { "px": 28 },
        "hidden": false,
        "background": "chrome",
        "content": { "mod": "studio-statusbar", "props": { "surfaceStackId": "studio-surface" } }
      }
    ]
  }
}
```

### 1.3 布局引擎与壳层前置约束（Phase 0 必改）

1. **Web 端遵守 `resizable: false`**（`assets/web/index.html`）：
   - `renderNode()` 仅在 `node.resizable !== false` 时于相邻子节点间插入 `.nsh-resizer`，防止 `studio-topbar`（38px）与 `studio-statusbar`（28px）出现可上下拖拽的分隔条。
2. **暴露 `active_stacks` 到 `ShellStateSnapshot`**（`crates/ewe-shell/src/engine.rs`）：
   - 在 `ShellStateSnapshot` 新增 `active_stacks: HashMap<String, String>`（递归收集当前 `effective_layout()` 中每个 `LayoutNode::Stack` 的 `id -> active`）。
   - 使 `studio-topbar` 及所有跨面板跳转（如右栏 `Activity` 点击 `System ↗` 切到 `surface-system`）能通过 `v1.state.get` / `v1.state.changed` 权威同步高亮状态。
3. **矮栏 `iframe` 防裁切规则**：
   - `studio-topbar`（38px）和 `studio-statusbar`（28px）内禁止弹出绝对定位下拉菜单，统一走直接命令（`stack.select` / `frame.open` / `agent.cancel`）。
4. **快捷键统一（`defaults/keys.json`）**：
   - `mod+k` 改为打开 `palette`（使 `commands ⌘K` 名副其实）；`mod+shift+f` 打开 `search`；保留 `mod+shift+p` 作为 `palette` 兼容快捷键；在 `palette` 内增加快捷动作（Switch to Search、Toggle Theme、Open Settings、Switch Main/Studio、Switch Surface）。

---

## 2. Theme 语义映射与视觉语言规范

严守 `defaults/AGENTS.md` 与 `ui-spec`：**零硬编码十六进制色**，全部通过 `theme()` 响应式读取 23 个语义色与 `ansi0..ansi15`。

### 2.1 表面、边框、文字与状态语义映射表

| 视觉层级 / 截图元素 | 对应 ewe Theme Token | `night.json` | `light.json` | 说明 |
|---|---|---|---|---|
| 顶栏 / 左栏 / 右栏 / 底栏背景 | `colors.chrome` | `#131313` | `#f9f9f7` | 外壳 Chrome 层 |
| 中间主画布背景 | `colors.background` | `#151515` | `#fcfcfb` | 阅读与工作区画布 |
| 工具卡片 / 审阅卡片 / Composer 默认底 | `colors.surface` | `#1a1a19` | `#ffffff` | 1px 清晰卡片层次 |
| 选中会话行 / 激活 Tab / 分段选中项 | `colors.raised` | `#20201f` | `#f0efec` | 柔和抬升层 |
| 列表/按钮悬停底 | `colors.hover` | `#262624` | `#edece8` | 统一交互反馈 |
| 弹出菜单 / 审批浮层 | `colors.popover` | `#2c2c2a` | `#ffffff` | 最高层级浮层 |
| 品牌微染选中态 | `colors.selected` | `#3a261f` | `#f7e5dd` | 强调底色 |
| 全局网格线 / 栏头底线 / 卡片描边 | `colors.border` | `#2c2c2a` | `#e4e3dd` | 1px 精密分割线 |
| 输入框聚焦描边 | `colors.input` | `#454442` | `#d2d1c7` | 交互聚焦框 |
| 主标题 / 正文 / 选中项文字 | `colors.foreground` | `#f0efec` | `#0b0b0b` | 主阅读层 |
| 次级文字 / 非激活导航 / 工具输出 | `colors.muted` | `#c3c2b7` | `#52514e` | 次要层 |
| 大写区块头 / `#id` / 时间戳 / 统计 | `colors.dim` | `#898781` | `#898781` | 元信息弱化层 |
| 品牌 `EWE` / Surface 激活下划线 / 主操作 | `colors.accent` | `#d97757` | `#c6613f` | 品牌锚点 |
| 运行中 / `working` / 待审阅提示点 | `colors.working` | `#d97757` | `#d97757` | 活跃进行态 |
| `done` / `✓` / `live` / `Final answer` 边框 | `colors.done` | `#34b887` | `#199e70` | 成功、存活、已交付 |
| `failed` / `blocked` / 待审批 | `colors.blocked` | `#e05a5a` | `#d03b3b` | 阻断与异常 |
| `idle` / 已归档 | `colors.idle` | `#898781` | `#898781` | 静止态 |
| `UnknownOutcome` | `colors.unknown` | `#9688eb` | `#7161e0` | 中断待核对 |

### 2.2 彩色 Feature / Project Tag 确定性配色规则

- **调色板来源**：
  - 暗色主题：`[ansi12, ansi13, ansi14, ansi10, ansi11, ansi9]`
  - 亮色主题：`[ansi4, ansi5, ansi6, ansi2, ansi3, ansi1]`
- **确定性哈希**：`hash(label) % 6` 决定颜色，前景 `tagColor`，背景 `withAlpha(tagColor, isDark ? 0.16 : 0.12)`，圆角 `4px`，高 `17px`，`fontSize: 10.5px`。

### 2.3 排版分工

- **无衬线（Sans）**：会话标题、Assistant 正文 Markdown、弹窗与说明文案。
- **等宽（Mono）**：大写区块标签（`10.5px`，`letterSpacing: 0.08em`）、`#id`、相对时间、`$` 命令行、耗时与时间戳、Composer 微状态行、底栏全行遥测。

---

## 3. 逐功能块详细规格

### 模块 A：全局顶栏（`defaults/mods/studio-topbar/`，高 `38px`）

三段极简结构（背景 `colors.chrome`，底边框 `colors.border`，左右内边距 `12px`）：
1. **左区（仅品牌）**：`spark` 图标（`15px`，`colors.accent`）+ `EWE` 字标（`11.5px`，`fontWeight: "700"`，`letterSpacing: 0.24em`，`colors.accent`）。点击切回 `surface-agent`。
2. **中区（4 个 Surface 导航标签）**：`Agent`、`Tasks`、`System`、`Review`。
   - 高度撑满 `38px`，激活项文字 `colors.foreground` + 底部 `2px` `colors.accent` 指示线；非激活 `colors.muted`。
   - 状态同步：监听 `v1.state.changed` 读取 `active_stacks["studio-surface"]`。
   - 徽标提示：`Tasks` 在有活跃 Checkpoint 时、`Review` 在有待审批权限或 Memory Candidate Diff 时显示 `5px` `colors.working` 圆点。
3. **右区（仅命令入口）**：`commands` + 键帽 `[⌘]` `[K]`（非 macOS 显示 `[Ctrl]` `[K]`），点击执行 `frame.open { screen: "palette" }`。主题切换与 Settings 统一通过 `commands ⌘K` / `⌘,` 访问，不在顶栏或左栏额外堆砌按钮。

### 模块 B：左栏导航器（`defaults/mods/navigator/`，`variant: "studio"`，宽 `280px`）

保持 `main` 布局走原组件零回归；`variant === "studio"` 时渲染独立视图 `studio-sidebar.tsx`：
1. **栏头（`40px`，严格与中/右栏头齐平）**：左 `CONVERSATIONS`（大写 mono `dim`），右新建会话图标（`squarePen`，点击 `agent.setActive({ conversationId: null })`）。
2. **Standing Agent 行（`@ewe`）**：`[E]` 圆角方块徽章 + `EWE @ewe` + 状态词 + 相对时间。点击定位或新建 `@ewe` 协调者会话。
3. **`Tasks / Worker` 与 `LANDED` 折叠组**：
   - 有已完成含变更会话或已完成 Checkpoint 时展示 `▾ LANDED <N>`（默认最多显示 5 条 + `+N more` 展开；无数据时自动隐藏不占空位）。
   - 每行显示彩色 Tag + `+add -del`（或 commits 数）+ 相对时间。
4. **`Memory` 摘要卡片**（上下 `border-b` 分割，点击自动打开右栏 `studio-memory`）：
   - 第一行：`brain` 图标 + `Memory` + `${entries.length}/${limit}`（有 Candidate Diff 时右侧 `colors.working` 圆点）。
   - 第二行：`N decisions · M facts · K lessons`（直连 `v1.memory.get` 实时统计）。
   - 第三行：`scope: <scope>` + 最近更新或 `Candidate diff ready`。
5. **`▾ IN FLIGHT <N>` 活跃工作树**（主滚动区）：
   - 按活跃/近期分组展示会话；每条含状态圆点、单行标题（支持行内 `...` 重命名与二次确认删除）、彩色 Feature/Project Tag + 状态词 + 相对时间、diff 摘要。
   - **子 Agent 树投影**：Phase 1 将会话 `messages[].steps` 中 `kind === "subagent"` 投影为 `└` 缩进子行（图标 + 角色 + `done`/`working`）；Phase 2 接入 `Conversation.parent_conversation_id` 后支持真子会话树与点击跳转。
6. **左栏贴底固定区**：
   - **当前选中会话速览摘要**：取当前会话最新 Assistant 回复首段纯文本（最多 4 行，无回复时隐藏）。
   - **`▸ CONCLUDED · <N>` 折叠底栏**（高 `30px`）：归档/历史已结束会话计数与就地展开列表。
   - **普通模式切换开关**（高 `34px`，顶边框 `border`）：仅保留 `Main | Studio` 紧凑分段开关（复用 `testID="navigator-layout-switcher"` / `navigator-layout-main` / `navigator-layout-studio`），点击 `Main` 一键切回普通模式；不额外添加主题/设置图标。

### 模块 C：中栏对话副栏头（`conversation`，高 `40px`）

- **空态常驻**：Studio 模式下即使 0 消息也常驻 `40px` 副栏头，确保三栏水平分割线严丝合缝不断裂。
- **结构**：最左 `[◧]`（`layout.toggle("navigator")`）+ 面包屑角色标识（如 `@ewe · coordinator` / `branch · main` / `session`）+ 单行标题 + `#<shortId>` + 最右 `[◨]`（`layout.toggle("toolbox")`）。
- **去重**：Studio 模式下禁用中栏内嵌的 `268px` `Inspector`（已收编至右栏 `Context` Tab），杜绝四栏挤压。

### 模块 D：中栏对话消息流（`conversation` Transcript，居中 `maxWidth: 736px`）

1. **System / Context 折叠条**：居中弱提示 `> system prompt · ...`（可展开查看当前项目指令/环境摘要）。
2. **线性平铺工具卡片（Tool Step Cards）**：
   - Studio 模式下不再把工具步骤深埋在单一折叠行里，而是将每个 `ToolStep` 渲染为紧凑圆角卡片（`surface` + `1px border`）：
     - 折叠态单行：`[状态图标] [$ 或动作类型] [命令/标题]`（左）+ `[target / meta / duration] [>]`（右）。
     - 展开态紧凑输出区（无厚重 `IN/OUT` 大标签，贴近终端输出观感）。
     - 含多步骤时显示时间线与耗时/时间戳（Phase 2 补全 `started_at` / `duration_ms` / `substeps`）。
3. **无气泡 Assistant 正文**：直接在 `colors.background` 上用 `TextView` 渲染 Markdown。
4. **`Final answer` 交付卡片**：当 Assistant 终态回复紧跟工具步骤之后（且回合已完成、无运行中步骤）时，采用 `done` 语义边框卡片（`borderColor: withAlpha(colors.done, 0.45)`，`backgroundColor: withAlpha(colors.done, isDark ? 0.05 : 0.04)`），顶部显示 `✓ Final answer · <bot 或 completed>` 微标栏。
5. **审批/恢复卡片统一语言**：`PendingPermission`、`DecisionCard`、`TaskCheckpoint`、Worker 更新横幅均沿用 `surface` + 语义边框紧凑卡片风格。

### 模块 E：底部停靠输入框与微状态行（Composer Dock & Metrics）

1. **精炼 Composer 容器**（居中 `maxWidth: 736px`，`surface` + `1px border`，聚焦 `input`）：
   - **上方可展开环境条**（默认折叠，点击底行环境胶囊时在输入框正上方内联展开 `32px` 横条）：容纳 `Machine`、`Agent Profile`、`@bot`、`Folder/Project` 选择器；保留输入 `@` 时的即时 Bot 补全弹窗与 `Queued Messages` 条。
   - **主输入区**：多行 `Input`，placeholder `Ask ewe to change something...`（运行态 `Enter to steer · Ctrl+Enter to queue`）。
   - **底行控件条**：左为 `[cpu] Model ⌄`、`[sliders] Effort ⌄`、`Auto/Manual` 极简胶囊、`[@bot · folder]` 环境触发胶囊；右为发送 `↑`（运行态 `Queue` / `Steer` / `Stop`）。
2. **微状态行（高 `20px`，位于 Composer 卡片正下方）**：
   - 左：`#<id>` + Token 用量明细（Phase 1：`~<tokens> tok · <msgs> msgs` + diff；Phase 2：`↑<in> ↓<out> R<cacheRead> W<cacheWrite> CH<hit>%`）。
   - 右：`64px` 细进度条 + `14.0%/200k` 占比（超过 80% 自动变 `working` / `blocked` 色）。

### 模块 F：右栏 4 个对话伴随面板（`toolbox` Stack，宽 `360px`）

**统一自适应 `40px` Tab Bar**（抽取共享规范：激活项展示 `[Icon] Title` 胶囊 `colors.raised`，非激活项收拢为纯图标按钮 + Tooltip）：
1. **`Activity`（默认，新增 `defaults/mods/activity/`）**：
   - 区块头：`ACTIVITY`（左）+ 问题快捷过滤 + `System ↗`（右，点击切到 TopBar `surface-system`）。
   - 双组分段筛选：`all | landed | branches | problems`（左）× `24h | 7d | all`（右）。
   - 单行高密度时间流（`24px`/行）：图标 + 彩色 Tag 胶囊 + 摘要 + 相对时间，点击跳转对应会话。
   - 底栏：`Load older`（左）+ `<N> shown`（右）。
   - Phase 1 聚合 `agent.sessions()` + `task.checkpoint.list` + `devtools.console.events`；Phase 2 对接后端统一持久化 `v1.activity.list`。
2. **`Memory`（`defaults/mods/memory/`）**：当前会话作用域记忆速查、`+ Add`、编辑、删除、`Dream` 与 `Candidate Diff` 预览。
3. **`Toolbox`（`defaults/mods/toolbox/`）**：对话伴随工具（Terminal / Browser / Editor）。
4. **`Context`（新增 `defaults/mods/context/`）**：收编原中栏 `Inspector`，承载当前会话的 `Environment`（Machine/Branch）、`AGENTS.md`（Project Instructions 编辑器）、Context 用量与 Changes Diff 概览。

### 模块 G：其余 3 个 TopBar 整屏 Surface（与 `Agent` 并列）

1. **`Tasks` Surface（`surface-tasks`，复用扩展 `defaults/mods/tasks/`）**：
   - 当 `embedded === false` 时渲染宽屏调度中心（左：跨会话全部 Checkpoint 列表与状态筛选；右：选中任务的完整 Git 审计、Verified Steps、未证实副作用列表、剩余验收项与 Resume/Audit/Dismiss 操作；点击「打开会话」自动切回 `surface-agent` 并激活该会话）。
2. **`System` Surface（`surface-system`，复用扩展 `defaults/frame/devtools/`）**：
   - 当 `surface === true` 时渲染无左右栏的全宽居中系统控制台（`Runtime`、`Mods`、`Layout`、`Console`、`Preview`、`Tests` + Phase 2 扩展跨会话实时活动/状态总览）。
3. **`Review` Surface（`surface-review`，新增 `defaults/mods/review/`）**：
   - 宽屏人工审阅收件箱，聚合两类高价值待办（严守安全边界，不处理项目信任批准）：
     - **待审批权限（`PendingPermission`）**：列出所有会话等待 Allow / Deny 的操作，支持一键批准/拒绝或跳转回原会话查看上下文。
     - **记忆候选整理（`Memory Candidate Diff`）**：扫描 `global`、`ewe` 及全部项目 scope 的待审阅 Dreaming 候选，宽屏并排/逐项对比 `+added / ~updated / -removed` 并执行 `Apply` 或 `Discard`。

### 模块 H：全局底栏（`defaults/mods/studio-statusbar/`，高 `28px`）

全行 `font-mono 11px`，背景 `colors.chrome`，顶边框 `colors.border`，**不展示 `cwd` 与 `branch`**：
- **左区（运行遥测）**：
  - 活跃会话/Agent 数（如 `● 3 active` 或 `5 sessions`）
  - Token / 速率指标（Phase 1：`~24k tok` + diff `+112 -18`；Phase 2：`↓46 tok/s` + 累计 `↑92M ↓35M`）
- **右区（控制与系统健康）**：
  - **运行控制**：仅在存在活跃运行中会话时显示可点击 `⏹ Stop`（调用 `agent.cancel`）；空闲态不放假 `Pause` 按钮。
  - **Bridge 连接态**：`● local` / `● external` / `● cloud`（取自 `v1.connection.get`）。
  - **Worker 一致性**：`✓ up to date`（`colors.done`）或 `↑ worker update`（`colors.working`）。
  - **热重载 / 运行代次与版本**：`● live`（Phase 2 补 `gen N` 热重载代次）+ `v<version>`。

---

## 4. SDK 图标增补清单（`crates/ewe-shell/sdk/ui/icon.tsx`）

需增量补充 12 个矢量 SVG 图标并同步 `crates/ewe-shell/sdk/dts/ui.d.ts` 与 `defaults/ewe.d.ts`：
`brain`、`activity`、`squarePen`、`layers`、`checkCircle`、`xCircle`、`pause`、`cloud`、`externalLink`、`sliders`、`cpu`、`terminal`。

---

## 5. 分阶段实施与验收路线

### Phase 0：壳层、引擎与 SDK 前置基础
1. `assets/web/index.html`：修复 `renderNode()` 遵守 `node.resizable !== false`。
2. `crates/ewe-shell/src/engine.rs`：`ShellStateSnapshot` 新增 `active_stacks: HashMap<String, String>`。
3. `crates/ewe-shell/sdk/ui/icon.tsx`、`dts/ui.d.ts`、`defaults/ewe.d.ts`：补齐 12 个 SVG 图标及类型声明。
4. `defaults/keys.json` & `defaults/frame/palette/index.tsx`：`mod+k` 切为 `palette`，`mod+shift+f` 切为 `search`，在 `palette` 中补全 Search / Theme / Settings / Layout / Surface 快捷命令。

### Phase 1：完整 Studio 布局与全部界面 1:1 落地（现有真实数据直连）
1. 新增 5 个默认 Mod：`studio-topbar`、`studio-statusbar`、`activity`、`context`、`review`。
2. 扩展既有 Mod：`navigator`（`studio-sidebar.tsx`）、`conversation`（Studio 40px 常驻栏头、平铺工具卡片、`Final answer` 卡片、精炼 Composer 与微状态行、关闭内嵌 Inspector）、`tasks`（宽屏 Master-Detail Surface 模式）、`memory` & `toolbox`（统一 `40px` 自适应右栏 Tab Bar）、`frame/devtools`（全宽 System Surface 模式）。
3. 更新 `defaults/layouts/studio.json` 与相关单测（`crates/ewe-shell/src/layout.rs`、`engine.rs`）。
4. 验证：`cargo test -p ewe-core -p ewe-shell`、`cargo test -p ewe-platform --features web`。

### Phase 2：后端语义与遥测深度对齐（`ewe-core` / `ewe-shell`）
1. **会话树与归档语义**（`crates/ewe-core/src/agent.rs`）：`Conversation` 增补可选向后兼容字段 `parent_conversation_id`、`role_label`、`concluded`、`input_tokens`、`output_tokens`、`cache_read_tokens`、`cache_write_tokens`、`context_window`、`tokens_per_sec`；`ToolStep` 增补 `started_at`、`duration_ms`、`substeps`。
2. **持久化活动流接口**（`crates/ewe-core/src/activity.rs` 或 `agent.rs`）：新增只读 `v1.activity.list` 与 `v1.activity.changed` 实时事件流，支持 `filter` / `since` / 分页，取代前端纯聚合。
3. **热重载代次（`live gen N`）与构建标识**：在 `v1.devtools.panel.get` / `v1.state.get` 暴露 `reload_gen` 与构建短版本号，点亮底栏 `live gen N` 与 `build <sha>`。
4. 前端平滑升级绑定 Phase 2 字段（完全向后兼容空值），完成全链路测试与实机渲染验证。

### 验收标准清单
- `cargo test -p ewe-core -p ewe-shell` 全绿。
- `cargo test -p ewe-platform --features web` 全绿（含 `compiles_all_shipped_mods_and_frames_for_web`）。
- `--dev-defaults` 实测：`night` / `light` 双主题零硬编码色、三栏 `40px` 副栏头严丝合缝、TopBar/StatusLine 不可拖拽、4 个 Surface 与 4 个右栏 Tab 切换与状态同步正常、`Main` 布局往返切换零回归。
