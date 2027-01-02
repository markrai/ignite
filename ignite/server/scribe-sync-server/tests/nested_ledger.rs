use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use scribe_sync_server::store::{DB_FILE, SCHEMA_VERSION};
use scribe_sync_server::{Store, StoreError};
use sync_engine::testkit::{self, fd, genesis, nb, replica, Author};
use sync_protocol::{
    sha256_hex, FolderId, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2, SyncSnapshotV1,
    SyncSnapshotV2,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("ignite-nested-ledger-{now}-{n}")))
    }

    fn schema(&self) -> i64 {
        Connection::open(self.0.join(DB_FILE))
            .unwrap()
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn bootstrap(dir: &TempDir) -> (Store, String, Vec<u8>) {
    let store = Store::open(&dir.0).unwrap();
    let (blob, _) = testkit::blob_background();
    store.put_blob(sha256_hex(&blob).as_str(), &blob).unwrap();
    let snapshot = genesis();
    let lib = snapshot.library_id.to_string();
    let bytes = snapshot.to_canonical_bytes().unwrap();
    store.bootstrap(&bytes).unwrap();
    (store, lib, bytes)
}

fn nested(author: &mut Author, id: u64, parent: Option<FolderId>) -> SyncEnvelopeV2 {
    let mut env = SyncEnvelopeV2::from_v1(author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(id),
        title: format!("Folder {id}"),
    }))
    .unwrap();
    env.operation = SyncOperationV2::CreateNestedFolder {
        folder_id: fd(id),
        title: format!("Folder {id}"),
        parent_folder_id: parent,
    };
    env
}

fn legacy(author: &mut Author, operation: SyncOperationV1) -> Vec<u8> {
    author.env(operation).to_canonical_bytes().unwrap()
}

fn v2(author: &mut Author, operation: SyncOperationV1) -> Vec<u8> {
    SyncEnvelopeV2::from_v1(author.env(operation))
        .unwrap()
        .to_canonical_bytes()
        .unwrap()
}

fn assert_upgrade<T: std::fmt::Debug>(result: Result<T, StoreError>) {
    assert!(matches!(
        result,
        Err(StoreError::Conflict {
            code: "upgrade_required",
            ..
        })
    ));
}

#[test]
fn activation_preserves_original_bytes_and_fences_v1_after_restart() {
    let dir = TempDir::new();
    let (store, lib, genesis_bytes) = bootstrap(&dir);
    let mut author = Author::new(replica(1));
    let root = legacy(
        &mut author,
        SyncOperationV1::CreateFolder {
            folder_id: fd(1),
            title: "Work".into(),
        },
    );
    assert_eq!(
        store.submit(&lib, std::slice::from_ref(&root)).unwrap().0,
        1
    );
    let child = nested(&mut author, 2, Some(fd(1)));
    let bytes = child.to_canonical_bytes().unwrap();
    assert!(store.submit_v2(&lib, std::slice::from_ref(&bytes)).is_err());
    assert_eq!(dir.schema(), SCHEMA_VERSION);
    assert!(!store.nested_folders_active(&lib).unwrap());
    assert_eq!(store.snapshot(&lib).unwrap().through_server_seq, 1);
    assert!(store.verify_replay(&lib).unwrap());

    store.accept_nested_folders.store(true, Ordering::SeqCst);
    assert_eq!(
        store
            .submit_v2(&lib, std::slice::from_ref(&bytes))
            .unwrap()
            .0,
        2
    );
    assert!(store.nested_folders_active(&lib).unwrap());
    assert!(dir.schema() > SCHEMA_VERSION);
    assert_eq!(store.genesis_v2(&lib).unwrap(), genesis_bytes);
    let (head, tail) = store.tail_v2(&lib, 0, 10).unwrap();
    assert_eq!(head, 2);
    assert_eq!(tail[0].envelope_bytes, root);
    assert_eq!(tail[1].envelope_bytes, bytes);
    let current = store.snapshot_v2(&lib).unwrap();
    let snapshot = SyncSnapshotV2::parse(&current.snapshot_bytes).unwrap();
    assert_eq!(snapshot.folders[1].parent_folder_id, Some(fd(1)));
    assert_eq!(
        current.snapshot_sha256,
        sha256_hex(&current.snapshot_bytes).to_string()
    );
    assert!(store.verify_replay(&lib).unwrap());

    assert_upgrade(store.library(&lib));
    assert_upgrade(store.genesis(&lib));
    assert_upgrade(store.snapshot(&lib));
    assert_upgrade(store.tail(&lib, 0, 10));
    assert_upgrade(store.list_libraries());
    assert_upgrade(store.bootstrap(&genesis_bytes));
    assert_upgrade(store.submit(&lib, &[root]));
    let response = scribe_sync_server::http::route(
        &store,
        "GET",
        &format!("/v1/libraries/{lib}/snapshot"),
        &[],
    );
    assert_eq!(response.status, 409);

    store.accept_nested_folders.store(false, Ordering::SeqCst);
    let (_, retry) = store.submit_v2(&lib, std::slice::from_ref(&bytes)).unwrap();
    assert!(retry[0].duplicate);
    let mut conflict = child;
    conflict.operation = SyncOperationV2::MoveFolder {
        folder_id: fd(2),
        parent_folder_id: None,
    };
    assert!(matches!(
        store.submit_v2(&lib, &[conflict.to_canonical_bytes().unwrap()]),
        Err(StoreError::Conflict {
            code: "operation_id_conflict",
            ..
        })
    ));
    let later = nested(&mut author, 3, Some(fd(2)))
        .to_canonical_bytes()
        .unwrap();
    assert!(store.submit_v2(&lib, &[later]).is_err());
    drop(store);

    let reopened = Store::open(&dir.0).unwrap();
    assert!(reopened.nested_folders_active(&lib).unwrap());
    assert!(!reopened.accept_nested_folders.load(Ordering::SeqCst));
    assert!(reopened.verify_replay(&lib).unwrap());
    assert_eq!(reopened.snapshot_v2(&lib).unwrap(), current);
    assert_upgrade(reopened.snapshot(&lib));
}

