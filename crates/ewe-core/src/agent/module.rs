//! `AgentModule`：向 `HostRegistry` 注册全部 `v1.agent.*`、`v1.agent.subagent.*` 与 `v1.activity.list` 能力。

use super::{
    AgentManager, Conversation, DevSessionPromptContext, IncomingAttachment,
    MAX_ATTACHMENT_BYTES, MAX_ORCHESTRATION_DEPTH, SessionScope, SubagentCarrier,
    SystemNoticeLevel, THREAD_TYPE_CHAT, THREAD_TYPE_PROJECT, ToolStep, decode_attachment_data,
    describe_attachments, is_studio_bot_tag, mime_ext, sanitize_attachment_name,
    streams::{
        ActiveStreamMap, SessionStreamMap, ensure_session_stream, execute_idle_parent_auto_resume,
        pick_ready_profile, spawn_turn_stream_consumer_with_session_streams, subagent_stream_key,
    },
    write_attachments,
};
use crate::{
    bot::BotStore,
    bridge::{AgentTurnState, Bridge, BridgeStreamOutgoing, TurnControlDecision},
    host::{HostModule, HostRegistry, host_methods},
    orchestrator::{OrchestratorEndpoint, SubagentWaitEvent, TurnTokenSpec},
    project::ProjectStore,
    snapshot::LiveSnapshotStore,
};
use anyhow::{Context, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct AgentModule {
    manager: Arc<Mutex<AgentManager>>,
    projects: Arc<Mutex<ProjectStore>>,
    bots: Arc<Mutex<BotStore>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    bridge: Option<Arc<dyn Bridge>>,
    active_streams: ActiveStreamMap,
    session_streams: SessionStreamMap,
    memory: Option<Arc<crate::memory::MemoryStore>>,
    model_families: Option<Arc<Mutex<crate::model_families::ModelFamilyStore>>>,
    model_catalog: Option<Arc<Mutex<crate::model_families::ModelCatalogStore>>>,
    trust: Option<Arc<Mutex<crate::trust::ProjectTrustStore>>>,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
    attachments_root: Option<PathBuf>,
}

impl AgentModule {
    pub fn new(
        manager: Arc<Mutex<AgentManager>>,
        projects: Arc<Mutex<ProjectStore>>,
        bots: Arc<Mutex<BotStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        bridge: Option<Arc<dyn Bridge>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::new_with_streams(
            manager,
            projects,
            bots,
            snapshots,
            bridge,
            Arc::new(Mutex::new(HashMap::new())),
            on_changed,
        )
    }

    pub fn new_with_streams(
        manager: Arc<Mutex<AgentManager>>,
        projects: Arc<Mutex<ProjectStore>>,
        bots: Arc<Mutex<BotStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        bridge: Option<Arc<dyn Bridge>>,
        active_streams: ActiveStreamMap,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            manager,
            projects,
            bots,
            snapshots,
            bridge,
            active_streams,
            session_streams: SessionStreamMap::new(),
            memory: None,
            model_families: None,
            model_catalog: None,
            trust: None,
            orchestrator: None,
            on_changed,
            attachments_root: None,
        }
    }

    pub fn with_session_streams(mut self, session_streams: SessionStreamMap) -> Self {
        self.session_streams = session_streams;
        self
    }

    pub fn with_memory(mut self, memory: Arc<crate::memory::MemoryStore>) -> Self {
        self.memory = Some(memory);
        self
    }

    pub fn with_model_families(
        mut self,
        model_families: Arc<Mutex<crate::model_families::ModelFamilyStore>>,
        model_catalog: Arc<Mutex<crate::model_families::ModelCatalogStore>>,
        trust: Arc<Mutex<crate::trust::ProjectTrustStore>>,
    ) -> Self {
        self.model_families = Some(model_families);
        self.model_catalog = Some(model_catalog);
        self.trust = Some(trust);
        self
    }

    pub fn with_orchestrator(mut self, orchestrator: Arc<OrchestratorEndpoint>) -> Self {
        self.orchestrator = Some(orchestrator);
        self
    }

    pub fn with_attachments_root(mut self, root: PathBuf) -> Self {
        self.attachments_root = Some(root);
        self
    }
}

