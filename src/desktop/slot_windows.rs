//! Windows 端 `host.mod_slot` 原生槽位（nsh-platform-windows 0.9.0，含 #4153 默认内联挂载）。

#![cfg(target_os = "windows")]

use ewe_shell::mods::pool::ModInstancePool;
use nsh_platform_windows::AppView;
use std::sync::Arc;

pub fn register_mod_slot_windows(_host_view: &AppView, _pool: Arc<ModInstancePool<AppView>>) {
    // 注册 native("host.mod_slot")：
    // 1. 读取 props: instanceId / modName / propsJson
    // 2. 通过 pool.get_or_spawn(instanceId, modName, ...) 创建子 AppView（空 Components 隔离 + Limits + Capabilities）
    // 3. 返回子 AppView 的子 HWND；卸载时仅隐藏/detach 不 destroy
}
