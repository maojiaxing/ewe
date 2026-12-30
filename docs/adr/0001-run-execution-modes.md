---
status: accepted
---

# ADR-0001：以原生斜杠命令选择 Run 的执行策略

**Swarm（蜂群）与 Lonewolf（独狼）是 Run 级执行策略，不是 Bot。** 用户用 `/swarm` 或 `/lonewolf` 选择这次任务的执行方式，用 `@bot` 选择角色。将模式建成特殊 Bot 会让用户为了改变协作方式而替换角色，也容易把工具权限绑定到角色名。

- **入口**：宿主解析内置命令，把 `executionMode` 与角色分别写入新 Run，不把斜杠命令交给模型解释，也不提供模型切换模式的工具。单独选择命令只改变草稿，不创建空任务。
- **作用域**：补充、恢复和换底保留该 Run 的策略；下一任务重新选择或使用默认值。命令不改变常驻角色、会话权限或全局设置。
- **执行**：Swarm 由默认的只读 Coordinator 组织获准的子任务；Lonewolf 由同一执行者独立完成，全程禁止委派。模式只提出下一步建议，不调度任务、不扩大权限。
- **工具**：Goal、Enhance 与 Handoff 是通用任务能力（Capabilities）。宿主按本轮授权装配 Toolbox，由 ToolBroker 逐次鉴权和分发，不为模式或角色另建工具表。
- **迁移**：不注册模式 Bot。旧内置 `@lonewolf` 仅作输入兼容，不保留第二条执行路径。`@swarm` 不作为内置别名。

本决议取代以 Bot 标签选择执行模式的设计，不代表现有运行时已经切换。解析、兼容与验收见[执行模式与 Run 通用工具设计](../designs/run_capabilities_and_execution_modes_design.md)。
