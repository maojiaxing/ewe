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

impl<V: ModViewBuild> ModInstance<V> {
    /// 池化实例是否可直接复用：mod 名、构建号与布局 props 均需一致。
    /// 布局切换时桌面 renderer 重建布局树、新建 Slot，而池中实例仍持有旧 props；
    /// 布局 props 仅在子 Mod 首帧启动时注入，props 不匹配必须走候选先建后换重挂。
    pub fn matches(&self, mod_name: &str, build_number: u64, props: &Value) -> bool {
        self.mod_name == mod_name
            && self.view.build_number() >= build_number
            && &self.props == props
    }
}

/// 池化视图需能上报自身构建号，供复用判定使用。
pub trait ModViewBuild {
    fn build_number(&self) -> u64;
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

    pub fn get(&self, instance_id: &str) -> Option<Arc<ModInstance<V>>> {
        self.items.lock().unwrap().get(instance_id).cloned()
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

    /// 候选先建后换：先用 `spawn` 构建新实例，成功后再替换旧实例并返回被换出的旧实例。
    /// 若 `spawn` 失败，保留原有实例与快照/命令路由不变。
    ///
    /// 仅在 `spawn` 完成后才短暂加锁清理旧副本的 `snapshots`/`router`，避免调用方在
    /// `spawn` 内部推送初始状态（读取 `snapshots`）时与自身持锁发生同线程自死锁。
    pub fn replace<F>(
        &self,
        instance_id: &str,
        mod_name: &str,
        props: Value,
        snapshots: &Mutex<LiveSnapshotStore>,
        router: &Mutex<CopyCommandRouter>,
        spawn: F,
    ) -> anyhow::Result<(Arc<ModInstance<V>>, Option<Arc<ModInstance<V>>>)>
    where
        F: FnOnce(CopyId, Arc<Mutex<CopyStorage>>) -> anyhow::Result<V>,
    {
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
        let prev = self
            .items
            .lock()
            .unwrap()
            .insert(instance_id.to_string(), Arc::clone(&inst));
        if let Some(old) = &prev {
            snapshots.lock().unwrap().drop_copy(old.copy_id);
            router.lock().unwrap().drop_copy(old.copy_id);
        }
        Ok((inst, prev))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // 测试视图：模拟真实桌面 AppView/WebView 的构建号上报。
    struct TestView(u64);

    impl ModViewBuild for TestView {
        fn build_number(&self) -> u64 {
            self.0
        }
    }

    #[test]
    fn matches_requires_same_mod_build_and_props() {
        let inst = ModInstance::<TestView> {
            copy_id: next_copy_id(),
            instance_id: "navigator".into(),
            mod_name: "navigator".into(),
            props: json!({}),
            storage: Arc::new(Mutex::new(
                CopyStorage::open(&std::env::temp_dir(), "navigator", &json!({})).unwrap(),
            )),
            view: TestView(3),
        };

        // 完全一致：可复用
        assert!(inst.matches("navigator", 3, &json!({})));
        // 槽位上报构建号更低（池实例更新）：仍可复用
        assert!(inst.matches("navigator", 2, &json!({})));
        // mod 名不同：不可复用
        assert!(!inst.matches("toolbox", 3, &json!({})));
        // 池实例构建号低于最新构建（热重编后）：不可复用
        assert!(!inst.matches("navigator", 4, &json!({})));
        // 布局 props 不同（main -> studio 切换）：不可复用
        assert!(!inst.matches(
            "navigator",
            3,
            &json!({ "variant": "studio", "surfaceStackId": "studio-surface" })
        ));
    }

    #[test]
    fn replace_keeps_previous_instance_when_candidate_fails() {
        let dir = std::env::temp_dir().join(format!("ewe-pool-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = ModInstancePool::new(&dir);
        let snaps = Mutex::new(LiveSnapshotStore::new());
        let router = Mutex::new(CopyCommandRouter::new());

        let v1 = pool
            .get_or_spawn("toolbox", "stats", json!({}), |_, _| Ok("v1"))
            .unwrap();
        assert_eq!(v1.view, "v1");

        // 候选失败时必须保留原实例，且不销毁原 copy_id
        let err = pool.replace("toolbox", "stats", json!({}), &snaps, &router, |_, _| {
            anyhow::bail!("verify failed")
        });
        assert!(err.is_err());
        let still_v1 = pool
            .get_or_spawn("toolbox", "stats", json!({}), |_, _| Ok("unexpected"))
            .unwrap();
        assert_eq!(still_v1.view, "v1");
        assert_eq!(still_v1.copy_id, v1.copy_id);

        // 候选成功时原子替换并返回旧实例供调用方安全停止；
        // 且 spawn 回调内读取 snapshots/router 不会与 replace 发生同线程自死锁。
        let (v2, prev) = pool
            .replace("toolbox", "stats", json!({}), &snaps, &router, |_, _| {
                let _ = snaps.lock().unwrap().get("tasks");
                drop(router.lock().unwrap());
                Ok("v2")
            })
            .unwrap();
        assert_eq!(v2.view, "v2");
        assert_eq!(prev.unwrap().copy_id, v1.copy_id);

        // 同槽位切换到不同 Mod（如正式启用/回退）时可通过 get 检测并原子替换
        assert_eq!(pool.get("toolbox").unwrap().mod_name, "stats");
        let (v3, prev2) = pool
            .replace("toolbox", "toolbox", json!({}), &snaps, &router, |_, _| {
                Ok("placeholder")
            })
            .unwrap();
        assert_eq!(v3.mod_name, "toolbox");
        assert_eq!(prev2.unwrap().mod_name, "stats");
        assert_eq!(pool.get("toolbox").unwrap().mod_name, "toolbox");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
