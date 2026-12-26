//! 跨端扩展生命周期与构建子系统：
//! - `sync`：`installed.json` 指纹同步与 `frame/` 强制重建
//! - `sdk`：`ewe` Extension SDK 注入与 `ewe.d.ts` 类型声明管理
//! - `instances`：单树宿主侧实例路由与历史存储路径兼容
//! - `builder`（feature = `bundler`）：TSX -> JS bundle 编译与单树构建，
//!   开启 feature = `nshpkg` 时可进一步签名打包 `.nshpkg`

pub mod instances;
pub mod sdk;
pub mod sync;

#[cfg(feature = "bundler")]
pub mod builder;
#[cfg(feature = "bundler")]
pub mod catalog;
#[cfg(feature = "bundler")]
pub mod extensions;
#[cfg(feature = "nshpkg")]
pub mod signer;