#[test]
fn invalid_batch_and_commit_failure_do_not_activate_or_consume_sequences() {
    let dir = TempDir::new();
    let (store, lib, original) = bootstrap(&dir);
    let mut author = Author::new(replica(1));
    let root = nested(&mut author, 1, None).to_canonical_bytes().unwrap();
    let mut child = nested(&mut author, 2, Some(fd(99)));
    let bad = child.to_canonical_bytes().unwrap();
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    assert!(store.submit_v2(&lib, &[root.clone(), bad]).is_err());
    assert_eq!(dir.schema(), SCHEMA_VERSION);
    assert_eq!(store.snapshot(&lib).unwrap().snapshot_bytes, original);
    assert!(store.tail(&lib, 0, 10).unwrap().1.is_empty());
    assert!(!store.nested_folders_active(&lib).unwrap());

    child.operation = SyncOperationV2::CreateNestedFolder {
        folder_id: fd(2),
        title: "Child".into(),
        parent_folder_id: Some(fd(1)),
    };
    let batch = [root, child.to_canonical_bytes().unwrap()];
    store
        .hooks
        .fail_submit_before_commit
        .store(true, Ordering::SeqCst);
    assert!(store.submit_v2(&lib, &batch).is_err());
    assert_eq!(dir.schema(), SCHEMA_VERSION);
    assert!(!store.nested_folders_active(&lib).unwrap());
    assert!(store.tail(&lib, 0, 10).unwrap().1.is_empty());

    store
        .hooks
        .fail_submit_before_commit
        .store(false, Ordering::SeqCst);
    assert_eq!(store.submit_v2(&lib, &batch).unwrap().0, 2);
    assert!(store.verify_replay(&lib).unwrap());
    assert!(store.nested_folders_active(&lib).unwrap());
}

#[test]
fn nested_wrapped_operations_still_obey_existing_server_gates() {
    let dir = TempDir::new();
    let (store, lib, _) = bootstrap(&dir);
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    let mut author = Author::new(replica(1));
    let bytes = v2(
        &mut author,
        SyncOperationV1::SetPageBackground {
            notebook_id: nb(1),
            page_id: testkit::pg(1),
            background: sync_protocol::BackgroundRef::Blank,
        },
    );
    assert!(matches!(
        store.submit_v2(&lib, std::slice::from_ref(&bytes)),
        Err(StoreError::BadRequest {
            code: "unsupported_operation",
            ..
        })
    ));
    assert!(!store.nested_folders_active(&lib).unwrap());
    store
        .accept_set_page_background
        .store(true, Ordering::SeqCst);
    assert_eq!(store.submit_v2(&lib, &[bytes]).unwrap().0, 1);
    assert!(store.verify_replay(&lib).unwrap());
}

