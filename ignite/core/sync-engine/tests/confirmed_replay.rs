use sync_engine::testkit::{fd, genesis, replica, Author};
use sync_engine::{ConfirmedHead, ConfirmedReplay, LibraryState, LibraryStateV2, ProjectionState};
use sync_protocol::{
    sha256_hex, SnapshotFolderV2, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2, SyncSnapshotV2,
};

fn fixture() -> (ConfirmedHead, Vec<u8>, Vec<Vec<u8>>, LibraryStateV2) {
    let snapshot = genesis();
    let raw = snapshot.to_canonical_bytes().unwrap();
    let mut author = Author::new(replica(1));
    let parent = author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(1),
        title: "Parent".into(),
    });
    let retired = author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(2),
        title: "Retired".into(),
    });
    let delete = author.env(SyncOperationV1::DeleteFolder { folder_id: fd(2) });
    let mut state = LibraryState::genesis(snapshot).unwrap();
    for env in [&parent, &retired, &delete] {
        state.apply_in_place(env).unwrap();
    }
    let mut child = SyncEnvelopeV2::from_v1(author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(3),
        title: "Child".into(),
    }))
    .unwrap();
    child.operation = SyncOperationV2::CreateNestedFolder {
        folder_id: fd(3),
        title: "Child".into(),
        parent_folder_id: Some(fd(1)),
    };
    let state = LibraryStateV2::from_v1(state)
        .unwrap()
        .apply(&child)
        .unwrap()
        .0;
    let head = ConfirmedHead {
        library_id: state.library_id(),
        genesis_sha256: sha256_hex(&raw),
        through_server_seq: 4,
        snapshot_version: 2,
        snapshot_sha256: sha256_hex(&state.snapshot().unwrap().to_canonical_bytes().unwrap()),
    };
    let ops = vec![
        parent.to_canonical_bytes().unwrap(),
        retired.to_canonical_bytes().unwrap(),
        delete.to_canonical_bytes().unwrap(),
        child.to_canonical_bytes().unwrap(),
    ];
    (head, raw, ops, state)
}

#[test]
fn replay_reconstructs_history_and_preserves_nested_parent_links() {
    let (head, raw, ops, state) = fixture();
    let mut replay = ConfirmedReplay::new(head.clone(), &raw).unwrap();
    for (index, bytes) in ops.iter().enumerate() {
        replay = replay.advance(index as u64 + 1, bytes).unwrap();
    }
    let checkpoint = replay.finish().unwrap();
    assert_eq!(checkpoint.head(), &head);
    assert_eq!(checkpoint.state(), &ProjectionState::V2(state.clone()));
    assert_eq!(
        checkpoint.history_bytes().unwrap(),
        state.history().to_canonical_bytes().unwrap()
    );
    assert!(state.history().deleted_folders.contains(&fd(2)));
}

#[test]
fn rejects_gaps_duplicates_noncanonical_bytes_and_wrong_target() {
    let (head, raw, ops, _) = fixture();
    assert!(ConfirmedReplay::new(head.clone(), b"{}").is_err());
    assert!(ConfirmedReplay::new(head.clone(), &raw)
        .unwrap()
        .finish()
        .is_err());
    assert!(ConfirmedReplay::new(head.clone(), &raw)
        .unwrap()
        .advance(2, &ops[0])
        .is_err());
    assert!(ConfirmedReplay::new(head.clone(), &raw)
        .unwrap()
        .advance(1, &ops[1])
        .is_err());
    assert!(ConfirmedReplay::new(head.clone(), &raw)
        .unwrap()
        .advance(1, &ops[0])
        .unwrap()
        .advance(2, &ops[0])
        .is_err());
    let mut noncanonical = ops[0].clone();
    noncanonical.push(b' ');
    assert!(ConfirmedReplay::new(head.clone(), &raw)
        .unwrap()
        .advance(1, &noncanonical)
        .is_err());
    let mut wrong = head;
    wrong.snapshot_sha256 = sha256_hex(b"wrong");
    let mut replay = ConfirmedReplay::new(wrong, &raw).unwrap();
    for (index, bytes) in ops.iter().enumerate() {
        replay = replay.advance(index as u64 + 1, bytes).unwrap();
    }
    assert!(replay.finish().is_err());
}

#[test]
fn restored_v2_genesis_requires_no_activation_operation() {
    let mut snapshot = SyncSnapshotV2::from_v1(genesis()).unwrap();
    snapshot.folders.push(SnapshotFolderV2 {
        folder_id: fd(1),
        title: "Root".into(),
        parent_folder_id: None,
    });
    let raw = snapshot.to_canonical_bytes().unwrap();
    let head = ConfirmedHead {
        library_id: snapshot.library_id,
        genesis_sha256: sha256_hex(&raw),
        through_server_seq: 0,
        snapshot_version: 2,
        snapshot_sha256: sha256_hex(&raw),
    };
    let checkpoint = ConfirmedReplay::new(head.clone(), &raw)
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(checkpoint.snapshot_bytes().unwrap(), raw);
    let mut author = Author::new(replica(1));
    let legacy = author.env(SyncOperationV1::DeleteFolder { folder_id: fd(1) });
    let mut later = head;
    later.through_server_seq = 1;
    assert!(ConfirmedReplay::new(later, &raw)
        .unwrap()
        .advance(1, &legacy.to_canonical_bytes().unwrap())
        .is_err());
}

#[test]
fn staging_retarget_preserves_verification_and_rejects_conflicting_heads() {
    let (head, raw, ops, state) = fixture();
    let mut original = head.clone();
    original.through_server_seq = 3;
    original.snapshot_version = 1;
    let partial = || {
        ConfirmedReplay::new(original.clone(), &raw)
            .unwrap()
            .advance(1, &ops[0])
            .unwrap()
    };
    let mut conflicting = original.clone();
    conflicting.snapshot_sha256 = sha256_hex(b"conflict");
    assert!(partial().retarget_staging(conflicting).is_err());
    let mut regressed = original.clone();
    regressed.through_server_seq = 2;
    assert!(partial().retarget_staging(regressed).is_err());
    let mut foreign = head.clone();
    foreign.genesis_sha256 = sha256_hex(b"foreign genesis");
    assert!(partial().retarget_staging(foreign).is_err());
    assert!(partial()
        .retarget_staging(head.clone())
        .unwrap()
        .advance(2, &ops[0])
        .is_err());
    let mut wrong = head.clone();
    wrong.snapshot_sha256 = sha256_hex(b"wrong final digest");
    for target in [head.clone(), wrong] {
        let mut replay = partial().retarget_staging(target.clone()).unwrap();
        for (index, bytes) in ops.iter().enumerate().skip(1) {
            replay = replay.advance(index as u64 + 1, bytes).unwrap();
        }
        let result = replay.finish_resumable();
        if target == head {
            let checkpoint = result.unwrap();
            assert_eq!(
                checkpoint.verified().state(),
                &ProjectionState::V2(state.clone())
            );
            assert_eq!(checkpoint.operation_ids().len(), 4);
        } else {
            assert!(result.is_err());
        }
    }
}
