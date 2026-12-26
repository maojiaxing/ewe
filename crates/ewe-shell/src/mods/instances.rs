//! 单树实例路由。一个宿主的所有视图共用一个路由表；`view_id` 来自宿主通道，
//! 不能从业务 RPC 中取。实例标识只用于路由，不是同一 VM 内的扩展权限边界。

use crate::paths::EwePaths;
use anyhow::{Context, Result, ensure};
use ewe_core::{
    copy_store::{CopyCommandRouter, CopyId, CopyStorage, copy_store_path, next_copy_id},
    snapshot::LiveSnapshotStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, hash_map::Entry};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
pub enum InstancePlatform {
    Desktop,
    Web,
}

/// 宿主返回给面板的路由信息。全局唯一的 CopyId 同时充当挂载代次。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstanceRoute {
    pub ext_key: String,
    pub copy_key: String,
    pub generation: u64,
}

struct Mounted {
    view_id: String,
    route: InstanceRoute,
    path: PathBuf,
}

pub struct InstanceRouter {
    platform: InstancePlatform,
    root: PathBuf,
    mounts: HashMap<CopyId, Mounted>,
    stores: HashMap<PathBuf, CopyStorage>,
    commands: Arc<Mutex<CopyCommandRouter>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
}

impl InstanceRouter {
    pub fn new(
        paths: &EwePaths,
        platform: InstancePlatform,
        commands: Arc<Mutex<CopyCommandRouter>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
    ) -> Self {
        // Desktop 历史上由 copy_store_path 再追加一次 mods-data。
        let root = match platform {
            InstancePlatform::Desktop => paths.mods_data_dir(),
            InstancePlatform::Web => paths.data_dir.clone(),
        };
        Self {
            platform,
            root,
            mounts: HashMap::new(),
            stores: HashMap::new(),
            commands,
            snapshots,
        }
    }

    /// 仅供宿主按已批准的清单和原布局登记（props 不含运行时注入字段），不可暴露为业务 RPC。
    /// 调用方先提交旧实例的防抖草稿；新存储打开失败不会撤销旧挂载。
    pub fn mount(
        &mut self,
        view_id: &str,
        ext_key: &str,
        copy_key: &str,
        layout_props: &Value,
        shown: bool,
    ) -> Result<InstanceRoute> {
        let name = ext_key.strip_prefix("frame/").unwrap_or(ext_key);
        ensure!(
            !view_id.trim().is_empty()
                && !copy_key.trim().is_empty()
                && !name.trim().is_empty()
                && !name.starts_with('.')
                && !name.contains(['/', '\\', '\0', ':']),
            "无效的视图、扩展或副本键"
        );
        let web_props;
        let props = match self.platform {
            InstancePlatform::Desktop => layout_props,
            InstancePlatform::Web => {
                web_props = json!({ "copyId": copy_key });
                &web_props
            }
        };
        let path = copy_store_path(&self.root, ext_key, props);
        if let Entry::Vacant(entry) = self.stores.entry(path.clone()) {
            entry.insert(CopyStorage::open(&self.root, ext_key, props)?);
        }

        // 一个视图的同一槽位即使换了扩展也要撤销上一代。
        let previous = self.mounts.iter().find_map(|(&id, m)| {
            (m.view_id == view_id && m.route.copy_key == copy_key).then_some(id)
        });
        let id = next_copy_id();
        let route = InstanceRoute {
            ext_key: ext_key.into(),
            copy_key: copy_key.into(),
            generation: id.0,
        };
        self.mounts.insert(
            id,
            Mounted {
                view_id: view_id.into(),
                route: route.clone(),
                path,
            },
        );
        if let Some(old) = previous {
            self.remove(old);
        }
        self.commands.lock().unwrap().set_shown(id, shown);
        Ok(route)
    }

    pub fn resolve(&self, view_id: &str, route: &InstanceRoute) -> Result<CopyId> {
        let id = CopyId(route.generation);
        ensure!(
            self.mounts
                .get(&id)
                .is_some_and(|m| m.view_id == view_id && &m.route == route),
            "未登记或已过期的扩展实例"
        );
        Ok(id)
    }

    /// 每次读写时重新验证；不向异步调用方交出可在卸载后继续使用的 Arc。
    pub fn storage(&mut self, view_id: &str, route: &InstanceRoute) -> Result<&mut CopyStorage> {
        let id = self.resolve(view_id, route)?;
        self.stores
            .get_mut(&self.mounts[&id].path)
            .context("副本存储未打开")
    }

