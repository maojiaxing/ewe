use super::{fake::FakeWorker, *};
use serde_json::{Value, json};
use sheepcote_proto::rpc::{ErrorKind, RpcError};

const VECTORS: &str = include_str!("../../../../../docs/designs/turn_execution_v1_cases.json");

fn fixture() -> (Value, Start, FakeWorker) {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(vectors["protocol"], PROTOCOL);
    let start: Start =
        serde_json::from_value(vectors["requests"]["start_a"]["params"].clone()).unwrap();
    let worker = FakeWorker::new(
        start.scope.clone(),
        start.window_id.clone(),
        start.binding.clone(),
    );
    (vectors, start, worker)
}

fn assert_subset(case: &str, actual: &Value, expected: &Value) {
    if let Some(fields) = expected.as_object() {
        for (key, value) in fields {
            let field = actual
                .get(key)
                .unwrap_or_else(|| panic!("{case}: missing {key}"));
            assert_subset(case, field, value);
        }
    } else {
        assert_eq!(actual, expected, "{case}");
    }
}

fn round_trip(worker: &mut FakeWorker, id: RpcId, source: &Value) -> Value {
    let request: Request = serde_json::from_value(source.clone()).unwrap();
    let wire = request.encode(id.clone(), &worker.capabilities).unwrap();
    assert_eq!(source["method"], wire.method);
    assert_eq!(wire.params, source["params"]);
    let decoded = serde_json::from_value(serde_json::to_value(&wire).unwrap()).unwrap();
    let result = worker.call(decoded);
    let response = match &result {
        Ok(receipt) => RpcResponse::ok(wire.id, json!(receipt)),
        Err(details) => {
            let kind = match details.reason {
                Reason::SessionBusy => ErrorKind::Busy,
                Reason::NotFound => ErrorKind::NotFound,
                _ => ErrorKind::Conflict,
            };
            RpcResponse::err(
                Some(wire.id),
                RpcError::from_kind(kind, "exec").with_details(json!(details)),
            )
        }
    };
    let wire = json!(response);
    let response = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(request.decode_response(&id, &response), result);
    wire
}

#[test]
fn shared_execution_cases_v01_to_v08() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for (index, case) in cases.iter().enumerate() {
        let name = case["id"].as_str().unwrap();
        assert_eq!(name, format!("V{:02}", index + 1));
        let (_, start, mut worker) = fixture();
        let a = &start.operation_id;
        let b = vectors["requests"]["start_b"]["params"]["operation_id"]
            .as_str()
            .unwrap();
        for (seq, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            if let Some(key) = step["request"].as_str() {
                let wire = round_trip(
                    &mut worker,
                    RpcId::Number(seq as i64),
                    &vectors["requests"][key],
                );
                assert_subset(name, &wire, &step["expect"]);
                continue;
            }
            match step["harness"].as_str().unwrap() {
                "prompt_a" => assert!(worker.prompt(a)),
                "prompt_b" => {
                    let active = worker.active.clone().unwrap();
                    assert!(worker.prompt(&active));
                }
                "finish_a_hold_release" => {
                    worker.finish(a);
                    assert_eq!(worker.active.as_ref(), Some(a));
                }
                "release_a" => {
                    worker.release(a);
                    assert!(worker.active.is_none());
                }
                "replay_a_terminal" => {
                    worker.finish(a);
                    worker.release(a);
                    assert_eq!(worker.active.as_deref(), Some(b));
                }
                "replace_controller" => {
                    worker.scope.runtime_id = "56406443-0a23-4d62-9740-826ba31d0034".into();
                    worker.scope.control_generation = "8".into();
                }
                "expire_window_keep_control" => worker.window_id.clear(),
                "rebuild_worker_store" => {
                    worker.scope.worker_store_id = "3473f97b-ad9c-423b-a053-1335bb4f3f3b".into()
                }
                other => panic!("{name}: unexpected harness barrier {other}"),
            }
        }
        assert_eq!(
            json!(worker.prompt_texts),
            case["expected_prompt_texts"],
            "{name}"
        );
        if let Some(id) = worker.active.clone() {
            worker.finish(&id);
            worker.release(&id);
        }
        assert!(worker.active.is_none());
        assert_eq!(
            json!(worker.prompt_texts),
            case["expected_prompt_texts"],
            "{name}"
        );
    }
}