#[test]
fn activation_on_noop_is_still_durable_and_other_flat_libraries_remain_flat() {
    let dir = TempDir::new();
    let (store, lib, _) = bootstrap(&dir);
    let mut other = genesis();
    other.library_id = sync_protocol::LibraryId::from_uuid(testkit::uuid7(1, 2)).unwrap();
    let other_lib = other.library_id.to_string();
    let other_bytes = other.to_canonical_bytes().unwrap();
    store.bootstrap(&other_bytes).unwrap();

    let mut author = Author::new(replica(1));
    let root = legacy(
        &mut author,
        SyncOperationV1::CreateFolder {
            folder_id: fd(1),
            title: "Work".into(),
        },
    );
    let delete = legacy(
        &mut author,
        SyncOperationV1::DeleteFolder { folder_id: fd(1) },
    );
    store.submit(&lib, &[root, delete]).unwrap();
    let mut env =
        SyncEnvelopeV2::from_v1(author.env(SyncOperationV1::DeleteFolder { folder_id: fd(1) }))
            .unwrap();
    env.operation = SyncOperationV2::MoveFolder {
        folder_id: fd(1),
        parent_folder_id: None,
    };
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    let (head, results) = store
        .submit_v2(&lib, &[env.to_canonical_bytes().unwrap()])
        .unwrap();
    assert_eq!(head, 3);
    assert_eq!(results[0].outcome, "noop");
    assert!(store.nested_folders_active(&lib).unwrap());
    assert!(SyncSnapshotV2::parse(&store.snapshot_v2(&lib).unwrap().snapshot_bytes).is_ok());
    assert!(store.verify_replay(&lib).unwrap());

    assert!(!store.nested_folders_active(&other_lib).unwrap());
    let other_snapshot = store.snapshot(&other_lib).unwrap();
    assert_eq!(other_snapshot.snapshot_bytes, other_bytes);
    assert!(SyncSnapshotV1::parse(&other_snapshot.snapshot_bytes).is_ok());
    assert!(store.verify_replay(&other_lib).unwrap());
}

#[test]
fn http_negotiation_keeps_v1_compatible_and_activation_disabled_by_default() {
    use scribe_sync_server::http::route;

    let dir = TempDir::new();
    let (store, lib, _) = bootstrap(&dir);
    let base = format!("/v1/libraries/{lib}");
    let old = route(&store, "GET", &base, &[]);
    assert_eq!(old.status, 200);
    let old: serde_json::Value = serde_json::from_slice(&old.body).unwrap();
    assert!(old.get("protocol_version").is_none());
    assert!(old.get("accept_nested_folders").is_none());

    let head = route(&store, "GET", &format!("{base}?protocol=2"), &[]);
    assert_eq!(head.status, 200);
    let head: serde_json::Value = serde_json::from_slice(&head.body).unwrap();
    assert_eq!(head["protocol_version"], 2);
    assert_eq!(head["snapshot_version"], 1);
    assert_eq!(head["nested_folders_active"], false);
    assert_eq!(head["accept_nested_folders"], false);
    assert_eq!(head["snapshot_sha256"], old["snapshot_sha256"]);
    assert_eq!(head["head_server_seq"], old["head_server_seq"]);

    for suffix in [
        "protocol=3",
        "protocol=",
        "protocol",
        "protocol=1&protocol=2",
    ] {
        let invalid = route(&store, "GET", &format!("{base}?{suffix}"), &[]);
        assert_eq!(invalid.status, 400);
    }

    let mut author = Author::new(replica(1));
    let envelope = nested(&mut author, 1, None).to_canonical_bytes().unwrap();
    let body = format!(
        r#"{{"envelopes":[{}]}}"#,
        std::str::from_utf8(&envelope).unwrap()
    );
    let refused = route(
        &store,
        "POST",
        &format!("{base}/operations?protocol=2"),
        body.as_bytes(),
    );
    assert_eq!(refused.status, 400);
    assert_eq!(store.snapshot(&lib).unwrap().through_server_seq, 0);
    assert!(!store.nested_folders_active(&lib).unwrap());
    assert_eq!(dir.schema(), SCHEMA_VERSION);
}

