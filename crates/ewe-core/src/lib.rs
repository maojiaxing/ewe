//! `ewe-core`：平台无关、后端无关的业务领域核心与宿主能力总线。
//!
//! 职责边界：
//! - `host`：统一 `HostModule` / `HostRegistry` 能力分发总线（Desktop 与 Web 共用）
//! - `bridge`：外部系统桥接抽象契约（`Bridge` trait、`DomainEvent`、`TerminalStatus`、`AgentTurnState`）
//! - `snapshot` & `copy_store`：按需脏检测 `LiveSnapshotStore` 与 `COPY_SEQ` 副本存储隔离
//! - `project` / `bot` / `terminal` / `agent`：项目、角色 Bot、终端会话与 Agent 对话领域模型

pub mod agent;
pub mod bot;
pub mod bridge;
pub mod copy_store;
pub mod host;
pub mod memory;
pub mod model_families;
pub mod orchestrator;
pub mod project;
pub mod snapshot;
pub mod task;
pub mod terminal;
pub mod trust;