#[test]
fn wire_ids_and_counters_follow_sc0() {
    let (_, mut start, worker) = fixture();
    start.scope.control_generation = "18446744073709551616".into();
    assert!(Request::Start(start.clone()).valid_ids());
    start.binding.binding_generation = "-1".into();
    assert!(!Request::Start(start.clone()).valid_ids());
    start.binding = worker.binding;
    start.operation_id = start.operation_id.to_uppercase();
    assert_eq!(
        Request::Start(start).encode(RpcId::Number(1), &worker.capabilities),
        Err(Reason::InvalidSpec)
    );
}

#[test]
fn discovery_does_not_enable_a_worker_without_execution_features() {
    let (_, start, worker) = fixture();
    let mut caps = worker.capabilities;
    caps.features.clear();
    let response = || RpcResponse::ok(RpcId::Number(1), json!(caps));
    let discovered = Capabilities::from_response(&caps.machine_id, response()).unwrap();
    assert_eq!(discovered.check_start(&start), Err(Reason::Unsupported));
    assert_eq!(
        Capabilities::from_response("other", response()),
        Err(Reason::StoreMismatch)
    );
}

#[test]
fn missing_features_fail_closed_before_start() {
    let (_, mut start, worker) = fixture();
    for feature in REQUIRED
        .into_iter()
        .chain(["enforced_read_only", "scoped_approval"])
    {
        let mut caps = worker.capabilities.clone();
        caps.features.retain(|f| f != feature);
        assert_eq!(
            Request::Start(start.clone()).encode(RpcId::Number(1), &caps),
            Err(Reason::Unsupported)
        );
    }
    let mut caps = worker.capabilities;
    caps.features.retain(|f| f != "workspace_exclusion");
    assert_eq!(caps.check_start(&start), Ok(()));
    start.access = AgentAccessLevel::Workspace;
    assert_eq!(caps.check_start(&start), Err(Reason::Unsupported));
    caps.features.push("workspace_exclusion".into());
    start.model = Some("other".into());
    assert_eq!(caps.check_start(&start), Err(Reason::Unsupported));
    start.model = None;
    start.effort = Some("high".into());
    assert_eq!(caps.check_start(&start), Err(Reason::Unsupported));
    start.effort = None;
    caps.protocol.clear();
    assert_eq!(caps.check_start(&start), Err(Reason::Unsupported));
}

#[test]
fn cancel_before_prompt_and_binding_conflict() {
    let (vectors, start, mut worker) = fixture();
    let mut cancel: Cancel =
        serde_json::from_value(vectors["requests"]["cancel_a"]["params"].clone()).unwrap();
    worker.call(Request::Start(start.clone())).unwrap();
    let mut stale = cancel.clone();
    stale.binding = Some(Binding {
        binding_generation: "2".into(),
        ..start.binding.clone()
    });
    stale.operation_id = "9f896097-1eb4-4059-9a35-d22a8df9e3cb".into();
    assert_eq!(
        worker.call(Request::Cancel(stale)).unwrap_err().reason,
        Reason::BindingConflict
    );
    let get = Request::GetOperation(GetOperation {
        scope: start.scope,
        operation_id: start.operation_id.clone(),
    });
    assert!(
        !worker
            .call(get.clone())
            .unwrap()
            .execution
            .unwrap()
            .cancel_requested
    );
    cancel.binding = Some(start.binding);
    worker.call(Request::Cancel(cancel)).unwrap();
    assert!(!worker.prompt(&start.operation_id));
    worker.finish(&start.operation_id);
    worker.release(&start.operation_id);
    let e = worker.call(get).unwrap().execution.unwrap();
    assert_eq!(e.stop_reason, Some(StopReason::Cancelled));
    assert!(e.released && worker.prompt_texts.is_empty());
}