#[test]
fn http_v2_activation_preserves_mixed_tail_and_fences_old_clients() {
    use scribe_sync_server::http::route;

    let dir = TempDir::new();
    let (store, lib, genesis_bytes) = bootstrap(&dir);
    let base = format!("/v1/libraries/{lib}");
    let mut author = Author::new(replica(1));
    let root = legacy(
        &mut author,
        SyncOperationV1::CreateFolder {
            folder_id: fd(1),
            title: "Root".into(),
        },
    );
    store.submit(&lib, std::slice::from_ref(&root)).unwrap();
    let child = nested(&mut author, 2, Some(fd(1)));
    let bytes = child.to_canonical_bytes().unwrap();
    let body = format!(
        r#"{{"envelopes":[{}]}}"#,
        std::str::from_utf8(&bytes).unwrap()
    );

    store.accept_nested_folders.store(true, Ordering::SeqCst);
    let submit_url = format!("{base}/operations?protocol=2");
    let accepted = route(&store, "POST", &submit_url, body.as_bytes());
    assert_eq!(accepted.status, 200);
    let current = store.snapshot_v2(&lib).unwrap();
    let head = route(&store, "GET", &format!("{base}?protocol=2"), &[]);
    let head: serde_json::Value = serde_json::from_slice(&head.body).unwrap();
    assert_eq!(head["snapshot_version"], 2);
    assert_eq!(head["nested_folders_active"], true);
    assert_eq!(head["head_server_seq"], 2);
    assert_eq!(head["snapshot_sha256"], current.snapshot_sha256);

    let list = route(&store, "GET", "/v1/libraries?protocol=2", &[]);
    assert_eq!(list.status, 200);
    let list: serde_json::Value = serde_json::from_slice(&list.body).unwrap();
    assert_eq!(list["v"], 2);
    assert_eq!(list["libraries"][0]["snapshot_version"], 2);
    assert_eq!(list["libraries"][0]["library_id"], lib);

    for (suffix, expected) in [
        ("genesis", genesis_bytes.as_slice()),
        ("snapshot", current.snapshot_bytes.as_slice()),
    ] {
        let reply = route(&store, "GET", &format!("{base}/{suffix}?protocol=2"), &[]);
        assert_eq!(reply.status, 200);
        let body = std::str::from_utf8(&reply.body).unwrap();
        assert!(body.contains(std::str::from_utf8(expected).unwrap()));
    }
    let tail = route(
        &store,
        "GET",
        &format!("{base}/operations?after=0&limit=2&protocol=2"),
        &[],
    );
    assert_eq!(tail.status, 200);
    let tail = std::str::from_utf8(&tail.body).unwrap();
    assert!(tail.contains(std::str::from_utf8(&root).unwrap()));
    assert!(tail.contains(std::str::from_utf8(&bytes).unwrap()));

    for suffix in ["", "/genesis", "/snapshot", "/operations"] {
        let old = route(&store, "GET", &format!("{base}{suffix}"), &[]);
        assert_eq!(old.status, 409);
    }
    assert_eq!(route(&store, "GET", "/v1/libraries", &[]).status, 409);
    store.accept_nested_folders.store(false, Ordering::SeqCst);
    let retry = route(&store, "POST", &submit_url, body.as_bytes());
    assert_eq!(retry.status, 200);
    let retry: serde_json::Value = serde_json::from_slice(&retry.body).unwrap();
    assert_eq!(retry["results"][0]["duplicate"], true);
    assert!(store.verify_replay(&lib).unwrap());
}

