//! 只记录观测到的事实；读状态不扫描文件、触发构建或访问业务快照。
use crate::layout::LayoutNode;
use ewe_core::host::host_methods;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_RECORDS: usize = 500;
const PAGE_SIZE: usize = 100;

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn page(
    queue: &VecDeque<Value>,
    seq: u64,
    view: &str,
    block: &str,
    key: &str,
    since: u64,
) -> Value {
    let first = queue
        .front()
        .and_then(|d| d["seq"].as_u64())
        .unwrap_or(seq + 1);
    let mut items = queue
        .iter()
        .filter(|d| {
            d["seq"].as_u64().unwrap() > since
                && d["modKey"] == key
                && ((d["viewId"].is_null() && d["blockId"].is_null())
                    || (d["viewId"] == view && d["blockId"] == block))
        })
        .take(PAGE_SIZE + 1)
        .collect::<Vec<_>>();
    let more = items.len() > PAGE_SIZE;
    items.truncate(PAGE_SIZE);
    let next = if more {
        items.last().unwrap()["seq"].as_u64().unwrap()
    } else {
        seq
    };
    json!({"items":items,"next":next,"more":more,"earliest":first,"gap":since.saturating_add(1)<first})
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostCallOutcome {
    Ok,
    Denied,
    Failed,
}

#[derive(Default)]
struct Build {
    fingerprint: String,
    source: String,
    built: Option<String>,
    version: Option<String>,
    attempt: Value,
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Loading,
    Mounted,
    Error,
    RuntimeError,
    Parked,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename = "ewe:dev:slot", rename_all = "camelCase")]
pub struct Slot {
    pub view_id: String,
    pub block_id: String,
    pub mod_key: String,
    load_id: u64,
    revision: Option<String>,
    state: State,
    visible: bool,
    width: f64,
    height: f64,
}

#[derive(Default)]
pub struct Observations {
    instance_id: String,
    host_methods: std::collections::HashSet<String>,
    builds: HashMap<String, Build>,
    generation: u64,
    views: BTreeMap<String, HashMap<String, Slot>>,
    diagnostics: VecDeque<Value>,
    seq: u64,
    events: VecDeque<Value>,
    event_seq: u64,
}