#[test]
fn permission_reply_requires_scoped_approval_and_exact_disposition() {
    let (_, start, worker) = fixture();
    let id = RpcId::Number(1);
    let reply = PermissionReply {
        scope: start.scope,
        window_id: start.window_id,
        operation_id: "8e694746-325f-4e05-8eb2-8849af31f1b2".into(),
        start_id: start.operation_id,
        turn_id: "53098418-3ed8-42e6-ae9b-447aa45eb098".into(),
        permission_id: "972724d2-6a83-4781-837c-55ca40b34495".into(),
        permission_revision: "3".into(),
        decision: PermissionDecision::Deny,
    };
    let request = Request::PermissionReply(reply.clone());
    let mut caps = worker.capabilities;
    let wire = request.encode(id.clone(), &caps).unwrap();
    assert_eq!(wire.method, "agent.exec.permission_reply");
    assert_eq!(wire.params["permission_revision"], "3");
    assert_eq!(wire.params["decision"], "deny");
    caps.features.retain(|f| f != "scoped_approval");
    assert_eq!(request.encode(id.clone(), &caps), Err(Reason::Unsupported));
    for (permission, disposition) in [
        (&reply.permission_id, "allowed"),
        (&reply.start_id, "denied"),
    ] {
        let result = json!({"operation_id":reply.operation_id,"status":"committed",
            "value":{"permission_id":permission,"disposition":disposition}});
        let response = RpcResponse::ok(id.clone(), result);
        assert_eq!(
            request.decode_response(&id, &response).unwrap_err().outcome,
            Outcome::Unknown
        );
    }
}

#[test]
fn retry_metadata_cannot_supply_start_evidence() {
    let (_, start, _) = fixture();
    let request = Request::Start(start);
    let id = RpcId::Number(1);
    let mut busy = json!(request.details(Reason::Capacity, Outcome::NotStarted));
    busy["retry_after_ms"] = json!(99);
    let decode = |details, retryable| {
        let mut error = RpcError::from_kind(ErrorKind::Busy, "busy")
            .with_details(details)
            .with_retry_after(800);
        error.data.as_mut().unwrap().retryable = retryable;
        request
            .decode_response(&id, &RpcResponse::err(Some(id.clone()), error))
            .unwrap_err()
    };
    assert_eq!(decode(busy.clone(), false).retry_after_ms, None);
    assert_eq!(decode(busy.clone(), true).retry_after_ms, Some(800));
    for (key, value) in [
        ("operation_id", Value::Null),
        (
            "operation_id",
            json!(ewe_core::turn_scheduler::new_id().unwrap()),
        ),
        ("target_start_id", json!(request.operation_id())),
        ("outcome", json!("unknown")),
        ("reason", json!("execution_unknown")),
    ] {
        let mut malformed = busy.clone();
        malformed[key] = value;
        let details = decode(malformed, true);
        assert_eq!(
            (details.outcome, details.retry_after_ms),
            (Outcome::Unknown, None)
        );
    }
}

#[test]
fn missing_or_mismatched_evidence_is_unknown() {
    let (_, start, mut worker) = fixture();
    let request = Request::Start(start);
    let id = RpcId::Number(1);
    let mut receipt = worker.call(request.clone()).unwrap();
    receipt.operation_id.clear();
    let error = RpcError::from_kind(ErrorKind::Busy, "session_busy");
    for response in [
        RpcResponse::ok(id.clone(), json!(receipt)),
        RpcResponse::err(Some(id.clone()), error.clone()),
        RpcResponse::err(
            Some(id.clone()),
            error
                .clone()
                .with_details(json!({"reason":"stale_control", "outcome":"not_started"})),
        ),
        RpcResponse::err(
            Some(RpcId::Number(2)),
            error.with_details(json!({"reason":"session_busy", "outcome":"not_started"})),
        ),
    ] {
        assert_eq!(
            request.decode_response(&id, &response).unwrap_err().outcome,
            Outcome::Unknown
        );
    }
}
