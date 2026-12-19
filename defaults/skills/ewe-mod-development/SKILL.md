---
name: ewe-mod-development
description: 在用户明确授权的本机 ewe 宿主上，为右侧栏准备会话统计 Mod，完成检查、隔离预览、固定验收，并提交待用户终端确认的启用提案。
---

# 会话统计面板（独立扩展流程）

仅用于用户明确要求的独立扩展。改进已有工作台功能时，不要执行以下草稿流程。

1. 由用户在自己的终端运行 `ewe dev instances --json`，选择目标页面（桌面原生视图当前仅支持只读 `inspect`；草稿、隔离预览与验收需选择 Web 视图），申请 `pair --block right-sidebar --scope inspect,draft,preview`。不要索取凭据，不能用 Web Token 替代配对。未提供隔离文件工具和独立授权句柄时，只向用户提供补丁和命令，不代用人类 CLI。
2. 先检查 `capabilities` 和 `inspect --block right-sidebar`。确认目标是未定制的默认占位符，并核对当前目标平台的能力与 `unsupported` 项。多目标用 `ewe dev --instance ID --view ID …`。发现冲突、授权不足或布局基线变化时停止。
3. `ewe dev draft create --mod session-stats --block right-sidebar --json` 返回 `draftId`、`workDir`、`sdk`、`skill` 和验收场景。只编辑 `workDir/index.tsx`，保留模板的 `mod.json` 权限和入口。不写 `defaults/`、用户 `mods/`、`layouts/`、`frame/` 或生成的声明。
4. 从 `ewe/agent` 使用 `agent.sessions().length`，在响应式 JSX 中读取，不要固定数字。把 `testID="session-count"` 放到 `ewe/ui` 的 `View`，用 `nsh` 的 `Text` 显示“会话 N”。只使用宿主提供的静态模块，不安装包、不添加其他文件或链接。
5. `ewe dev check --draft D --json` 验证快照、声明、布局和真实打包并返回不可复用的 `revision`。失败按 `diagnostics` 定位，最多修复两轮；相同错误重复时停止。超时先用 `draft status --draft D` 核对。同一次写操作重试使用相同的 `--operation-id`。草稿改动后重新检查，以新 `revision` 为准。
6. `ewe dev preview open --draft D --revision R --json` 打开隔离预览，随后运行 `ewe dev verify --preview P --json` 在同一预览实例上验收 2 → 3 → 0、亮暗主题与原会话不变。预览结束后关闭预览（`preview close`）。
7. 验收通过后仅能提交待确认提案（`ewe dev activate request --draft D --revision R --json`），由用户在宿主交互终端核对变更摘要并决定 `activate <CODE>` / `reject <CODE>` / `rollback`；不要代用户批准。启用完成后再运行 `inspect --block right-sidebar` 复核。用户明确放弃时运行 `ewe dev draft discard --draft D`。
