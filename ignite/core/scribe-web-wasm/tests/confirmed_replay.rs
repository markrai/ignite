use scribe_web_wasm::handle;
use serde_json::{json, Value};
use sync_engine::testkit::{fd, genesis, replica, Author};
use sync_engine::{LibraryState, LibraryStateV2};
use sync_protocol::{sha256_hex, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2};

fn fixture() -> (Value, LibraryStateV2) {
    let genesis = genesis();
    let raw = String::from_utf8(genesis.to_canonical_bytes().unwrap()).unwrap();
    let hash = sha256_hex(raw.as_bytes());
    let id = genesis.library_id;
    let mut author = Author::new(replica(1));
    let parent = author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(1),
        title: "Parent".into(),
    });
    let mut child = SyncEnvelopeV2::from_v1(author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(2),
        title: "Child".into(),
    }))
    .unwrap();
    child.operation = SyncOperationV2::CreateNestedFolder {
        folder_id: fd(2),
        title: "Child".into(),
        parent_folder_id: Some(fd(1)),
    };
    let state = LibraryState::genesis(genesis)
        .unwrap()
        .apply(&parent)
        .unwrap()
        .0;
    let state = LibraryStateV2::from_v1(state)
        .unwrap()
        .apply(&child)
        .unwrap()
        .0;
    let p = String::from_utf8(parent.to_canonical_bytes().unwrap()).unwrap();
    let c = String::from_utf8(child.to_canonical_bytes().unwrap()).unwrap();
    let request = json!({
        "fn": "verify_confirmed_replay",
        "request": {
            "library_id": id,
            "genesis_sha256": hash,
            "through_server_seq": "2",
            "snapshot_version": 2,
            "snapshot_sha256": sha256_hex(&state.snapshot().unwrap().to_canonical_bytes().unwrap()),
            "genesis_response": format!(
                r#"{{"library_id":"{id}","genesis_sha256":"{hash}","snapshot":{raw}}}"#
            ),
            "tail_responses": [
                format!(
                    r#"{{"library_id":"{id}","head_server_seq":3,"operations":[{{"server_seq":1,"envelope":{p}}}],"next_after":1}}"#
                ),
                format!(
                    r#"{{"library_id":"{id}","head_server_seq":3,"operations":[{{"server_seq":2,"envelope":{c}}}],"next_after":2}}"#
                )
            ]
        }
    });
    (request, state)
}

fn call(request: &Value) -> Value {
    serde_json::from_str(&handle(&request.to_string())).unwrap()
}

#[test]
fn verifies_original_raw_envelopes_against_fixed_head() {
    let (request, expected) = fixture();
    let result = call(&request);
    let checkpoint: Value = serde_json::from_str(result["ok"].as_str().unwrap()).unwrap();
    assert_eq!(checkpoint["confirmed_through"], "2");
    assert_eq!(checkpoint["snapshot_version"], 2);
    assert_eq!(
        checkpoint["snapshot"].as_str().unwrap().as_bytes(),
        expected.snapshot().unwrap().to_canonical_bytes().unwrap()
    );
    assert_eq!(
        checkpoint["history"].as_str().unwrap().as_bytes(),
        expected.history().to_canonical_bytes().unwrap()
    );
}

#[test]
fn rejects_missing_tail_and_forged_cursor() {
    let (mut request, _) = fixture();
    request["request"]["tail_responses"]
        .as_array_mut()
        .unwrap()
        .pop();
    assert!(call(&request)["err"].is_string());

    let (mut request, _) = fixture();
    let raw = request["request"]["tail_responses"][1].as_str().unwrap();
    request["request"]["tail_responses"][1] =
        json!(raw.replace("\"next_after\":2", "\"next_after\":1"));
    assert!(call(&request)["err"].is_string());
}

#[test]
fn rejects_reencoded_envelope_even_when_semantics_are_identical() {
    let (mut request, _) = fixture();
    let raw = request["request"]["tail_responses"][0].as_str().unwrap();
    request["request"]["tail_responses"][0] =
        json!(raw.replace("\"envelope\":{", "\"envelope\":{ "));
    assert!(call(&request)["err"].is_string());
}

#[test]
fn replica_proof_contains_only_exact_verified_own_receipts() {
    let (mut request, _) = fixture();
    request["request"]["replica_id"] = json!(replica(1));
    let result = call(&request);
    let checkpoint: Value = serde_json::from_str(result["ok"].as_str().unwrap()).unwrap();
    assert_eq!(checkpoint["replica"]["replica_id"], json!(replica(1)));
    let operations = checkpoint["replica"]["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 2);
    for (i, receipt) in operations.iter().enumerate() {
        let seq = (i + 1).to_string();
        assert_eq!(receipt["client_seq"], seq);
        assert_eq!(receipt["server_seq"], seq);
        let raw = request["request"]["tail_responses"][i].as_str().unwrap();
        assert!(raw.contains(receipt["envelope"].as_str().unwrap()));
    }
    request["request"]["replica_id"] = json!(replica(2));
    let result = call(&request);
    let checkpoint: Value = serde_json::from_str(result["ok"].as_str().unwrap()).unwrap();
    assert_eq!(checkpoint["replica"]["operations"], json!([]));
}

#[test]
fn streamed_replay_matches_atomic_verification_and_discards_failed_sessions() {
    let (mut request, _) = fixture();
    request["request"]["replica_id"] = json!(replica(1));
    let original = request["request"].clone();
    let expected = call(&json!({
        "fn": "verify_replay_generation",
        "request": {"replay": original}
    }));
    assert!(expected["ok"].is_string());
    let mut replay = original.clone();
    let pages = replay["tail_responses"].as_array().unwrap().clone();
    replay["tail_responses"] = json!([]);
    let begin = json!({
        "fn": "begin_replay_stream",
        "request": {"replay": replay}
    });
    let start = call(&begin);
    let id = start["ok"].as_str().unwrap();
    assert!(call(&begin)["err"].is_string());
    for (i, page) in pages.iter().enumerate() {
        let response = call(&json!({
            "fn": "advance_replay_stream", "stream_id": id, "tail_response": page
        }));
        assert_eq!(response["ok"], (i + 1).to_string());
    }
    let finish = json!({"fn": "finish_replay_stream", "stream_id": id});
    assert_eq!(call(&finish), expected);
    assert!(call(&finish)["err"].is_string());

    let start = call(&begin);
    let id = start["ok"].as_str().unwrap();
    assert!(call(&json!({"fn": "finish_replay_stream", "stream_id": id}))["err"].is_string());
    let start = call(&begin);
    let id = start["ok"].as_str().unwrap();
    assert!(call(&json!({
        "fn": "advance_replay_stream", "stream_id": id, "tail_response": pages[1]
    }))["err"]
        .is_string());
    let start = call(&begin);
    let id = start["ok"].as_str().unwrap();
    assert!(call(&json!({
        "fn": "advance_replay_stream",
        "stream_id": id,
        "tail_response": " ".repeat(8 * 1024 * 1024 + 1)
    }))["err"]
        .as_str()
        .unwrap()
        .contains("admission limit"));
    let start = call(&begin);
    let id = start["ok"].as_str().unwrap();
    assert!(call(&json!({"fn": "abort_replay_stream", "stream_id": id}))["ok"].is_string());
}
