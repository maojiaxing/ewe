//! `ewe-core`：平台无关、后端无关的业务领域核心与宿主能力总线。
//!
//! 职责边界：
//! - `host`：统一 `HostModule` / `HostRegistry` 能力分发总线（Desktop 与 Web 共用）
//! - `bridge`：外部系统桥接抽象契约（`Bridge` trait、`DomainEvent`、`TerminalStatus`、`AgentTurnState`）
//! - `snapshot` & `copy_store`：按需脏检测 `LiveSnapshotStore` 与 `COPY_SEQ` 副本存储隔离
//! - `project` / `bot` / `terminal` / `agent`：项目、角色 Bot、终端会话与 Agent 对话领域模型

pub mod agent;
pub mod artifacts;
pub mod bot;
pub mod bridge;
pub mod commands;
pub mod copy_store;
pub mod git;
pub mod host;
pub mod memory;
pub mod model_families;
pub mod orchestrator;
pub mod project;
pub mod skills;
pub mod snapshot;
pub mod task;
pub mod terminal;
pub mod trust;
pub mod turn_scheduler;

/// 校验用于路径拼接的安全标识符：仅允许 ASCII 字母、数字、`-`、`_`，长度 1..=96，
/// 禁止 `/`, `\`, `..` 等路径穿越或绝对路径字符。
pub fn validate_safe_id(label: &str, id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 96
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "非法的 {label}: {id}"
    );
    Ok(())
}
