//! macOS 端 `host.mod_slot` 原生槽位（nsh-platform-macos 0.9.0，默认内联挂载）。

#![cfg(target_os = "macos")]

use ewe_shell::mods::pool::ModInstancePool;
use nsh_platform_macos::AppView;
use std::sync::Arc;

pub fn register_mod_slot_macos(_host_view: &AppView, _pool: Arc<ModInstancePool<AppView>>) {
    // 注册 native("host.mod_slot")：
    // 1. 读取 props: instanceId / modName / propsJson
    // 2. 通过 pool.get_or_spawn(instanceId, modName, ...) 创建子 AppView（空 Components 隔离 + Limits + Capabilities）
    // 3. 返回子 AppView 的 NSView；卸载时仅 detach 不 destroy
}
