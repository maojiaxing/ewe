---
name: mod-evolution
description: 在用户明确授权的本机 ewe 宿主上执行独立 Extension 的自进化闭环：核对基线、创建隔离草稿、单树检查打包、Preview Harness 隔离预览验收、提交待用户确认的完整业务权限启用提案与复核/回退。仅用于独立扩展；改进默认工作台不要使用此流程。
---

# 独立 Extension 自进化闭环

仅用于用户明确要求的独立扩展。改进已有工作台功能请改读 [mod-authoring](../mod-authoring/SKILL.md) 并走 `--dev-defaults`。非 Release 构建默认开启 `--dev-defaults`（会拒绝独立草稿与启用），在开发构建下运行或验证本闭环需显式传 `--no-dev-defaults --devtools`（配置默认隔离在 `target/ewe-dev/config`，如需测真实 XDG 目录再加 `--xdg`）。

## 1. 接入与授权边界

- **已授权 Agent 会话**：宿主已通过受限 MCP 会话句柄绑定短期权限，直接调用 `ewe_dev_*` 工具；不要读取人类 CLI 凭据文件，不能用生产 Web Token 替代配对。
- **无隔离句柄时**：由用户在自己终端执行 `ewe dev instances --json` 选择目标并申请 `ewe dev pair --block <BLOCK> --scope inspect,draft,preview --json`（需要截图时追加 `,capture`）。Agent 只输出补丁和命令，不代用人类 CLI，不索取凭据。
- 授权、隔离与正式启用均由宿主强制执行；审批 UI 运行在业务主树之外（宿主终端、Web 顶层 `#trusted-approval-bar` + `shell_nonce`、Desktop `ewe _trusted-ui` 子进程），**没有面向 Agent 的自动批准命令**。

## 2. 标准闭环

1. **检查能力与基线**：调用 `capabilities` 与 `inspect`（传目标 `blockId`），核对 `platform`、`previewMode`、`granted`、`unsupported`、`scenario` 和 `draftBlock`，确认目标是未定制的默认占位符（桌面宿主开启 `--devtools` 且未传 `--web-addr` 时，平时不启动 Web 服务，而是在预览/验收时按需拉起独立 `_dev-preview` 子进程走同一闭环）。发现冲突、授权不足或基线不符时立即停止。
2. **创建草稿**：调用 `draft create --mod <NAME> --block <BLOCK>`（当前首批场景示例为 `session-stats` / `workspace-side`，以 `capabilities` 返回值为准），获取 `draftId`、`workDir`、`sdk`、`skill` 和 `scenario`。仅编辑 `workDir/index.tsx`（先读 [ui-spec](../ui-spec/SKILL.md)，必须使用 `export default` 响应式组件且禁止调用 `mount()`），保留模板的 `extension.json`；不写 `defaults/`、用户正式 `extensions/` 目录或生成的声明。
3. **检查与生成不可复用 `revision`**：调用 `check --draft <D>` 验证快照、声明、派生布局和单树 `SdkMode::Shim` 真实打包；同一写操作重试必须复用相同 `--operation-id`。
   - 失败按 `diagnostics` 修复，**最多自动修复两轮；相同错误重复出现时停止**。
   - 超时先用 `draft status --draft <D>` 核对状态，不要盲目重放。每次改动后重跑 `check`，只使用最新 `revision`。
4. **Preview Harness 隔离预览与验收**：调用 `preview open --draft <D> --revision <R>`（隔离预览页 `/__dev/preview.html` 通过 Preview Harness 加载同一份 bundle，无生产通道与真实业务数据），按 [ui-inspect](../ui-inspect/SKILL.md) 完成状态核验、固定场景 `verify`（会话统计场景验证 `2 → 3 → 0`、亮/暗主题与生产会话未改写）及授权允许时的 `screenshot`。本轮结束后调用 `preview close --preview <P>` 关闭预览实例。
5. **提交待确认提案**：验收通过后调用 `activate request --draft <D> --revision <R>`（可用 `activate status --code <CODE>` 查状态）。向用户清晰呈现：变更摘要、新增扩展（`extensions/<name>`）与派生布局、**共享运行时完整业务权限声明（`ewe.extension.full-business.v1`：启用后将在主应用中共享全部业务状态与 API）**、`evidenceSource` 及所有 `unverified` 项。由用户在宿主交互终端或顶层受信任审批 UI 决定 `activate <CODE>` / `reject <CODE>` / `rollback`；**绝不代用户批准**。
6. **启用后复核与收尾**：用户确认启用后，重新执行 `inspect`（桌面目标复核原生 `.nshpkg` 签包与单树热安装挂载回执），确认正式实例已挂载、可见、无新增错误且原活动会话未变，才可报告“已上线”；此前只能分别报告“已检查”“已预览”“待人工确认”。用户明确放弃时执行 `draft discard --draft <D>`。

## 3. 中止与异常处理

- **`stale`**：源码、基线或候选变化导致版本失效，重新运行 `check` 获取新 `revision`。
- **`base_changed`**：生产布局基线已变更，停止启用并重建草稿，不得复用旧批准。
- **`denied` / `unsupported` / `recovery_required`**：立即停止并向用户说明原因；不得绕过预览隔离，不得把候选产物复制到正式 `extensions/` 目录运行。
