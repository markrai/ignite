use scribe_web_wasm::handle;
use serde_json::{json, Value};
use sync_engine::testkit::{fd, genesis, replica, Author};
use sync_engine::LibraryState;
use sync_protocol::{SyncEnvelopeV1, SyncEnvelopeV2, SyncOperationV1};

fn call(request: Value) -> Value {
    serde_json::from_str(&handle(&request.to_string())).unwrap()
}

fn setup() -> (Value, Author, SyncEnvelopeV1) {
    let mut author = Author::new(replica(1));
    let parent = author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(1),
        title: "Parent".into(),
    });
    let state = LibraryState::genesis(genesis())
        .unwrap()
        .apply(&parent)
        .unwrap()
        .0;
    let projection = json!({
        "snapshot_version": 1,
        "snapshot": String::from_utf8(state.snapshot.to_canonical_bytes().unwrap()).unwrap(),
        "history": String::from_utf8(state.history.to_canonical_bytes().unwrap()).unwrap(),
        "confirmed_through": "1",
        "replica_id": replica(1),
        "rows": []
    });
    (projection, author, parent)
}

fn prepare(projection: Value, next: &SyncEnvelopeV1) -> Value {
    json!({
        "fn": "prepare_replica_operation",
        "request": {
            "projection": projection,
            "head": {
                "protocol_version": 2,
                "snapshot_version": 1,
                "nested_folders_active": false,
                "accept_nested_folders": true
            },
            "request_activation": true,
            "operation_id": next.operation_id,
            "client_seq": next.client_seq.to_string(),
            "operation": {
                "type": "create_nested_folder",
                "folder_id": fd(2),
                "title": "Child",
                "parent_folder_id": fd(1)
            }
        }
    })
}

#[test]
fn prepare_projects_nested_child_and_keeps_original_envelope() {
    let (projection, mut author, _) = setup();
    let next = author.env(SyncOperationV1::DeleteFolder { folder_id: fd(2) });
    let request = prepare(projection.clone(), &next);
    let result = call(request);
    let output: Value = serde_json::from_str(result["ok"].as_str().unwrap()).unwrap();
    let envelope = output["envelope"].as_str().unwrap();
    let parsed = SyncEnvelopeV2::parse(envelope.as_bytes()).unwrap();
    assert_eq!(parsed.operation_id, next.operation_id);
    assert_eq!(parsed.client_seq, next.client_seq);
    assert_eq!(parsed.to_canonical_bytes().unwrap(), envelope.as_bytes());
    let mut pending = projection;
    pending["rows"] = json!([{ "envelope": envelope }]);
    let replayed = call(json!({"fn": "project_replica_pending", "request": pending}));
    let projected: Value = serde_json::from_str(replayed["ok"].as_str().unwrap()).unwrap();
    assert_eq!(projected, output["projection"]);
    assert_eq!(projected["snapshot_version"], 2);
    let snapshot: Value = serde_json::from_str(projected["snapshot"].as_str().unwrap()).unwrap();
    assert_eq!(snapshot["folders"][1]["parent_folder_id"], json!(fd(1)));
}

#[test]
fn refuses_activation_with_unconfirmed_v1_or_gate_off() {
    let (mut projection, mut author, _) = setup();
    let pending = author.env(SyncOperationV1::RenameFolder {
        folder_id: fd(1),
        title: "Renamed".into(),
    });
    let next = author.env(SyncOperationV1::DeleteFolder { folder_id: fd(2) });
    projection["rows"] = json!([{
        "envelope": String::from_utf8(pending.to_canonical_bytes().unwrap()).unwrap()
    }]);
    assert!(call(prepare(projection.clone(), &next))["err"].is_string());
    projection["rows"] = json!([]);
    let mut denied = prepare(projection, &next);
    denied["request"]["head"]["accept_nested_folders"] = json!(false);
    assert!(call(denied)["err"].is_string());
}

#[test]
fn sequence_above_javascript_integer_range_survives_preparation() {
    let (projection, mut author, _) = setup();
    author.next_seq = 9_007_199_254_740_993;
    let next = author.env(SyncOperationV1::DeleteFolder { folder_id: fd(2) });
    let result = call(prepare(projection, &next));
    let output: Value = serde_json::from_str(result["ok"].as_str().unwrap()).unwrap();
    let envelope = output["envelope"].as_str().unwrap();
    assert_eq!(
        SyncEnvelopeV2::parse(envelope.as_bytes())
            .unwrap()
            .client_seq,
        next.client_seq
    );
}
