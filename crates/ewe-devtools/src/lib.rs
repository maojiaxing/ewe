//! Local DevTools runtime for ewe: inspect socket, headless CDP verification & capture,
//! isolated preview, draft build-check, and trusted activation/recovery.
//!
//! Extracted from `ewe-platform` on top of `ewe-core` and `ewe-shell`, decoupled from
//! platform UI/HTTP crates via [`runtime_hooks`].

pub mod runtime_hooks;

pub mod activation;
pub mod headless;
pub mod inspect_socket;
pub mod preview;
pub mod preview_http;
pub mod preview_worker;
pub mod service;
pub mod telemetry;

mod drafts;
mod verify;
mod workbench;

pub use runtime_hooks::{BoxFuture, DevContext, ModBuildHook, WebRuntimeHook};

pub use activation::{RecoveryOutcome, recover_pending_activation};
pub use preview::DesktopReviewWindow;
pub use service::{AgentSessionHandle, SharedDevTools, start_shared};