impl HostModule for AgentModule {
    fn name(&self) -> &'static str {
        "agent"
    }

    fn register(&self, reg: &mut HostRegistry) {
        // 1. v1.agent.history
        {
            let manager = Arc::clone(&self.manager);
            reg.register_method(
                host_methods::AGENT_HISTORY,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    Box::pin(async move {
                        let guard = manager.lock().unwrap();
                        if let Some(id) = payload["conversationId"].as_str() {
                            Ok(guard
                                .get(id)
                                .unwrap_or_else(|| Conversation::new(id))
                                .to_broadcast_json())
                        } else {
                            let list: Vec<Value> = guard
                                .sessions()
                                .into_iter()
                                .map(|c| c.to_broadcast_json())
                                .collect();
                            Ok(json!(list))
                        }
                    })
                }),
            );
        }

        // 2. v1.agent.active.get
        {
            let manager = Arc::clone(&self.manager);
            reg.register_method(
                host_methods::AGENT_ACTIVE_GET,
                Arc::new(move |_| {
                    let manager = Arc::clone(&manager);
                    Box::pin(async move { Ok(manager.lock().unwrap().active_state_json()) })
                }),
            );
        }

        // 3. v1.agent.active.set
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let session_streams = self.session_streams.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_ACTIVE_SET,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let session_streams = session_streams.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"].as_str();
                        let project_id = payload["projectId"].as_str().map(str::to_string);
                        let scope = payload
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .and_then(SessionScope::parse);
                        let thread_type = payload
                            .get("threadType")
                            .or_else(|| payload.get("thread_type"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let (state, session_attach_id) = {
                            let mut guard = manager.lock().unwrap();
                            guard.select_session_with_scope(
                                conversation_id,
                                project_id,
                                scope,
                                thread_type,
                            );
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            let active_id = guard.active_conversation_id().to_string();
                            let need_session_attach = !session_streams.is_attached(&active_id)
                                && guard.conversations.get(&active_id).is_some_and(|r| {
                                    r.backend_session_id.is_some()
                                        && guard.has_active_embedded_subagents(&active_id)
                                });
                            (
                                guard.active_state_json(),
                                need_session_attach.then_some(active_id),
                            )
                        };
                        on_changed();
                        if let (Some(cid), Some(br)) = (session_attach_id, bridge) {
                            let mgr = Arc::clone(&manager);
                            let snaps = Arc::clone(&snapshots);
                            let sstreams = session_streams.clone();
                            let notify = Arc::clone(&on_changed);
                            tokio::spawn(async move {
                                let _ = ensure_session_stream(cid, br, mgr, snaps, sstreams, notify)
                                    .await;
                            });
                        }
                        Ok(state)
                    })
                }),
            );
        }

        // 4. v1.agent.update
        {
            let manager = Arc::clone(&self.manager);
            let projects = Arc::clone(&self.projects);
            let bots = Arc::clone(&self.bots);
            let snapshots = Arc::clone(&self.snapshots);
            let model_families = self.model_families.clone();
            let trust = self.trust.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_UPDATE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let projects = Arc::clone(&projects);
                    let bots = Arc::clone(&bots);
                    let snapshots = Arc::clone(&snapshots);
                    let model_families = model_families.clone();
                    let trust = trust.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let title = payload
                            .get("title")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let permission_mode = payload
                            .get("permissionMode")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let project_id = payload.get("projectId").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let bot_tag = payload.get("botTag").map(|v| {
                            v.as_str()
                                .map(|s| s.trim().trim_start_matches('@'))
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let model = payload.get("model").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let effort = payload.get("effort").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let mut model_family = payload.get("modelFamily").map(|v| {
                            v.as_str()
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                        });
                        let pinned_model = payload.get("pinnedModel").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let mut effort_override = payload.get("effortOverride").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let branch = payload
                            .get("branch")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let machine_id = payload.get("machineId").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let mut profile_id = payload.get("profileId").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let cwd = payload.get("cwd").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let concluded = payload.get("concluded").and_then(|v| v.as_bool());
                        let scope = payload
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .and_then(SessionScope::parse);
                        let mut thread_type = payload
                            .get("threadType")
                            .or_else(|| payload.get("thread_type"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let capability_tags = payload
                            .get("capabilityTags")
                            .or_else(|| payload.get("capability_tags"))
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            });

                        // 切换 Bot 时若未显式传 thread_type，按 Bot 声明推导
                        if thread_type.is_none()
                            && let Some(Some(ref tag)) = bot_tag
                        {
                            let resolved_bot = bots.lock().unwrap().resolve_tag(tag);
                            thread_type = resolved_bot
                                .as_ref()
                                .and_then(|b| b.thread_type.clone())
                                .or_else(|| Some(tag.to_ascii_lowercase()));
                        }

                        if let Some(ref mf_store) = model_families {
                            let existing_conv = manager.lock().unwrap().get(&conversation_id);
                            let eff_pid = project_id
                                .as_ref()
                                .and_then(|p| p.clone())
                                .or_else(|| {
                                    existing_conv.as_ref().and_then(|c| c.project_id.clone())
                                });
                            let eff_cwd = cwd
                                .as_ref()
                                .and_then(|c| c.clone())
                                .or_else(|| existing_conv.as_ref().and_then(|c| c.cwd.clone()))
                                .or_else(|| {
                                    eff_pid
                                        .as_deref()
                                        .and_then(|id| projects.lock().unwrap().get(id))
                                        .and_then(|p| p.workspace_path)
                                });
                            let eff_machine = machine_id
                                .as_ref()
                                .and_then(|m| m.clone())
                                .or_else(|| {
                                    existing_conv.as_ref().and_then(|c| c.machine_id.clone())
                                });
                            let is_remote = eff_machine
                                .as_deref()
                                .is_some_and(|m| !m.is_empty() && m != "local");
                            let trust_guard = trust.as_ref().map(|t| t.lock().unwrap());
                            let merged = mf_store.lock().unwrap().merged_families(
                                eff_cwd.as_deref().map(Path::new),
                                None,
                                is_remote,
                                trust_guard.as_deref(),
                            );
                            drop(trust_guard);

                            if let Some(Some(ref fid)) = model_family {
                                if profile_id.is_none()
                                    && let Some((spec, _)) = merged.get(fid)
                                    && let Some(ref target_prof) = spec.profile
                                {
                                    profile_id = Some(Some(target_prof.clone()));
                                }
                                if effort_override.is_none() {
                                    effort_override = Some(None);
                                }
                            } else if let Some(ref next_prof) = profile_id
                                && model_family.is_none()
                                && let Some(ref cur_fid) =
                                    existing_conv.as_ref().and_then(|c| c.model_family.clone())
                                && let Some((spec, _)) = merged.get(cur_fid)
                                && let Some(ref bound_prof) = spec.profile
                                && next_prof.as_deref() != Some(bound_prof.as_str())
                            {
                                model_family = Some(None);
                            }
                        }

                        let (conv_json, state) = {
                            let mut guard = manager.lock().unwrap();
                            let mut conv = guard.update_metadata(
                                &conversation_id,
                                title,
                                permission_mode,
                                project_id,
                                bot_tag,
                                model,
                                effort,
                                branch,
                                machine_id,
                                profile_id,
                                cwd,
                            );
                            if model_family.is_some()
                                || pinned_model.is_some()
                                || effort_override.is_some()
                            {
                                conv = guard.update_model_selection(
                                    &conversation_id,
                                    model_family,
                                    pinned_model,
                                    effort_override,
                                );
                            }
                            if thread_type.is_some()
                                || capability_tags.is_some()
                                || concluded.is_some()
                            {
                                conv = guard.update_thread_fields(
                                    &conversation_id,
                                    thread_type,
                                    capability_tags,
                                    concluded,
                                );
                            }
                            if let Some(s) = scope {
                                conv = guard.set_session_scope(&conversation_id, s);
                            }
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            (conv.to_broadcast_json(), guard.active_state_json())
                        };
                        on_changed();
                        Ok(json!({
                            "conversation": conv_json,
                            "sessions": state["sessions"],
                        }))
                    })
                }),
            );
        }

        // 5. v1.activity.list
        {
            let manager = Arc::clone(&self.manager);
            let projects = Arc::clone(&self.projects);
            reg.register_method(
                host_methods::ACTIVITY_LIST,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let projects = Arc::clone(&projects);
                    Box::pin(async move {
                        let filter = payload.get("filter").and_then(|v| v.as_str());
                        let since_ms = payload
                            .get("sinceMs")
                            .or_else(|| payload.get("since_ms"))
                            .and_then(|v| v.as_u64());
                        let limit = payload
                            .get("limit")
                            .and_then(|v| v.as_u64())
                            .map(|n| n as usize)
                            .unwrap_or(100);
                        let proj_map: HashMap<String, String> = projects
                            .lock()
                            .unwrap()
                            .list()
                            .into_iter()
                            .map(|p| (p.id, p.name))
                            .collect();
                        let scope = payload
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .and_then(SessionScope::parse);
                        let items = manager
                            .lock()
                            .unwrap()
                            .list_activity(&proj_map, filter, since_ms, limit, scope);
                        Ok(json!({ "items": items }))
                    })
                }),
            );
        }

        // 6. v1.agent.delete（绝不级联删除独立 Spawned/Promoted Thread；强制取消/关闭本 Thread 自有 Hosted SubagentRun）
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let orchestrator = self.orchestrator.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_DELETE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let orchestrator = orchestrator.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .context("缺少 payload.conversationId")?
                            .to_string();
                        if let Some(ref orch) = orchestrator {
                            orch.revoke_turn_token(&conversation_id, None);
                        }
                        let (outcome, state) = {
                            let mut guard = manager.lock().unwrap();
                            let outcome = guard.delete_session(&conversation_id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            (outcome, guard.active_state_json())
                        };
                        session_streams.close(&conversation_id);
                        if let Some(tx) = active_streams.lock().unwrap().remove(&conversation_id) {
                            let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                TurnControlDecision::Cancel {
                                    reason: Some("conversation_deleted".into()),
                                },
                            ));
                            let _ = tx.send(BridgeStreamOutgoing::Close);
                        }
                        if let (Some(br), Some((Some(sid), Some(tid)))) =
                            (bridge.as_ref(), outcome.running_turn)
                        {
                            let _ = br
                                .rpc(
                                    "agent.turn_cancel",
                                    json!({
                                        "session_id": sid,
                                        "turn_id": tid,
                                        "reason": "conversation_deleted",
                                    }),
                                )
                                .await;
                        }
                        for (run_id, sub_sid, sub_tid) in outcome.hosted_subagents {
                            if let Some(ref orch) = orchestrator {
                                orch.notify_subagent_waiter(
                                    &run_id,
                                    SubagentWaitEvent::Terminal {
                                        state: AgentTurnState::Cancelled,
                                        summary: None,
                                        error: Some("parent_thread_deleted".into()),
                                    },
                                );
                            }
                            if let Some(tx) = active_streams
                                .lock()
                                .unwrap()
                                .remove(&subagent_stream_key(&run_id))
                            {
                                let _ = tx.send(BridgeStreamOutgoing::Close);
                            }
                            if let Some(br) = bridge.as_ref() {
                                if let Some(tid) = sub_tid {
                                    let _ = br
                                        .rpc(
                                            "agent.turn_cancel",
                                            json!({
                                                "session_id": sub_sid,
                                                "turn_id": tid,
                                                "reason": "parent_thread_deleted",
                                            }),
                                        )
                                        .await;
                                }
                                let _ = br
                                    .rpc("agent.session_close", json!({ "session_id": sub_sid }))
                                    .await;
                            }
                        }
                        on_changed();
                        Ok(json!({
                            "deleted": outcome.deleted,
                            "activeConversationId": state["activeConversationId"],
                            "conversation": state["conversation"],
                            "sessions": state["sessions"],
                        }))
                    })
                }),
            );
        }

        // 7. v1.agent.send / v1.agent.steer
        for (method_name, default_delivery) in [
            (host_methods::AGENT_SEND, None::<&'static str>),
            (host_methods::AGENT_STEER, Some("steer")),
        ] {
            let manager = Arc::clone(&self.manager);
            let projects = Arc::clone(&self.projects);
            let bots = Arc::clone(&self.bots);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let memory = self.memory.clone();
            let model_families = self.model_families.clone();
            let model_catalog = self.model_catalog.clone();
            let trust = self.trust.clone();
            let orchestrator = self.orchestrator.clone();
            let on_changed = Arc::clone(&self.on_changed);
            let attachments_root = self.attachments_root.clone();
            reg.register_method(
                method_name,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let projects = Arc::clone(&projects);
                    let bots = Arc::clone(&bots);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let memory = memory.clone();
                    let model_families = model_families.clone();
                    let model_catalog = model_catalog.clone();
                    let trust = trust.clone();
                    let orchestrator = orchestrator.clone();
                    let on_changed = Arc::clone(&on_changed);
                    let attachments_root = attachments_root.clone();
                    Box::pin(async move {
                        let mut text = payload["text"]
                            .as_str()
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        let mut pending_attachments: Vec<IncomingAttachment> = Vec::new();
                        if let Some(arr) = payload["attachments"].as_array() {
                            for (idx, item) in arr.iter().enumerate() {
                                let mime = item
                                    .get("mimeType")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("application/octet-stream")
                                    .to_string();
                                let name = item
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(sanitize_attachment_name)
                                    .unwrap_or_else(|| {
                                        let ext = mime_ext(&mime);
                                        format!("attachment-{idx}.{ext}")
                                    });
                                let data_b64 = item
                                    .get("data")
                                    .and_then(Value::as_str)
                                    .context("附件缺少 data 字段")?;
                                let data = decode_attachment_data(data_b64)
                                    .context(format!("附件 {name} base64 解码失败"))?;
                                if data.is_empty() {
                                    bail!("附件 {name} 内容为空");
                                }
                                let size = data.len() as u64;
                                if size > MAX_ATTACHMENT_BYTES {
                                    bail!("附件 {name} 超过单文件上限");
                                }
                                pending_attachments.push(IncomingAttachment {
                                    name,
                                    mime,
                                    data,
                                    size,
                                });
                            }
                        }
                        if text.is_empty() && pending_attachments.is_empty() {
                            bail!("消息内容不能为空");
                        }
                        if text.is_empty() {
                            text.push_str(describe_attachments(&pending_attachments));
                        }
                        let delivery = payload["delivery"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| matches!(*s, "steer" | "queue"))
                            .map(str::to_string)
                            .or_else(|| default_delivery.map(str::to_string));
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "new")
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let attachments_dir = attachments_root
                            .unwrap_or_else(|| std::env::temp_dir().join("ewe-attachments"))
                            .join(&conversation_id);
                        let attachments = write_attachments(&attachments_dir, &pending_attachments)?;
                        let project_id = payload["projectId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let bot_tag = payload["botTag"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let model = payload["model"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_family = payload["modelFamily"]
                            .as_str()
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty());
                        let effort = payload["effort"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_profile = payload["profileId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_machine = payload["machineId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_cwd = payload["cwd"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_scope = payload
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .and_then(SessionScope::parse);
                        let requested_thread_type = payload
                            .get("threadType")
                            .or_else(|| payload.get("thread_type"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);

                        let bot_for_type = bot_tag
                            .as_deref()
                            .and_then(|t| bots.lock().unwrap().resolve_tag(t));

                        let (mut turn_id, mut conv) = {
                            let mut guard = manager.lock().unwrap();
                            let is_fresh = guard
                                .get(&conversation_id)
                                .is_none_or(|c| c.messages.is_empty());
                            if is_fresh {
                                let c = guard.get_or_create(&conversation_id);
                                if let Some(s) = requested_scope {
                                    c.scope = s;
                                } else if is_studio_bot_tag(bot_tag.as_deref()) {
                                    c.scope = SessionScope::Studio;
                                }
                                // 新建 Thread 的 thread_type 确定链：
                                // 显式传入 > Bot frontmatter thread_type (或 Bot name) > 绑定 project_id/cwd 默认 "project" > "chat"
                                let resolved_tt = requested_thread_type
                                    .clone()
                                    .or_else(|| {
                                        bot_for_type.as_ref().map(|b| {
                                            b.thread_type
                                                .clone()
                                                .unwrap_or_else(|| b.tag.to_ascii_lowercase())
                                        })
                                    })
                                    .or_else(|| {
                                        bot_tag
                                            .as_deref()
                                            .map(|t| t.trim_start_matches('@').to_ascii_lowercase())
                                    })
                                    .or_else(|| {
                                        if project_id.is_some()
                                            || requested_cwd.is_some()
                                            || c.project_id.is_some()
                                            || c.cwd.is_some()
                                        {
                                            Some(THREAD_TYPE_PROJECT.to_string())
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or_else(|| THREAD_TYPE_CHAT.to_string());
                                c.thread_type = resolved_tt;
                            }
                            let out = guard.record_user_turn_full(
                                &conversation_id,
                                project_id.clone(),
                                bot_tag.clone(),
                                model.clone(),
                                text.clone(),
                                attachments.clone(),
                            );
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            out
                        };
                        let project = project_id
                            .as_deref()
                            .or(conv.project_id.as_deref())
                            .and_then(|id| projects.lock().unwrap().get(id));
                        let bot = bot_tag
                            .as_deref()
                            .or(conv.active_bot_tag.as_deref())
                            .and_then(|tag| bots.lock().unwrap().resolve_tag(tag));
                        on_changed();

                        if let Some(br) = bridge {
                            let target_cwd = requested_cwd
                                .or_else(|| conv.cwd.clone())
                                .or_else(|| project.as_ref().and_then(|p| p.workspace_path.clone()))
                                .filter(|p| Path::new(p).is_absolute());
                            let target_machine = requested_machine
                                .or_else(|| conv.machine_id.clone())
                                .or_else(|| project.as_ref().and_then(|p| p.machine_id.clone()))
                                .filter(|m| !m.is_empty() && m != "local");
                            let is_remote_machine = target_machine.is_some();
                            let project_key = project.as_ref().and_then(|p| {
                                if is_remote_machine {
                                    Some(p.id.clone())
                                } else {
                                    p.workspace_path
                                        .as_deref()
                                        .map(|w| {
                                            crate::model_families::normalize_project_root(Path::new(
                                                w,
                                            ))
                                            .to_string_lossy()
                                            .into_owned()
                                        })
                                        .or_else(|| Some(p.id.clone()))
                                }
                            });

                            let bot_effort = bot
                                .as_ref()
                                .and_then(|b| b.metadata.get("effort"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let user_effort_override =
                                effort.clone().or_else(|| conv.effort_override.clone());
                            let mut resolved_provenance = None;
                            let mut family_routed_profile = None;
                            let resolved_model_for_rpc: Option<String>;
                            let resolved_effort_for_rpc: Option<String>;

                            if let (Some(mf_store), Some(cat_store)) =
                                (model_families.as_ref(), model_catalog.as_ref())
                            {
                                let explicit_pin =
                                    model.clone().or_else(|| conv.pinned_model.clone());
                                let session_family =
                                    requested_family.clone().or_else(|| conv.model_family.clone());
                                let bot_pin = bot.as_ref().and_then(|b| b.model.clone());
                                let bot_family = bot.as_ref().and_then(|b| b.model_family.clone());
                                let cur_prof_hint = requested_profile
                                    .as_deref()
                                    .or(conv.profile_id.as_deref());
                                let cat_guard = cat_store.lock().unwrap();

                                if let Some(pin) = explicit_pin
                                    .filter(|m| !crate::model_families::is_regex_pattern(m))
                                {
                                    let eff_prof = cur_prof_hint.map(str::to_string).or_else(
                                        || cat_guard.pick_ready_profile(target_machine.as_deref()),
                                    );
                                    let effs = eff_prof
                                        .as_deref()
                                        .and_then(|p| cat_guard.get(target_machine.as_deref(), p))
                                        .map(|e| e.available_efforts.as_slice())
                                        .unwrap_or(&[]);
                                    let clamped = crate::model_families::clamp_effort(
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        effs,
                                    );
                                    resolved_model_for_rpc = Some(pin.clone());
                                    resolved_effort_for_rpc = clamped.clone();
                                    resolved_provenance = Some(
                                        crate::model_families::ResolvedModelProvenance {
                                            family_id: None,
                                            profile_id: eff_prof,
                                            resolved_model_id: Some(pin.clone()),
                                            resolved_model_name: Some(pin),
                                            resolved_effort: clamped,
                                            matched_rule: Some("pinned".to_string()),
                                            fell_back: false,
                                            available: true,
                                            error: None,
                                        },
                                    );
                                } else if let Some(fid) = session_family {
                                    let trust_guard = trust.as_ref().map(|t| t.lock().unwrap());
                                    let prov = mf_store.lock().unwrap().resolve_family_target(
                                        &fid,
                                        target_machine.as_deref(),
                                        cur_prof_hint,
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        target_cwd.as_deref().map(Path::new),
                                        project_key.as_deref(),
                                        is_remote_machine,
                                        trust_guard.as_deref(),
                                        &cat_guard,
                                    );
                                    family_routed_profile = prov.profile_id.clone();
                                    resolved_model_for_rpc = prov.resolved_model_id.clone();
                                    resolved_effort_for_rpc = prov.resolved_effort.clone();
                                    resolved_provenance = Some(prov);
                                } else if let Some(pin) =
                                    bot_pin.filter(|m| !crate::model_families::is_regex_pattern(m))
                                {
                                    let eff_prof = cur_prof_hint.map(str::to_string).or_else(
                                        || cat_guard.pick_ready_profile(target_machine.as_deref()),
                                    );
                                    let effs = eff_prof
                                        .as_deref()
                                        .and_then(|p| cat_guard.get(target_machine.as_deref(), p))
                                        .map(|e| e.available_efforts.as_slice())
                                        .unwrap_or(&[]);
                                    let clamped = crate::model_families::clamp_effort(
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        effs,
                                    );
                                    resolved_model_for_rpc = Some(pin.clone());
                                    resolved_effort_for_rpc = clamped.clone();
                                    resolved_provenance = Some(
                                        crate::model_families::ResolvedModelProvenance {
                                            family_id: None,
                                            profile_id: eff_prof,
                                            resolved_model_id: Some(pin.clone()),
                                            resolved_model_name: Some(pin),
                                            resolved_effort: clamped,
                                            matched_rule: Some("bot-pin".to_string()),
                                            fell_back: false,
                                            available: true,
                                            error: None,
                                        },
                                    );
                                } else {
                                    let target_fid = bot_family.as_deref().unwrap_or("default");
                                    let trust_guard = trust.as_ref().map(|t| t.lock().unwrap());
                                    let prov = mf_store.lock().unwrap().resolve_family_target(
                                        target_fid,
                                        target_machine.as_deref(),
                                        cur_prof_hint,
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        target_cwd.as_deref().map(Path::new),
                                        project_key.as_deref(),
                                        is_remote_machine,
                                        trust_guard.as_deref(),
                                        &cat_guard,
                                    );
                                    family_routed_profile = prov.profile_id.clone();
                                    resolved_model_for_rpc = prov.resolved_model_id.clone();
                                    resolved_effort_for_rpc = prov.resolved_effort.clone();
                                    resolved_provenance = Some(prov);
                                }
                            } else {
                                resolved_model_for_rpc = model
                                    .clone()
                                    .or_else(|| conv.pinned_model.clone())
                                    .or_else(|| conv.model.clone())
                                    .filter(|m| !crate::model_families::is_regex_pattern(m));
                                resolved_effort_for_rpc = effort
                                    .clone()
                                    .or_else(|| conv.effort_override.clone())
                                    .or_else(|| conv.effort.clone());
                            }

                            let steer_active_session =
                                delivery.is_some() && conv.backend_session_id.is_some();
                            let mut resolved_profile = if steer_active_session {
                                conv.profile_id
                                    .clone()
                                    .or(requested_profile)
                                    .or(family_routed_profile)
                            } else {
                                requested_profile
                                    .or(family_routed_profile)
                                    .or_else(|| conv.profile_id.clone())
                            };
                            let mut discovered_machine = target_machine.clone();
                            if resolved_profile.is_none() {
                                let mut prof_params = json!({});
                                if let Some(ref m) = discovered_machine {
                                    prof_params["machine"] = json!(m);
                                }
                                if let Ok(list_val) =
                                    br.rpc("agent.profile_list", prof_params).await
                                {
                                    if let Some(ref cat_store) = model_catalog {
                                        cat_store.lock().unwrap().ingest_profile_list(
                                            discovered_machine.as_deref(),
                                            &list_val,
                                        );
                                    }
                                    if let Some((pid, mid)) = pick_ready_profile(&list_val) {
                                        resolved_profile = Some(pid);
                                        if discovered_machine.is_none() {
                                            discovered_machine = mid;
                                        }
                                    }
                                }
                            }

                            let Some(profile_id) = resolved_profile else {
                                let mut guard = manager.lock().unwrap();
                                guard.push_system_notice(
                                    &conversation_id,
                                    Some(&turn_id),
                                    SystemNoticeLevel::Warning,
                                    "当前已连接本机 Sheepcote Worker，但未检测到已安装且可用的 ACP Agent。",
                                );
                                guard.set_turn_state(&conversation_id, AgentTurnState::Completed);
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                conv = guard
                                    .get(&conversation_id)
                                    .unwrap_or_else(|| Conversation::new(&conversation_id));
                                drop(guard);
                                on_changed();
                                return Ok(json!({
                                    "turnId": turn_id,
                                    "conversation": conv.to_broadcast_json(),
                                }));
                            };

                            let (
                                current_access,
                                current_mcp_handle,
                                current_orch_mcp,
                                desired_mcp_spec,
                                desired_mcp_handle,
                                dev_prompt_section,
                                conv_depth,
                                preserve_mcp,
                            ) = {
                                let guard = manager.lock().unwrap();
                                let dev_ctx = guard.dev_session_context(&conversation_id);
                                (
                                    guard.session_access(&conversation_id).map(str::to_string),
                                    guard.session_mcp_handle(&conversation_id).cloned(),
                                    guard
                                        .session_orchestrator_mcp_entry(&conversation_id)
                                        .cloned(),
                                    dev_ctx.and_then(DevSessionPromptContext::mcp_server_spec),
                                    dev_ctx.and_then(|c| c.handle_path.clone()),
                                    dev_ctx.map(DevSessionPromptContext::format_prompt_section),
                                    conv.orchestration_depth,
                                    conv.preserve_existing_mcp_on_reuse,
                                )
                            };

                            let (
                                disallowed,
                                desired_turn_access,
                                desired_session_access,
                                bot_allows_spawn,
                            ) = compute_bot_access_policy(bot.as_ref(), conv_depth);
                            {
                                let mut guard = manager.lock().unwrap();
                                if let Some(ref b) = bot {
                                    guard.cache_bot_policy(b);
                                }
                                guard.set_disallowed_tools(&conversation_id, disallowed.clone());
                            }

                            // 远端 Worker 不注入本机 Orchestrator MCP（Fail-closed）
                            let readonly_non_orchestrator = bot.is_some()
                                && desired_turn_access == "read_only"
                                && !bot_allows_spawn;
                            let allow_orchestrator_mcp = !is_remote_machine
                                && ((conv_depth == 0 && !readonly_non_orchestrator)
                                    || (conv_depth < MAX_ORCHESTRATION_DEPTH && bot_allows_spawn));

                            let orch_handle_path = if allow_orchestrator_mcp
                                && let Some(ref orch) = orchestrator
                            {
                                let is_ewe_caller = bot
                                    .as_ref()
                                    .is_some_and(|b| b.tag.eq_ignore_ascii_case("ewe"));
                                let allowed_bots: Vec<String> = bots
                                    .lock()
                                    .unwrap()
                                    .list()
                                    .into_iter()
                                    .filter(|b| !b.tag.eq_ignore_ascii_case("ewe"))
                                    .map(|b| b.tag.to_ascii_lowercase())
                                    .collect();
                                let child_max_access = if desired_turn_access == "read_only"
                                    && bot_allows_spawn
                                    && conv_depth < MAX_ORCHESTRATION_DEPTH
                                {
                                    "workspace".to_string()
                                } else {
                                    desired_turn_access.to_string()
                                };
                                orch.issue_turn_token(TurnTokenSpec {
                                    parent_conversation_id: conversation_id.clone(),
                                    turn_id: turn_id.clone(),
                                    caller_depth: conv_depth,
                                    caller_bot_tag: bot.as_ref().map(|b| b.tag.clone()),
                                    caller_read_only: desired_turn_access == "read_only",
                                    allow_thread_tools: is_ewe_caller || conv_depth < MAX_ORCHESTRATION_DEPTH,
                                    allow_subagent_tools: !is_ewe_caller && conv_depth < MAX_ORCHESTRATION_DEPTH,
                                    require_allowlisted_bot_tag_for_thread_spawn: is_ewe_caller,
                                    child_max_access,
                                    allowed_bots,
                                    default_profile_id: Some(profile_id.clone()),
                                    default_cwd: target_cwd.clone(),
                                    default_machine_id: discovered_machine.clone(),
                                    dev_mcp_spec: desired_mcp_spec.clone(),
                                    dev_prompt_section: dev_prompt_section.clone(),
                                })
                                .ok()
                            } else {
                                None
                            };

                            let orch_mcp_changed = match current_orch_mcp.as_ref() {
                                Some(bound) => bound != &orch_handle_path,
                                None => orch_handle_path.is_some(),
                            };

                            // Promote 复用旧 session 时锁定既有 MCP 集合，避免首次追问重建 session 丢上下文
                            let need_open = !steer_active_session
                                && (conv.backend_session_id.is_none()
                                    || conv.profile_id.as_deref() != Some(profile_id.as_str())
                                    || (target_cwd.is_some() && conv.cwd != target_cwd)
                                    || (target_machine.is_some() && conv.machine_id != target_machine)
                                    || (!preserve_mcp
                                        && (current_access.as_deref() != Some(desired_session_access)
                                            || current_mcp_handle != desired_mcp_handle
                                            || orch_mcp_changed)));

                            let backend_session_id = if need_open {
                                let mut open_params = json!({
                                    "profile_id": profile_id,
                                    "access": desired_session_access,
                                });
                                if let Some(ref m) = discovered_machine {
                                    open_params["machine"] = json!(m);
                                }
                                if let Some(ref cwd) = target_cwd {
                                    open_params["cwd"] = json!(cwd);
                                }
                                if let Some(ref m) = resolved_model_for_rpc {
                                    open_params["model"] = json!(m);
                                }
                                let mut mcp_specs = Vec::new();
                                if let Some(ref spec) = desired_mcp_spec {
                                    mcp_specs.push(spec.clone());
                                }
                                if let Some(ref hpath) = orch_handle_path
                                    && let Some(spec) =
                                        crate::orchestrator::orchestrator_mcp_server_spec(hpath)
                                {
                                    mcp_specs.push(spec);
                                }
                                let mut open_with_mcp = open_params.clone();
                                let attached_mcp = if !mcp_specs.is_empty() {
                                    open_with_mcp["mcp_servers"] = json!(mcp_specs);
                                    true
                                } else {
                                    false
                                };
                                let (open_res, mcp_fallback_err) =
                                    match br.rpc("agent.session_open", open_with_mcp).await {
                                        Ok(val) => (Ok(val), None),
                                        Err(err) if attached_mcp => {
                                            let reason = err.to_string();
                                            log::warn!(
                                                "[agent] session_open 附带 mcp_servers 失败，降级无 MCP 重试: {reason}"
                                            );
                                            (
                                                br.rpc("agent.session_open", open_params).await,
                                                Some(reason),
                                            )
                                        }
                                        Err(err) => (Err(err), None),
                                    };
                                match open_res {
                                    Ok(sess_val) => {
                                        let Some(sid) = sess_val
                                            .get("session_id")
                                            .and_then(Value::as_str)
                                            .map(str::to_string)
                                        else {
                                            bail!("agent.session_open 响应缺少 session_id");
                                        };
                                        let mid = sess_val
                                            .get("machine_id")
                                            .and_then(Value::as_str)
                                            .map(str::to_string)
                                            .or(discovered_machine);
                                        let mut guard = manager.lock().unwrap();
                                        guard.set_backend_binding(
                                            &conversation_id,
                                            sid.clone(),
                                            mid,
                                            Some(profile_id.clone()),
                                            target_cwd.clone(),
                                        );
                                        guard.set_session_access(
                                            &conversation_id,
                                            desired_session_access,
                                        );
                                        guard.set_session_mcp_handle(
                                            &conversation_id,
                                            desired_mcp_handle.clone(),
                                        );
                                        guard.set_session_orchestrator_mcp(
                                            &conversation_id,
                                            orch_handle_path.clone(),
                                        );
                                        if let Some(ref reason) = mcp_fallback_err {
                                            guard.push_system_notice(
                                                &conversation_id,
                                                Some(&turn_id),
                                                SystemNoticeLevel::Warning,
                                                &format!(
                                                    "会话动态 MCP（ewe-orchestrator / ewe-devtools）注入失败，已降级为无 MCP 会话（外部 Worker 请检查 worker.toml 的 allowed_session_mcp_names）: {reason}"
                                                ),
                                            );
                                        }
                                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                        conv = guard
                                            .get(&conversation_id)
                                            .unwrap_or_else(|| Conversation::new(&conversation_id));
                                        sid
                                    }
                                    Err(err) => {
                                        let mut guard = manager.lock().unwrap();
                                        guard.push_system_notice(
                                            &conversation_id,
                                            Some(&turn_id),
                                            SystemNoticeLevel::Error,
                                            &format!("启动 Agent 会话失败: {err}"),
                                        );
                                        guard.set_turn_state(
                                            &conversation_id,
                                            AgentTurnState::Failed,
                                        );
                                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                        conv = guard
                                            .get(&conversation_id)
                                            .unwrap_or_else(|| Conversation::new(&conversation_id));
                                        drop(guard);
                                        on_changed();
                                        return Ok(json!({
                                            "turnId": turn_id,
                                            "conversation": conv.to_broadcast_json(),
                                        }));
                                    }
                                }
                            } else {
                                conv.backend_session_id.clone().unwrap()
                            };

                            let mut prompt_sections = Vec::new();
                            if let Some(ref p) = project
                                && !p.instructions.trim().is_empty()
                            {
                                prompt_sections.push(format!(
                                    "[Project: {}]\n{}",
                                    p.name,
                                    p.instructions.trim()
                                ));
                            }
                            let bound_project_id = project.as_ref().map(|p| p.id.as_str());
                            let is_ewe_scope = bot
                                .as_ref()
                                .is_some_and(|b| b.tag.eq_ignore_ascii_case("ewe"))
                                || manager.lock().unwrap().is_child_of_ewe(&conversation_id);
                            if let Some(mem) = memory.as_ref()
                                && let Some(index_block) =
                                    mem.format_prompt_index_for_scopes(bound_project_id, is_ewe_scope)
                            {
                                prompt_sections.push(index_block);
                            }
                            if let Some(ref b) = bot
                                && !b.system_prompt.trim().is_empty()
                            {
                                prompt_sections.push(format!(
                                    "[Bot: @{}]\n{}",
                                    b.tag,
                                    b.system_prompt.trim()
                                ));
                            }
                            if let Some(dev_ctx) = manager
                                .lock()
                                .unwrap()
                                .dev_session_context(&conversation_id)
                                .cloned()
                            {
                                prompt_sections.push(dev_ctx.format_prompt_section());
                            }
                            prompt_sections.push(text.clone());
                            let prompt_text = prompt_sections.join("\n\n");

                            let mut prompt_blocks: Vec<Value> =
                                Vec::with_capacity(attachments.len() + 1);
                            for att in &attachments {
                                prompt_blocks.push(json!({
                                    "type": "local_file",
                                    "path": att.path,
                                    "mime_type": att.mime_type,
                                    "name": att.name,
                                }));
                            }
                            prompt_blocks.push(json!({ "type": "text", "text": prompt_text }));

                            let approval_mode = if conv.permission_mode == "auto" {
                                "policy"
                            } else {
                                "hybrid"
                            };
                            let mut start_params = json!({
                                "session_id": backend_session_id,
                                "prompt": prompt_blocks,
                                "access": desired_turn_access,
                                "approval_mode": approval_mode,
                            });
                            if let Some(ref m) = resolved_model_for_rpc {
                                start_params["model"] = json!(m);
                            }
                            if let Some(ref e) = resolved_effort_for_rpc {
                                start_params["effort"] = json!(e);
                            }
                            if let Some(mut prov) = resolved_provenance.clone() {
                                if prov.profile_id.is_none() {
                                    prov.profile_id = Some(profile_id.clone());
                                }
                                let mut guard = manager.lock().unwrap();
                                guard.set_turn_provenance(&conversation_id, &turn_id, prov);
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            }
                            let rpc_method = if let Some(ref d) = delivery {
                                start_params["delivery"] = json!(d);
                                "agent.turn_steer"
                            } else {
                                "agent.turn_start"
                            };

                            match br.rpc(rpc_method, start_params).await {
                                Ok(start_val) => {
                                    let steer_mode = start_val
                                        .get("mode")
                                        .and_then(Value::as_str)
                                        .map(str::to_string);
                                    if steer_mode.as_deref() == Some("queued") {
                                        manager.lock().unwrap().save_to_disk();
                                        return Ok(json!({
                                            "turnId": Value::Null,
                                            "mode": "queued",
                                            "conversation": conv.to_broadcast_json(),
                                        }));
                                    }
                                    if let Some(backend_tid) = start_val
                                        .get("turn_id")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                    {
                                        turn_id = backend_tid;
                                    }
                                    if let Some(ref orch) = orchestrator
                                        && orch_handle_path.is_some()
                                    {
                                        let _ = orch.update_token_turn_id(
                                            &conversation_id,
                                            &turn_id,
                                        );
                                    }
                                    session_streams.reopen(&conversation_id);
                                    match br
                                        .open_stream(
                                            "agent.turn_attach",
                                            json!({
                                                "session_id": backend_session_id,
                                                "turn_id": turn_id,
                                            }),
                                        )
                                        .await
                                    {
                                        Ok(stream) => {
                                            spawn_turn_stream_consumer_with_session_streams(
                                                conversation_id.clone(),
                                                turn_id.clone(),
                                                stream,
                                                Some(Arc::clone(&br)),
                                                Arc::clone(&manager),
                                                Arc::clone(&snapshots),
                                                Arc::clone(&active_streams),
                                                Some(session_streams.clone()),
                                                orchestrator.clone(),
                                                Arc::clone(&on_changed),
                                            );
                                            conv = manager
                                                .lock()
                                                .unwrap()
                                                .get(&conversation_id)
                                                .unwrap_or_else(|| {
                                                    Conversation::new(&conversation_id)
                                                });
                                        }
                                        Err(err) => {
                                            let mut guard = manager.lock().unwrap();
                                            guard.push_system_notice(
                                                &conversation_id,
                                                Some(&turn_id),
                                                SystemNoticeLevel::Error,
                                                &format!("挂载 Agent 流式输出失败: {err}"),
                                            );
                                            guard.set_turn_state(
                                                &conversation_id,
                                                AgentTurnState::Failed,
                                            );
                                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                            conv = guard
                                                .get(&conversation_id)
                                                .unwrap_or_else(|| {
                                                    Conversation::new(&conversation_id)
                                                });
                                            drop(guard);
                                            on_changed();
                                        }
                                    }
                                }
                                Err(err) => {
                                    let mut guard = manager.lock().unwrap();
                                    guard.push_system_notice(
                                        &conversation_id,
                                        Some(&turn_id),
                                        SystemNoticeLevel::Error,
                                        &format!("调用 Bridge `{}` 失败: {err}", br.name()),
                                    );
                                    guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
                                    guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                    conv = guard
                                        .get(&conversation_id)
                                        .unwrap_or_else(|| Conversation::new(&conversation_id));
                                    drop(guard);
                                    on_changed();
                                }
                            }
                        } else {
                            let reply = format!(
                                "已收到你的消息：\n\n> {text}\n\n当前为离线预览模式（无外部 Sheepcote Bridge 连接）。"
                            );
                            let mut guard = manager.lock().unwrap();
                            guard.append_assistant_delta_with_steps(
                                &conversation_id,
                                &turn_id,
                                &reply,
                                vec![ToolStep {
                                    kind: "command".into(),
                                    label: "Offline preview mode".into(),
                                    status: "done".into(),
                                    ..Default::default()
                                }],
                            );
                            guard.set_turn_state(&conversation_id, AgentTurnState::Completed);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            conv = guard
                                .get(&conversation_id)
                                .unwrap_or_else(|| Conversation::new(&conversation_id));
                            on_changed();
                        }

                        Ok(json!({
                            "turnId": turn_id,
                            "conversation": conv.to_broadcast_json(),
                        }))
                    })
                }),
            );
        }

        // 8. v1.agent.approve（Thread 权限审批）
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_APPROVE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let request_id = payload["requestId"]
                            .as_str()
                            .context("缺少 payload.requestId")?
                            .to_string();
                        let allow = payload["allow"].as_bool().unwrap_or(false);
                        let option_id = payload["optionId"].as_str().map(str::to_string);
                        let remember = payload["remember"].as_bool();

                        {
                            let mut guard = manager.lock().unwrap();
                            let perm_target =
                                guard.conversations.get(&conversation_id).and_then(|c| {
                                    let perm = c
                                        .pending_permissions
                                        .iter()
                                        .find(|p| p.request_id == request_id)?;
                                    if c.active_channel == Some(perm.channel)
                                        && c.active_turn_id.as_ref() == Some(&perm.turn_id)
                                    {
                                        Some(false)
                                    } else if c.session_channel == Some(perm.channel) {
                                        Some(true)
                                    } else {
                                        None
                                    }
                                });
                            let Some(use_session_stream) = perm_target else {
                                return Ok(json!({ "ok": false, "resolved": false }));
                            };
                            let decision = TurnControlDecision::PermissionResponse {
                                request_id: request_id.clone(),
                                allow,
                                option_id,
                                remember,
                            };
                            let tx = if use_session_stream {
                                session_streams.get_sender(&conversation_id)
                            } else {
                                active_streams
                                    .lock()
                                    .unwrap()
                                    .get(&conversation_id)
                                    .cloned()
                            };
                            tx.context("等待重新挂载 Agent 流")?
                                .send(BridgeStreamOutgoing::TurnDecision(decision))
                                .context("审批流已关闭")?;
                            guard.resolve_permission(&conversation_id, &request_id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                        on_changed();
                        Ok(json!({ "ok": true, "resolved": true }))
                    })
                }),
            );
        }

        // 9. v1.agent.cancel（吊销 Turn Token + 仅级联取消本 Turn 前景同步 Subagent，保留 background 与独立 Thread）
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let orchestrator = self.orchestrator.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_CANCEL,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let orchestrator = orchestrator.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let reason = payload["reason"].as_str().map(str::to_string);

                        if let Some(ref orch) = orchestrator {
                            orch.revoke_turn_token(&conversation_id, None);
                        }

                        let (channel, backend_sid, active_tid, fg_hosted_runs) = {
                            let mut guard = manager.lock().unwrap();
                            let info = guard.get(&conversation_id).map(|c| {
                                (c.active_channel, c.backend_session_id, c.active_turn_id)
                            });
                            let fg_runs: Vec<(String, String, Option<String>)> = guard
                                .conversations
                                .get(&conversation_id)
                                .map(|c| {
                                    let cur_tid = c.active_turn_id.as_deref();
                                    c.subagent_runs
                                        .iter()
                                        .filter(|r| {
                                            r.is_active()
                                                && r.promoted_thread_id.is_none()
                                                && !r.is_background()
                                                && cur_tid.is_none_or(|t| r.parent_turn_id == t)
                                        })
                                        .filter_map(|r| match &r.carrier {
                                            SubagentCarrier::Hosted {
                                                backend_session_id,
                                                active_turn_id,
                                                ..
                                            } => Some((
                                                r.id.clone(),
                                                backend_session_id.clone(),
                                                active_turn_id.clone(),
                                            )),
                                            SubagentCarrier::Embedded { .. } => None,
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();

                            if let Some((_, _, ref tid)) = info {
                                guard.mark_explicit_cancel(&conversation_id, tid.as_deref());
                                guard.converge_all_embedded_subagents(
                                    &conversation_id,
                                    AgentTurnState::Cancelled,
                                );
                                guard.set_turn_state(&conversation_id, AgentTurnState::Cancelled);
                                for (rid, _, _) in &fg_runs {
                                    guard.set_subagent_state(
                                        &conversation_id,
                                        rid,
                                        AgentTurnState::Cancelled,
                                        None,
                                    );
                                }
                                guard.save_to_disk();
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            }
                            let (ch, sid, tid) = info.unwrap_or((None, None, None));
                            (ch, sid, tid, fg_runs)
                        };
                        on_changed();

                        if let Some(tx) = active_streams
                            .lock()
                            .unwrap()
                            .get(&conversation_id)
                            .cloned()
                        {
                            let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                TurnControlDecision::Cancel {
                                    reason: reason.clone(),
                                },
                            ));
                        } else if let (Some(br), Some(ch)) = (bridge.as_ref(), channel)
                            && ch != 0
                        {
                            let _ = br
                                .send_turn_decision(
                                    ch,
                                    TurnControlDecision::Cancel {
                                        reason: reason.clone(),
                                    },
                                )
                                .await;
                        }
                        if let (Some(br), Some(sid), Some(tid)) =
                            (bridge.as_ref(), backend_sid, active_tid)
                        {
                            let _ = br
                                .rpc(
                                    "agent.turn_cancel",
                                    json!({
                                        "session_id": sid,
                                        "turn_id": tid,
                                        "reason": reason,
                                    }),
                                )
                                .await;
                        }
                        for (rid, sub_sid, sub_tid) in fg_hosted_runs {
                            if let Some(ref orch) = orchestrator {
                                orch.notify_subagent_waiter(
                                    &rid,
                                    SubagentWaitEvent::Terminal {
                                        state: AgentTurnState::Cancelled,
                                        summary: None,
                                        error: None,
                                    },
                                );
                            }
                            if let Some(tx) = active_streams
                                .lock()
                                .unwrap()
                                .get(&subagent_stream_key(&rid))
                                .cloned()
                            {
                                let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                    TurnControlDecision::Cancel {
                                        reason: reason.clone(),
                                    },
                                ));
                            }
                            if let (Some(br), Some(tid)) = (bridge.as_ref(), sub_tid) {
                                let _ = br
                                    .rpc(
                                        "agent.turn_cancel",
                                        json!({
                                            "session_id": sub_sid,
                                            "turn_id": tid,
                                            "reason": reason,
                                        }),
                                    )
                                    .await;
                            }
                        }
                        Ok(json!({ "ok": true }))
                    })
                }),
            );
        }

        // 10. v1.agent.subagent.get（按需拉取完整 SubagentRun 含 transcript）
        {
            let manager = Arc::clone(&self.manager);
            reg.register_method(
                host_methods::AGENT_SUBAGENT_GET,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let run_id = payload["runId"]
                            .as_str()
                            .context("缺少 payload.runId")?;
                        let run = manager
                            .lock()
                            .unwrap()
                            .get_subagent_run(&conversation_id, run_id)
                            .with_context(|| format!("SubagentRun 不存在: {run_id}"))?;
                        Ok(json!(run))
                    })
                }),
            );
        }

        // 11. v1.agent.subagent.cancel（按 carrier 分发至 Sheepcote 或 ACP 定向取消）
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let orchestrator = self.orchestrator.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_SUBAGENT_CANCEL,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let orchestrator = orchestrator.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let run_id = payload["runId"]
                            .as_str()
                            .context("缺少 payload.runId")?
                            .to_string();
                        let reason = payload["reason"].as_str().map(str::to_string);

                        let run = manager
                            .lock()
                            .unwrap()
                            .get_subagent_run(&conversation_id, &run_id)
                            .with_context(|| format!("SubagentRun 不存在: {run_id}"))?;

                        match run.carrier {
                            SubagentCarrier::Hosted {
                                backend_session_id,
                                active_turn_id,
                                ..
                            } => {
                                if let Some(tx) = active_streams
                                    .lock()
                                    .unwrap()
                                    .get(&subagent_stream_key(&run_id))
                                    .cloned()
                                {
                                    let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                        TurnControlDecision::Cancel {
                                            reason: reason.clone(),
                                        },
                                    ));
                                }
                                if let (Some(br), Some(tid)) = (bridge.as_ref(), active_turn_id) {
                                    let _ = br
                                        .rpc(
                                            "agent.turn_cancel",
                                            json!({
                                                "session_id": backend_session_id,
                                                "turn_id": tid,
                                                "reason": reason,
                                            }),
                                        )
                                        .await;
                                }
                                let resume_plan = {
                                    let mut guard = manager.lock().unwrap();
                                    guard.set_subagent_state(
                                        &conversation_id,
                                        &run_id,
                                        AgentTurnState::Cancelled,
                                        None,
                                    );
                                    let plan = guard
                                        .claim_idle_parent_auto_resume_for_parent(&conversation_id)
                                        .0;
                                    guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                    plan
                                };
                                if let Some(ref orch) = orchestrator {
                                    orch.notify_subagent_waiter(
                                        &run_id,
                                        SubagentWaitEvent::Terminal {
                                            state: AgentTurnState::Cancelled,
                                            summary: None,
                                            error: None,
                                        },
                                    );
                                }
                                on_changed();
                                if let (Some(plan), Some(br)) = (resume_plan, bridge) {
                                    tokio::spawn(async move {
                                        execute_idle_parent_auto_resume(
                                            plan,
                                            br,
                                            manager,
                                            snapshots,
                                            active_streams,
                                            orchestrator,
                                            on_changed,
                                        )
                                        .await;
                                    });
                                }
                                Ok(json!({ "ok": true, "cancelled": true }))
                            }
                            SubagentCarrier::Embedded {
                                native_session_id,
                                can_cancel,
                                ..
                            } => {
                                if !can_cancel {
                                    return Ok(json!({
                                        "ok": false,
                                        "cancelled": false,
                                        "message": "该内生子代理不支持定向取消",
                                    }));
                                }
                                let Some(native_sid) = native_session_id else {
                                    return Ok(json!({
                                        "ok": false,
                                        "cancelled": false,
                                        "message": "缺少后端子会话标识",
                                    }));
                                };
                                let decision = TurnControlDecision::CancelSubagent {
                                    session_id: native_sid,
                                    reason,
                                };
                                let sent = active_streams
                                    .lock()
                                    .unwrap()
                                    .get(&conversation_id)
                                    .cloned()
                                    .or_else(|| session_streams.get_sender(&conversation_id))
                                    .is_some_and(|tx| {
                                        tx.send(BridgeStreamOutgoing::TurnDecision(decision))
                                            .is_ok()
                                    });
                                if !sent {
                                    return Ok(json!({
                                        "ok": false,
                                        "cancelled": false,
                                        "message": "父会话流已断开",
                                    }));
                                }
                                {
                                    let mut guard = manager.lock().unwrap();
                                    guard.set_subagent_state(
                                        &conversation_id,
                                        &run_id,
                                        AgentTurnState::Cancelled,
                                        None,
                                    );
                                    guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                }
                                on_changed();
                                Ok(json!({ "ok": true, "cancelled": true }))
                            }
                        }
                    })
                }),
            );
        }

        // 12. v1.agent.subagent.approve（按 carrier 分发至独立 subagent 流或父会话流）
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_SUBAGENT_APPROVE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let run_id = payload["runId"]
                            .as_str()
                            .context("缺少 payload.runId")?
                            .to_string();
                        let request_id = payload["requestId"]
                            .as_str()
                            .context("缺少 payload.requestId")?
                            .to_string();
                        let allow = payload["allow"].as_bool().unwrap_or(false);
                        let option_id = payload["optionId"].as_str().map(str::to_string);
                        let remember = payload["remember"].as_bool();

                        let decision = TurnControlDecision::PermissionResponse {
                            request_id: request_id.clone(),
                            allow,
                            option_id,
                            remember,
                        };
                        {
                            let mut guard = manager.lock().unwrap();
                            let Some(run) = guard.get_subagent_run(&conversation_id, &run_id)
                            else {
                                return Ok(json!({ "ok": false, "resolved": false }));
                            };
                            let has_perm = run
                                .pending_permissions
                                .iter()
                                .any(|p| p.request_id == request_id);
                            if !has_perm {
                                return Ok(json!({ "ok": false, "resolved": false }));
                            }
                            let tx = match run.carrier {
                                SubagentCarrier::Hosted { .. } => active_streams
                                    .lock()
                                    .unwrap()
                                    .get(&subagent_stream_key(&run_id))
                                    .cloned(),
                                SubagentCarrier::Embedded { .. } => active_streams
                                    .lock()
                                    .unwrap()
                                    .get(&conversation_id)
                                    .cloned()
                                    .or_else(|| session_streams.get_sender(&conversation_id)),
                            };
                            tx.context("Subagent 流通道未就绪")?
                                .send(BridgeStreamOutgoing::TurnDecision(decision))
                                .context("审批流已关闭")?;
                            guard.resolve_subagent_permission(
                                &conversation_id,
                                &run_id,
                                &request_id,
                            );
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                        on_changed();
                        Ok(json!({ "ok": true, "resolved": true }))
                    })
                }),
            );
        }

        // 13. v1.agent.subagent.promote（仅 Hosted，运行中/待审批/终态均支持）
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let orchestrator = self.orchestrator.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_SUBAGENT_PROMOTE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let orchestrator = orchestrator.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let run_id = payload["runId"]
                            .as_str()
                            .context("缺少 payload.runId")?
                            .to_string();

                        // 1. 先检查是否为 Hosted 并拿到 backend_session_id
                        let backend_sid = {
                            let guard = manager.lock().unwrap();
                            let run = guard
                                .get_subagent_run(&conversation_id, &run_id)
                                .with_context(|| format!("SubagentRun 不存在: {run_id}"))?;
                            match run.carrier {
                                SubagentCarrier::Hosted {
                                    backend_session_id, ..
                                } => backend_session_id,
                                SubagentCarrier::Embedded { .. } => {
                                    bail!("仅宿主托管（Hosted）Subagent 支持转为独立 Thread");
                                }
                            }
                        };

                        // 2. 调用 Sheepcote `agent.session_detach_parent` 解除父绑定与深度限制
                        //    （兼容尚未合并该 RPC 的旧版 Sheepcote Worker，遇到 Method not found 记录警告并继续本地升级）
                        if let Some(ref br) = bridge
                            && let Err(err) = br
                                .rpc(
                                    "agent.session_detach_parent",
                                    json!({ "session_id": backend_sid }),
                                )
                                .await
                        {
                            log::warn!(
                                "[agent-promote] agent.session_detach_parent({backend_sid}) 返回错误（若上游 Sheepcote 尚未升级可忽略）: {err}"
                            );
                        }

                        // 3. 原子创建一等 Thread、迁移 active_streams 与待审批、重绑 BackendSessionRoute
                        let (outcome, state) = {
                            let mut guard = manager.lock().unwrap();
                            let outcome = guard.promote_subagent_run(&conversation_id, &run_id)?;
                            // 原子迁移运行中流句柄
                            let mut streams = active_streams.lock().unwrap();
                            if let Some(tx) = streams.remove(&subagent_stream_key(&run_id)) {
                                streams.insert(outcome.promoted_thread.id.clone(), tx);
                            }
                            drop(streams);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            (outcome, guard.active_state_json())
                        };

                        // 4. 立即唤醒正在阻塞等待该 run 的父 LLM 同步等待器
                        if let Some(ref orch) = orchestrator {
                            orch.notify_subagent_waiter(
                                &run_id,
                                SubagentWaitEvent::Promoted {
                                    promoted_thread_id: outcome.promoted_thread.id.clone(),
                                },
                            );
                        }
                        on_changed();

                        if let (Some(plan), Some(br)) = (outcome.idle_parent_resume_plan, bridge) {
                            tokio::spawn(async move {
                                execute_idle_parent_auto_resume(
                                    plan,
                                    br,
                                    manager,
                                    snapshots,
                                    active_streams,
                                    orchestrator,
                                    on_changed,
                                )
                                .await;
                            });
                        }

                        Ok(state)
                    })
                }),
            );
        }
    }
}