    pub fn send_command(
        &self,
        view_id: &str,
        route: &InstanceRoute,
        command: Value,
    ) -> Result<bool> {
        let id = self.resolve(view_id, route)?;
        Ok(self.commands.lock().unwrap().send_to(id, command))
    }

    pub fn next_command(&self, view_id: &str, route: &InstanceRoute) -> Result<Option<Value>> {
        let id = self.resolve(view_id, route)?;
        Ok(self.commands.lock().unwrap().next_command(id))
    }

    pub fn read_snapshot(
        &self,
        view_id: &str,
        route: &InstanceRoute,
        topic: &str,
    ) -> Result<Value> {
        let id = self.resolve(view_id, route)?;
        ensure!(self.commands.lock().unwrap().is_shown(id), "扩展实例已隐藏");
        Ok(self.snapshots.lock().unwrap().read(id, topic))
    }

    pub fn set_shown(&mut self, view_id: &str, route: &InstanceRoute, shown: bool) -> Result<()> {
        let id = self.resolve(view_id, route)?;
        if shown {
            self.commands.lock().unwrap().set_shown(id, true);
        } else {
            // drop_copy 同时取消可见标记并清空队列，保留存储以便提交草稿。
            self.clear_runtime(id);
        }
        Ok(())
    }

    pub fn unmount(&mut self, view_id: &str, route: &InstanceRoute) -> Result<()> {
        let id = self.resolve(view_id, route)?;
        self.remove(id);
        Ok(())
    }

    pub fn drop_view(&mut self, view_id: &str) {
        let ids: Vec<_> = self
            .mounts
            .iter()
            .filter_map(|(&id, m)| (m.view_id == view_id).then_some(id))
            .collect();
        for id in ids {
            self.remove(id);
        }
    }

    fn remove(&mut self, id: CopyId) {
        self.clear_runtime(id);
        let old = self.mounts.remove(&id).unwrap();
        if !self.mounts.values().any(|m| m.path == old.path) {
            self.stores.remove(&old.path);
        }
    }

    fn clear_runtime(&self, id: CopyId) {
        self.commands.lock().unwrap().drop_copy(id);
        self.snapshots.lock().unwrap().drop_copy(id);
    }
}

