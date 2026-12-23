//! `ewe-shell`：Desktop 与 Web 共同复用的跨端 UI 壳层。
//!
//! 统一收拢全部 UI 壳层职责：
//! - `paths`：遵循 XDG Base Directory 规范的 config / data / state / cache 目录解析与种子初始化
//! - `layout`：声明式布局树、校验、热重载 + `last_good` 回滚、XDG state 调和、`options/set`、`PaneFrame`
//! - `theme`：统一主题管理、三级优先级解析、23 个语义 Token 自动推导、`settings.json` 持久化
//! - `keys`：统一快捷键绑定（`keys.json` 解析与命令映射，Desktop & Web 共享）
//! - `mods`：`installed.json` 指纹同步、`ModInstancePool` 保活池、跨端 Mod 编译审计（可选 `.nshpkg` 签名）
//! - `engine` & `module`：`ShellEngine` 与 `ShellModule`（向 `ewe-core::HostRegistry` 注册全部 UI 能力）

pub mod chrome;
pub mod devtools;
#[cfg(feature = "bundler")]
pub mod draft;
pub mod engine;
pub mod gateway;
pub mod keys;
pub mod layout;
pub mod mods;
pub mod module;
pub mod paths;
pub mod theme;
pub mod watcher;
pub mod workspace;