impl Observations {
    pub fn new(instance_id: String, registered: Vec<String>) -> Self {
        let local = [
            host_methods::SNAPSHOT_READ,
            host_methods::STORAGE_GET,
            host_methods::STORAGE_SET,
            host_methods::STORAGE_REMOVE,
        ];
        Self {
            instance_id,
            host_methods: registered
                .into_iter()
                .chain(local.map(String::from))
                .collect(),
            ..Self::default()
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn source(&mut self, key: &str, fingerprint: &str) -> String {
        let b = self.builds.entry(key.into()).or_default();
        if b.fingerprint != fingerprint || b.source.is_empty() {
            self.generation += 1;
            b.source = format!("{}:r{}", self.instance_id, self.generation);
            b.fingerprint = fingerprint.into();
            b.attempt = json!({"revision":b.source,"status":"source_changed"});
            let rev = b.source.clone();
            self.push_event(json!({
                "kind": "source.changed",
                "modKey": key,
                "revision": rev,
                "viewId": Value::Null,
                "blockId": Value::Null,
            }));
            return rev;
        }
        b.source.clone()
    }

    pub fn built(&mut self, key: &str, revision: &str, version: &str) -> bool {
        let Some(b) = self.builds.get_mut(key).filter(|b| b.source == revision) else {
            return false;
        };
        b.built = Some(revision.into());
        b.version = Some(version.into());
        b.attempt = json!({"revision":revision,"phase":"bundle","status":"built"});
        self.push_event(json!({
            "kind": "build.completed",
            "modKey": key,
            "revision": revision,
            "phase": "bundle",
            "status": "ok",
            "viewId": Value::Null,
            "blockId": Value::Null,
        }));
        true
    }

    pub fn failed(&mut self, key: &str, revision: &str, phase: &'static str, message: &str) {
        let Some(b) = self.builds.get_mut(key).filter(|b| b.source == revision) else {
            return;
        };
        let diagnostic_id = self.seq + 1;
        b.attempt = json!({"revision":revision,"phase":phase,"status":"failed","diagnosticId":diagnostic_id});
        self.record(key, Some(revision), phase, message, None);
        self.push_event(json!({
            "kind": "build.completed",
            "modKey": key,
            "revision": revision,
            "phase": phase,
            "status": "failed",
            "diagnosticId": diagnostic_id,
            "viewId": Value::Null,
            "blockId": Value::Null,
        }));
    }

    fn record(
        &mut self,
        key: &str,
        revision: Option<&str>,
        phase: &str,
        message: &str,
        slot: Option<&Slot>,
    ) {
        self.seq += 1;
        self.diagnostics.push_back(json!({
            "seq":self.seq,"time":now_ms(),"modKey":key,"revision":revision,"phase":phase,
            "severity":"error","code":format!("{phase}_failed"),"message":message,
            "viewId":slot.map(|s| &s.view_id),"blockId":slot.map(|s| &s.block_id),"loadId":slot.map(|s| s.load_id)
        }));
        if self.diagnostics.len() > MAX_RECORDS {
            self.diagnostics.pop_front();
        }
    }

    fn push_event(&mut self, mut event: Value) {
        self.event_seq += 1;
        event["seq"] = json!(self.event_seq);
        event["time"] = json!(now_ms());
        self.events.push_back(event);
        if self.events.len() > MAX_RECORDS {
            self.events.pop_front();
        }
    }

    pub fn diagnostics(&self, view: &str, block: &str, key: &str, since: u64) -> Value {
        page(&self.diagnostics, self.seq, view, block, key, since)
    }

    pub fn events(&self, view: &str, block: &str, key: &str, since: u64) -> Value {
        page(&self.events, self.event_seq, view, block, key, since)
    }

    pub fn draft_event(
        &mut self,
        view: &str,
        block: &str,
        key: &str,
        kind: &'static str,
        revision: Option<&str>,
    ) {
        if view.is_empty() || block.is_empty() || key.is_empty() {
            return;
        }
        self.push_event(json!({
            "kind": kind,
            "modKey": key,
            "revision": revision,
            "viewId": view,
            "blockId": block,
        }));
    }

    pub fn host_call(
        &mut self,
        view: &str,
        block: &str,
        key: &str,
        method: &str,
        outcome: HostCallOutcome,
        elapsed_ms: u64,
    ) -> bool {
        let Some(slot) = self
            .views
            .get(view)
            .and_then(|slots| slots.get(block))
            .filter(|s| s.mod_key == key && s.state != State::Parked)
            .cloned()
        else {
            return false;
        };
        let (allowed, status) = match outcome {
            HostCallOutcome::Ok => (true, "ok"),
            HostCallOutcome::Denied => (false, "denied"),
            HostCallOutcome::Failed => (true, "failed"),
        };
        self.push_event(json!({
            "kind": "host.call",
            "modKey": slot.mod_key,
            "revision": slot.revision,
            "viewId": slot.view_id,
            "blockId": slot.block_id,
            "loadId": slot.load_id,
            "method": if self.host_methods.contains(method) {method} else {"unknown"},
            "allowed": allowed,
            "status": status,
            "elapsedMs": elapsed_ms,
        }));
        true
    }

    pub fn connected(&self, view: &str) -> bool {
        self.views.contains_key(view)
    }

    pub fn views(&self) -> Vec<String> {
        self.views.keys().cloned().collect()
    }
    pub fn connect(&mut self, id: &str) {
        self.views.insert(id.into(), HashMap::new());
    }
    pub fn disconnect(&mut self, id: &str) {
        self.views.remove(id);
    }

    pub fn receive(&mut self, view: &str, slot: Slot) {
        use State::*;
        let Some(slots) = self.views.get_mut(view) else {
            return;
        };
        if slot.view_id != view || slot.load_id == 0 || slot.width < 0. || slot.height < 0. {
            return;
        }
        let old = slots.get(&slot.block_id);
        if let Some(prev) = old {
            if slot.load_id < prev.load_id {
                return;
            }
            if slot.load_id == prev.load_id {
                if prev.mod_key != slot.mod_key
                    || (prev.revision.is_some() && prev.revision != slot.revision)
                {
                    return;
                }
                if !matches!(
                    (prev.state, slot.state),
                    (Loading, _) | (Mounted, RuntimeError) | (_, Parked)
                ) && prev.state != slot.state
                {
                    return;
                }
            }
        }
        let fresh = old.is_none_or(|s| s.load_id != slot.load_id);
        if fresh && !matches!(slot.state, Loading | Parked) {
            return;
        }
        if slot.state == Mounted && slot.revision.is_none() {
            return;
        }
        if slot.revision.is_some()
            && (fresh || old.is_some_and(|s| s.revision.is_none()))
            && self
                .builds
                .get(&slot.mod_key)
                .and_then(|b| b.built.as_ref())
                != slot.revision.as_ref()
        {
            return;
        }
        let changed = fresh || old.is_some_and(|s| s.state != slot.state);
        slots.insert(slot.block_id.clone(), slot.clone());
        if changed {
            let diagnostic_id = if matches!(slot.state, Error | RuntimeError) {
                let (phase, message) = if slot.state == Error {
                    ("mount", "Web 槽位加载失败")
                } else {
                    ("runtime", "NSH 运行时异常")
                };
                self.record(
                    &slot.mod_key,
                    slot.revision.as_deref(),
                    phase,
                    message,
                    Some(&slot),
                );
                Some(self.seq)
            } else {
                None
            };
            let event = match slot.state {
                Loading => json!({
                    "kind": "load.requested",
                    "modKey": slot.mod_key,
                    "revision": slot.revision,
                    "viewId": slot.view_id,
                    "blockId": slot.block_id,
                    "loadId": slot.load_id,
                }),
                Mounted => json!({
                    "kind": "mount.confirmed",
                    "modKey": slot.mod_key,
                    "revision": slot.revision,
                    "viewId": slot.view_id,
                    "blockId": slot.block_id,
                    "loadId": slot.load_id,
                    "visible": slot.visible && slot.width > 0. && slot.height > 0.,
                }),
                Error => json!({
                    "kind": "mount.failed",
                    "modKey": slot.mod_key,
                    "revision": slot.revision,
                    "viewId": slot.view_id,
                    "blockId": slot.block_id,
                    "loadId": slot.load_id,
                    "status": "failed",
                    "diagnosticId": diagnostic_id,
                }),
                RuntimeError => json!({
                    "kind": "runtime.error",
                    "modKey": slot.mod_key,
                    "revision": slot.revision,
                    "viewId": slot.view_id,
                    "blockId": slot.block_id,
                    "loadId": slot.load_id,
                    "status": "failed",
                    "diagnosticId": diagnostic_id,
                }),
                Parked => json!({
                    "kind": "slot.parked",
                    "modKey": slot.mod_key,
                    "revision": slot.revision,
                    "viewId": slot.view_id,
                    "blockId": slot.block_id,
                    "loadId": slot.load_id,
                }),
            };
            self.push_event(event);
        }
    }

    pub fn inspect(&self, view: &str, block: &str, key: &str) -> Value {
        let b = self.builds.get(key);
        let slot = self
            .views
            .get(view)
            .and_then(|v| v.get(block))
            .filter(|s| s.mod_key == key);
        let mut instance =
            json!({"modInstanceId":block,"state":"unknown","mountedRevision":null,"visible":null});
        if let Some(s) = slot {
            instance["loadId"] = json!(s.load_id);
            instance["state"] = json!(s.state);
            instance["width"] = json!(s.width);
            instance["height"] = json!(s.height);
            instance["visible"] =
                json!(s.state != State::Parked && s.visible && s.width > 0. && s.height > 0.);
            if s.state == State::Mounted {
                instance["mountedRevision"] = json!(s.revision);
            }
        }
        json!({"modKey":key,"sourceRevision":b.map(|b| &b.source),"builtRevision":b.and_then(|b| b.built.as_ref()),
               "builtVersion":b.and_then(|b| b.version.as_ref()),"latestAttempt":b.map(|b| &b.attempt),"instance":instance})
    }
}

/// 返回授权槽位到根节点的路径，不复制 props、设置或兄弟节点。
pub fn block_path(root: &LayoutNode, target: &str) -> Option<(String, Vec<Value>)> {
    use LayoutNode::*;
    let (kind, id, hidden, children, active) = match root {
        Row {
            id,
            hidden,
            children,
            ..
        } => ("row", id, hidden, children, None),
        Column {
            id,
            hidden,
            children,
            ..
        } => ("column", id, hidden, children, None),
        Stack {
            id,
            hidden,
            children,
            active,
            ..
        } => ("stack", id, hidden, children, Some(active)),
        Block {
            id,
            content,
            hidden,
            size,
            ..
        } => {
            if id != target {
                return None;
            }
            let key = content.mod_name()?;
            return Some((
                key.into(),
                vec![json!({"type":"block","id":id,"mod":key,"hidden":hidden,"size":size})],
            ));
        }
    };
    let (key, mut path) = children
        .iter()
        .find_map(|child| block_path(child, target))?;
    path.push(json!({"type":kind,"id":id,"hidden":hidden,"active":active}));
    Some((key, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(load: u64, rev: &str, state: &str) -> Slot {
        serde_json::from_value(
            json!({"type":"ewe:dev:slot","viewId":"v","blockId":"slot","modKey":"panel",
            "revision":rev,"loadId":load,"state":state,"width":240,"height":600,"visible":true}),
        )
        .unwrap()
    }

    #[test]
    fn failed_source_does_not_replace_mounted_evidence() {
        let mut obs = Observations::default();
        obs.connect("v");
        obs.connect("other");
        let rev = obs.source("panel", "a");
        assert!(obs.built("panel", &rev, "1.0"));
        obs.receive("v", receipt(1, &rev, "loading"));
        obs.receive("v", receipt(1, &rev, "mounted"));
        let bad = obs.source("panel", "b");
        obs.failed("panel", &bad, "bundle", "error");
        assert!(!obs.built("panel", &rev, "1.0"));
        let item = obs.inspect("v", "slot", "panel");
        assert_eq!(item["sourceRevision"], bad);
        assert_eq!(item["latestAttempt"]["status"], "failed");
        assert_eq!(item["builtRevision"], rev);
        assert_eq!(item["instance"]["mountedRevision"], rev);
        obs.receive("other", receipt(1, &rev, "mounted"));
        assert_eq!(
            obs.inspect("other", "slot", "panel")["instance"]["state"],
            "unknown"
        );
        obs.receive("v", receipt(2, &rev, "loading"));
        obs.receive("v", receipt(1, &rev, "mounted"));
        obs.receive("v", receipt(2, &bad, "mounted"));
        assert!(obs.inspect("v", "slot", "panel")["instance"]["mountedRevision"].is_null());
        obs.receive("v", receipt(2, &rev, "error"));
        obs.receive("v", receipt(2, &rev, "mounted"));
        assert_eq!(
            obs.inspect("v", "slot", "panel")["instance"]["state"],
            "error"
        );
        obs.disconnect("v");
        obs.receive("v", receipt(3, &rev, "loading"));
        assert_eq!(
            obs.inspect("v", "slot", "panel")["instance"]["state"],
            "unknown"
        );
    }

    #[test]
    fn diagnostics_are_bounded_and_report_cursor_gaps() {
        let mut obs = Observations::default();
        let rev = obs.source("panel", "a");
        for _ in 0..501 {
            obs.failed("panel", &rev, "bundle", "error");
        }
        let page = obs.diagnostics("v", "slot", "panel", 0);
        assert_eq!(page["earliest"], 2);
        assert_eq!(page["next"], 101);
        assert_eq!(page["gap"], true);
        let page = obs.diagnostics("v", "slot", "panel", 500);
        assert_eq!(page["gap"], false);
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn events_track_lifecycle_host_calls_drafts_and_scope_filters() {
        let mut obs = Observations::new("inst".into(), vec![host_methods::AGENT_ACTIVE_GET.into()]);
        obs.connect("v1");
        obs.connect("v2");
        let rev = obs.source("panel", "a");
        assert!(obs.built("panel", &rev, "1.0"));
        obs.source("other-mod", "x");
        // 未观察槽位不能记录宿主调用
        assert!(!obs.host_call(
            "v1",
            "slot",
            "panel",
            host_methods::STATE_GET,
            HostCallOutcome::Ok,
            3,
        ));
        let slot_for = |view: &str, block: &str, load: u64, state: &str| -> Slot {
            serde_json::from_value(json!({
                "type": "ewe:dev:slot", "viewId": view, "blockId": block, "modKey": "panel",
                "revision": rev, "loadId": load, "state": state,
                "width": 240, "height": 600, "visible": true,
            }))
            .unwrap()
        };
        obs.receive("v1", slot_for("v1", "slot", 1, "loading"));
        obs.receive("v1", slot_for("v1", "slot", 1, "mounted"));
        // 重复状态不产生冗余事件
        obs.receive("v1", slot_for("v1", "slot", 1, "mounted"));
        assert!(obs.host_call(
            "v1",
            "slot",
            "panel",
            host_methods::AGENT_ACTIVE_GET,
            HostCallOutcome::Ok,
            7,
        ));
        assert!(obs.host_call(
            "v1",
            "slot",
            "panel",
            "v1.secret.token",
            HostCallOutcome::Denied,
            1,
        ));
        assert!(obs.host_call(
            "v1",
            "slot",
            "panel",
            host_methods::STORAGE_GET,
            HostCallOutcome::Failed,
            4,
        ));
        // 错位槽位或 Mod 不匹配被拒绝
        assert!(!obs.host_call(
            "v1",
            "slot",
            "other-mod",
            host_methods::STATE_GET,
            HostCallOutcome::Ok,
            1,
        ));
        obs.receive("v1", slot_for("v1", "slot", 1, "runtime_error"));
        obs.receive("v1", slot_for("v1", "slot", 1, "parked"));
        // 停放槽位不再记录宿主调用
        assert!(!obs.host_call(
            "v1",
            "slot",
            "panel",
            host_methods::STATE_GET,
            HostCallOutcome::Ok,
            2,
        ));
        obs.draft_event("v1", "slot", "panel", "draft.checked", Some("cand-1"));
        obs.draft_event("", "slot", "panel", "draft.checked", None);
        let bad = obs.source("panel", "b");
        obs.failed("panel", &bad, "bundle", "secret syntax snippet");

        let v1 = obs.events("v1", "slot", "panel", 0);
        let items = v1["items"].as_array().unwrap();
        let kinds: Vec<&str> = items.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            vec![
                "source.changed",
                "build.completed",
                "load.requested",
                "mount.confirmed",
                "host.call",
                "host.call",
                "host.call",
                "runtime.error",
                "slot.parked",
                "draft.checked",
                "source.changed",
                "build.completed",
            ]
        );
        assert_eq!(items[4]["method"], host_methods::AGENT_ACTIVE_GET);
        assert_eq!(items[4]["allowed"], true);
        assert_eq!(items[4]["status"], "ok");
        assert_eq!(items[4]["elapsedMs"], 7);
        assert_eq!(items[5]["method"], "unknown");
        assert_eq!(items[5]["allowed"], false);
        assert_eq!(items[5]["status"], "denied");
        assert_eq!(items[6]["allowed"], true);
        assert_eq!(items[6]["status"], "failed");
        assert!(items[11].get("message").is_none());
        assert_eq!(items[11]["status"], "failed");

        // 其他视图/槽位只能看到授权 Mod 的全局构建事件，看不到 v1 的槽位、调用和草稿事件
        let v2 = obs.events("v2", "slot", "panel", 0);
        let v2_kinds: Vec<&str> = v2["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            v2_kinds,
            vec![
                "source.changed",
                "build.completed",
                "source.changed",
                "build.completed",
            ]
        );
        let other_block = obs.events("v1", "other", "panel", 0);
        assert_eq!(other_block["items"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn events_are_bounded_and_report_cursor_gaps() {
        let mut obs = Observations::default();
        for i in 0..501 {
            obs.draft_event(
                "v",
                "slot",
                "panel",
                "draft.checked",
                Some(&format!("c{i}")),
            );
        }
        let first_page = obs.events("v", "slot", "panel", 0);
        assert_eq!(first_page["earliest"], 2);
        assert_eq!(first_page["next"], 101);
        assert_eq!(first_page["more"], true);
        assert_eq!(first_page["gap"], true);
        assert_eq!(first_page["items"].as_array().unwrap().len(), 100);
        let tail = obs.events("v", "slot", "panel", 500);
        assert_eq!(tail["gap"], false);
        assert_eq!(tail["more"], false);
        assert_eq!(tail["next"], 501);
        assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    }
}