#[test]
fn metadata_heads_match_committed_snapshot_across_activation_and_retries() {
    let dir = TempDir::new();
    let (store, lib, _) = bootstrap(&dir);
    let check = |version| {
        let (info, head, actual_version) = store.head_v2(&lib).unwrap();
        let snapshot = store.snapshot_v2(&lib).unwrap();
        assert_eq!(actual_version, version);
        assert_eq!(info.head_server_seq, snapshot.through_server_seq);
        assert_eq!(head.through_server_seq, snapshot.through_server_seq);
        assert_eq!(head.snapshot_sha256, snapshot.snapshot_sha256);
        assert!(store.verify_replay(&lib).unwrap());
    };
    check(1);
    let mut author = Author::new(replica(1));
    let first = legacy(
        &mut author,
        SyncOperationV1::CreateFolder {
            folder_id: fd(1),
            title: "Root".into(),
        },
    );
    store.submit(&lib, &[first]).unwrap();
    check(1);
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    let child = nested(&mut author, 2, Some(fd(1)))
        .to_canonical_bytes()
        .unwrap();
    let delete = v2(
        &mut author,
        SyncOperationV1::DeleteFolder { folder_id: fd(1) },
    );
    let batch = [child, delete];
    store.submit_v2(&lib, &batch).unwrap();
    check(2);
    let before = store.snapshot_v2(&lib).unwrap();
    let (_, receipts) = store.submit_v2(&lib, &batch).unwrap();
    assert!(receipts.iter().all(|r| r.duplicate));
    assert_eq!(store.snapshot_v2(&lib).unwrap(), before);
    assert_upgrade(store.head_v1(&lib));
    check(2);
}

#[test]
fn oversized_page_refuses_new_operations_atomically_in_both_protocols() {
    use sync_engine::CHECKPOINT_COMPONENT_MAX_BYTES;
    use sync_protocol::{to_canonical_json, MAX_TEXT_CHARS};

    for versioned in [false, true] {
        let dir = TempDir::new();
        let store = Store::open(&dir.0).unwrap();
        let (blob, _) = testkit::blob_background();
        store.put_blob(sha256_hex(&blob).as_str(), &blob).unwrap();
        store.accept_nested_folders.store(true, Ordering::SeqCst);
        let mut snapshot = genesis();
        let lib = snapshot.library_id.to_string();
        let content = "🖋".repeat(MAX_TEXT_CHARS);
        let page = &mut snapshot.notebooks[0].pages[1];
        let text = testkit::text_obj(1, &content);
        page.texts.push(text.clone());
        let one = to_canonical_json(page).unwrap().len();
        let extra = to_canonical_json(&text).unwrap().len() + 1;
        let count = 1 + (CHECKPOINT_COMPONENT_MAX_BYTES - one) / extra;
        for i in 2..count {
            page.texts.push(testkit::text_obj(i as u64, &content));
        }
        assert!(to_canonical_json(page).unwrap().len() + extra <= CHECKPOINT_COMPONENT_MAX_BYTES);
        let raw = snapshot.to_canonical_bytes().unwrap();
        store.bootstrap(&raw).unwrap();
        let mut author = Author::new(replica(1));
        let operation = |id| SyncOperationV1::AddText {
            notebook_id: nb(1),
            page_id: testkit::pg(2),
            text: testkit::text_obj(id, &content),
        };
        let encode = if versioned { v2 } else { legacy };
        let first = encode(&mut author, operation(count as u64));
        let second = encode(&mut author, operation(count as u64 + 1));
        let submit = |ops: &[Vec<u8>]| {
            if versioned {
                store.submit_v2(&lib, ops)
            } else {
                store.submit(&lib, ops)
            }
        };
        assert!(matches!(
            submit(&[first.clone(), second.clone()]),
            Err(StoreError::Semantic { index: 1, .. })
        ));
        assert_eq!(store.snapshot(&lib).unwrap().snapshot_bytes, raw);
        assert!(!store.nested_folders_active(&lib).unwrap());
        assert_eq!(submit(std::slice::from_ref(&first)).unwrap().0, 1);
        assert_eq!(submit(std::slice::from_ref(&first)).unwrap().0, 1);
        assert!(matches!(
            submit(&[second]),
            Err(StoreError::Semantic { index: 0, .. })
        ));
        let current = if versioned {
            store.snapshot_v2(&lib).unwrap()
        } else {
            store.snapshot(&lib).unwrap()
        };
        assert_eq!(current.through_server_seq, 1);
        assert!(store.verify_replay(&lib).unwrap());

        let page = &mut snapshot.notebooks[0].pages[1];
        page.texts.push(testkit::text_obj(count as u64, &content));
        page.texts
            .push(testkit::text_obj(count as u64 + 1, &content));
        let oversized = snapshot.to_canonical_bytes().unwrap();
        let other = TempDir::new();
        let empty = Store::open(&other.0).unwrap();
        assert!(matches!(
            empty.bootstrap(&oversized),
            Err(StoreError::BadRequest {
                code: "page_size_limit",
                ..
            })
        ));
        assert!(empty.library(&lib).is_err());
    }
}