pub(crate) fn bot_disallowed_tools(bot: &crate::bot::Bot) -> Vec<String> {
    bot.metadata
        .get("disallowedTools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn requires_read_only_access(disallowed: &[String]) -> bool {
    disallowed.iter().any(|t| {
        let norm = t.trim();
        norm.eq_ignore_ascii_case("write") || norm.eq_ignore_ascii_case("edit")
    })
}

pub(crate) fn compute_bot_access_policy_from_parts(
    disallowed: Vec<String>,
    bot_allows_spawn: bool,
    conv_depth: u8,
) -> (Vec<String>, &'static str, &'static str, bool) {
    let desired_turn_access = if requires_read_only_access(&disallowed) {
        "read_only"
    } else {
        "workspace"
    };
    let desired_session_access = if desired_turn_access == "read_only"
        && bot_allows_spawn
        && conv_depth < MAX_ORCHESTRATION_DEPTH
    {
        "workspace"
    } else {
        desired_turn_access
    };
    (
        disallowed,
        desired_turn_access,
        desired_session_access,
        bot_allows_spawn,
    )
}

pub(crate) fn compute_bot_access_policy(
    bot: Option<&crate::bot::Bot>,
    conv_depth: u8,
) -> (Vec<String>, &'static str, &'static str, bool) {
    let disallowed = bot.map(bot_disallowed_tools).unwrap_or_default();
    let bot_allows_spawn = bot.is_some_and(crate::bot::bot_can_spawn_subagents);
    compute_bot_access_policy_from_parts(disallowed, bot_allows_spawn, conv_depth)
}

pub(crate) fn is_tool_disallowed(disallowed: &[String], kind: Option<&str>, title: &str) -> bool {
    if disallowed.is_empty() {
        return false;
    }
    let kind_norm = kind.map(|k| k.trim().to_ascii_lowercase());
    let title_norm = title.trim().to_ascii_lowercase();
    disallowed.iter().any(|rule| {
        let single = [rule.as_str()];
        let aliases: &[&str] = match rule.as_str() {
            "write" => &["write", "write_to_file", "create_file", "save_file"],
            "edit" => &[
                "edit",
                "edit_file",
                "replace_file_content",
                "patch",
                "delete",
            ],
            _ => &single,
        };
        if let Some(ref k) = kind_norm
            && aliases.iter().any(|a| k == a || k.contains(a))
        {
            return true;
        }
        aliases
            .iter()
            .any(|a| title_norm == *a || title_norm.starts_with(&format!("{a} ")))
    })
}