impl Drop for InstanceRouter {
    fn drop(&mut self) {
        for &id in self.mounts.keys() {
            self.clear_runtime(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn paths() -> EwePaths {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        EwePaths {
            data_dir: std::env::temp_dir()
                .join(format!("ewe-instances-{}-{nonce}", std::process::id())),
            config_dir: PathBuf::new(),
            state_dir: PathBuf::new(),
            cache_dir: PathBuf::new(),
        }
    }

    fn router(paths: &EwePaths, platform: InstancePlatform) -> InstanceRouter {
        InstanceRouter::new(paths, platform, Arc::default(), Arc::default())
    }

    #[test]
    fn only_live_routes_in_the_bound_view_can_access_a_copy() -> Result<()> {
        let paths = paths();
        let mut r = router(&paths, InstancePlatform::Web);
        let a = r.mount("a", "conversation", "pane-chat", &Value::Null, true)?;
        let b = r.mount("b", "conversation", "pane-chat", &Value::Null, true)?;
        let id = r.resolve("a", &a)?;
        assert_ne!(id, r.resolve("b", &b)?);
        assert!(r.storage("b", &a).is_err());
        assert!(r.next_command("b", &a).is_err());
        let mut forged = a.clone();
        forged.ext_key = "../other".into();
        assert!(r.storage("a", &forged).is_err());
        forged.ext_key = a.ext_key.clone();
        forged.copy_key = "other".into();
        assert!(r.resolve("a", &forged).is_err());
        assert!(!paths.data_dir.exists());

        assert!(r.send_command("a", &a, json!(1))?);
        assert_eq!(r.next_command("b", &b)?, None);
        r.read_snapshot("a", &a, "theme")?;
        r.set_shown("a", &a, false)?;
        assert!(!r.send_command("a", &a, json!(2))?);
        assert!(r.read_snapshot("a", &a, "theme").is_err());
        r.snapshots.lock().unwrap().publish("theme", json!(1));
        assert!(!r.snapshots.lock().unwrap().snapshot_changed(id));
        r.set_shown("a", &a, true)?;
        assert_eq!(r.next_command("a", &a)?, None);
        r.read_snapshot("a", &a, "theme")?;
        assert!(r.send_command("a", &a, json!(3))?);
        let new = r.mount("a", "conversation", "pane-chat", &Value::Null, true)?;
        assert!(r.storage("a", &a).is_err());
        assert!(r.next_command("a", &a).is_err());
        assert!(r.send_command("a", &a, json!(4)).is_err());
        assert!(r.unmount("a", &a).is_err());
        assert_eq!(r.next_command("a", &new)?, None);
        assert_eq!(r.commands.lock().unwrap().next_command(id), None);
        r.snapshots.lock().unwrap().publish("theme", json!(2));
        assert!(!r.snapshots.lock().unwrap().snapshot_changed(id));
        r.drop_view("a");
        assert!(r.storage("a", &new).is_err());
        assert!(r.send_command("b", &b, json!(5))?);
        assert_eq!(r.next_command("b", &b)?, Some(json!(5)));
        r.unmount("b", &b)?;
        assert!(r.stores.is_empty());
        Ok(())
    }

    #[test]
    fn failed_replacement_keeps_the_old_frame_mounted() -> Result<()> {
        let paths = paths();
        let mut r = router(&paths, InstancePlatform::Desktop);
        let frame = r.mount("a", "frame/settings", "frame:settings", &Value::Null, true)?;
        assert_eq!(
            r.storage("a", &frame)?.path(),
            paths
                .data_dir
                .join("mods-data/mods-data/frame-settings/store.json")
        );
        let blocked = copy_store_path(&paths.mods_data_dir(), "other", &Value::Null);
        std::fs::create_dir_all(&blocked)?;
        assert!(
            r.mount("a", "other", "frame:settings", &Value::Null, true)
                .is_err()
        );
        assert!(r.send_command("a", &frame, json!("focus"))?);
        std::fs::remove_dir(&blocked)?;
        r.mount("a", "other", "frame:settings", &Value::Null, true)?;
        assert!(r.storage("a", &frame).is_err());
        std::fs::remove_dir_all(paths.data_dir)?;
        Ok(())
    }

    #[test]
    fn old_pane_chat_files_round_trip_and_only_equal_paths_share_storage() -> Result<()> {
        let paths = paths();
        let props = json!({"sideSlotId": "workspace-side"});
        for platform in [InstancePlatform::Desktop, InstancePlatform::Web] {
            let (root, hash_input) = match platform {
                InstancePlatform::Desktop => (paths.mods_data_dir(), props.clone()),
                InstancePlatform::Web => (paths.data_dir.clone(), json!({"copyId": "pane-chat"})),
            };
            let old = || CopyStorage::open(&root, "conversation", &hash_input);
            old()?.set("draft", json!("old"))?;
            let mut r = router(&paths, platform);
            let a = r.mount("a", "conversation", "pane-chat", &props, true)?;
            let other = r.mount("a", "conversation", "other", &props, true)?;
            let b = r.mount("b", "conversation", "pane-chat", &props, true)?;
            assert_eq!(r.storage("a", &a)?.get("draft"), Some(json!("old")));
            r.storage("a", &a)?.set("draft", json!("new"))?;
            assert_eq!(r.storage("b", &b)?.get("draft"), Some(json!("new")));
            assert!(r.send_command("a", &a, json!("focus"))?);
            assert_eq!(r.next_command("a", &other)?, None);
            assert_eq!(r.next_command("a", &a)?, Some(json!("focus")));
            let switched = r.mount("a", "conversation", "pane-chat", &json!({}), true)?;
            match platform {
                InstancePlatform::Desktop => {
                    assert_eq!(r.storage("a", &other)?.get("draft"), Some(json!("new")));
                    assert_eq!(
                        r.storage("a", &switched)?.path(),
                        paths
                            .data_dir
                            .join("mods-data/mods-data/conversation/store.json")
                    );
                    assert_eq!(r.storage("a", &switched)?.get("draft"), None);
                }
                InstancePlatform::Web => {
                    assert_eq!(r.storage("a", &other)?.get("draft"), None);
                    assert_eq!(r.storage("a", &switched)?.get("draft"), Some(json!("new")));
                }
            }
            drop(r);
            assert_eq!(old()?.get("draft"), Some(json!("new")));
        }
        std::fs::remove_dir_all(paths.data_dir)?;
        Ok(())
    }
}
