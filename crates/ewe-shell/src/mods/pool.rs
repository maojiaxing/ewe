//! 基于 `block.id` 的 Mod 实例保活池（桌面 AppView 与 Web 侧均可复用）：
//! - 跨布局切换（main <-> focus）时复用同一运行实例；
//! - 为每个运行实例分配唯一 `CopyId`（`COPY_SEQ`）与按 `props` 哈希隔离的 `CopyStorage`；
//! - 结合 `LiveSnapshotStore` 仅向真正读过变更主题的副本推送脏通知。

use ewe_core::{
    copy_store::{CopyCommandRouter, CopyId, CopyStorage, next_copy_id},
    snapshot::LiveSnapshotStore,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub struct ModInstance<V> {
    pub copy_id: CopyId,
    pub instance_id: String,
    pub mod_name: String,
    pub props: Value,
    pub storage: Arc<Mutex<CopyStorage>>,
    pub view: V,
}

pub struct ModInstancePool<V> {
    data_dir: PathBuf,
    items: Mutex<HashMap<String, Arc<ModInstance<V>>>>,
}

impl<V> ModInstancePool<V> {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            items: Mutex::new(HashMap::new()),
        }
    }

    pub fn get_or_spawn<F>(
        &self,
        instance_id: &str,
        mod_name: &str,
        props: Value,
        spawn: F,
    ) -> anyhow::Result<Arc<ModInstance<V>>>
    where
        F: FnOnce(CopyId, Arc<Mutex<CopyStorage>>) -> anyhow::Result<V>,
    {
        let mut map = self.items.lock().unwrap();
        if let Some(existing) = map.get(instance_id) {
            return Ok(Arc::clone(existing));
        }

        let copy_id = next_copy_id();
        let storage = Arc::new(Mutex::new(CopyStorage::open(
            &self.data_dir,
            mod_name,
            &props,
        )?));
        let view = spawn(copy_id, Arc::clone(&storage))?;

        let inst = Arc::new(ModInstance {
            copy_id,
            instance_id: instance_id.to_string(),
            mod_name: mod_name.to_string(),
            props,
            storage,
            view,
        });
        map.insert(instance_id.to_string(), Arc::clone(&inst));
        Ok(inst)
    }

    /// 仅对 `LiveReads` 命中的脏副本执行回调，避免全量广播重绘。
    pub fn notify_dirty_copies<F>(&self, snapshots: &mut LiveSnapshotStore, emit: F) -> usize
    where
        F: Fn(&ModInstance<V>, &[String]),
    {
        let instances: Vec<Arc<ModInstance<V>>> =
            self.items.lock().unwrap().values().cloned().collect();
        let mut notified = 0;
        for inst in instances {
            let dirty = snapshots.changed_topics(inst.copy_id);
            if !dirty.is_empty() {
                emit(&inst, &dirty);
                snapshots.ack_topics(inst.copy_id, &dirty);
                notified += 1;
            }
        }
        notified
    }

    /// 卸载实例并同步清理其 `LiveReads` 与命令队列。
    pub fn remove(
        &self,
        instance_id: &str,
        snapshots: &mut LiveSnapshotStore,
        router: &mut CopyCommandRouter,
    ) -> Option<Arc<ModInstance<V>>> {
        let removed = self.items.lock().unwrap().remove(instance_id);
        if let Some(inst) = &removed {
            snapshots.drop_copy(inst.copy_id);
            router.drop_copy(inst.copy_id);
        }
        removed
    }

    pub fn for_each<F: Fn(&ModInstance<V>)>(&self, f: F) {
        for inst in self.items.lock().unwrap().values() {
            f(inst);
        }
    }
}
