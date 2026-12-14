//! 跨端 Mod 生命周期与构建子系统：
//! - `sync`：`installed.json` 指纹同步与 `frame/` 强制重建
//! - `sdk`：`ewe` Mod SDK 注入与 `ewe.d.ts` 类型声明管理
//! - `pool`：按 `block.id` 跨布局保活的运行实例池
//! - `builder`（feature = `bundler`）：TSX -> JS bundle 编译与权限审计（Desktop & Web 共用），
//!   开启 feature = `nshpkg` 时可进一步签名打包 `.nshpkg`

pub mod pool;
pub mod sdk;
pub mod sync;

#[cfg(feature = "bundler")]
pub mod builder;
#[cfg(feature = "nshpkg")]
pub mod signer;
#[cfg(all(target_arch = "wasm32", feature = "wasm"))]
pub mod wasm;
