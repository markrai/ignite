use sync_engine::testkit::{fd, genesis, nb, replica, Author};
use sync_engine::{replay, replay_v2, LibraryState, LibraryStateV2, Outcome, SemanticErrorCode};
use sync_protocol::{
    snapshot_v2_sha256, FolderId, SyncEnvelopeV1, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2,
    SyncSnapshotV2,
};

fn legacy(author: &mut Author, operation: SyncOperationV1) -> SyncEnvelopeV2 {
    SyncEnvelopeV2::from_v1(author.env(operation)).unwrap()
}

fn create(author: &mut Author, id: u64, parent: Option<FolderId>) -> SyncEnvelopeV2 {
    let mut env = legacy(
        author,
        SyncOperationV1::CreateFolder {
            folder_id: fd(id),
            title: format!("Folder {id}"),
        },
    );
    env.operation = SyncOperationV2::CreateNestedFolder {
        folder_id: fd(id),
        title: format!("Folder {id}"),
        parent_folder_id: parent,
    };
    env
}

fn move_to(author: &mut Author, id: u64, parent: Option<FolderId>) -> SyncEnvelopeV2 {
    let mut env = legacy(author, SyncOperationV1::DeleteFolder { folder_id: fd(id) });
    env.operation = SyncOperationV2::MoveFolder {
        folder_id: fd(id),
        parent_folder_id: parent,
    };
    env
}

fn file(author: &mut Author, notebook: u64, folder: u64) -> SyncEnvelopeV2 {
    legacy(
        author,
        SyncOperationV1::SetNotebookFolder {
            notebook_id: nb(notebook),
            folder_id: Some(fd(folder)),
        },
    )
}

fn delete(author: &mut Author, id: u64) -> SyncEnvelopeV2 {
    legacy(author, SyncOperationV1::DeleteFolder { folder_id: fd(id) })
}

fn initial() -> SyncSnapshotV2 {
    SyncSnapshotV2::from_v1(genesis()).unwrap()
}

fn tree(author: &mut Author) -> LibraryStateV2 {
    let operations = [
        create(author, 1, None),
        create(author, 2, Some(fd(1))),
        create(author, 3, Some(fd(2))),
        create(author, 4, None),
        file(author, 1, 2),
        file(author, 2, 3),
    ];
    replay_v2(initial(), &operations).unwrap()
}

#[test]
fn legacy_replay_preserves_flat_state_and_identity_history() {
    let mut author = Author::new(replica(1));
    let operations = [
        author.env(SyncOperationV1::CreateFolder {
            folder_id: fd(1),
            title: "Work".into(),
        }),
        author.env(SyncOperationV1::SetNotebookFolder {
            notebook_id: nb(1),
            folder_id: Some(fd(1)),
        }),
        author.env(SyncOperationV1::DeleteFolder { folder_id: fd(1) }),
        author.env(SyncOperationV1::RenameNotebook {
            notebook_id: nb(2),
            title: "Projects".into(),
        }),
    ];
    let v1 = replay(genesis(), &operations).unwrap();
    let converted: Vec<_> = operations
        .iter()
        .cloned()
        .map(|env| SyncEnvelopeV2::from_v1(env).unwrap())
        .collect();
    let v2 = replay_v2(initial(), &converted).unwrap();
    assert_eq!(v2.snapshot().unwrap().into_v1().unwrap(), v1.snapshot);
    assert_eq!(v2.history(), &v1.history);
    assert_eq!(LibraryStateV2::from_v1(v1).unwrap(), v2);
}

#[test]
fn moves_keep_contents_and_folder_order() {
    let mut author = Author::new(replica(1));
    let state = tree(&mut author);
    let before = state.snapshot().unwrap();
    let moved = state
        .apply(&move_to(&mut author, 2, Some(fd(4))))
        .unwrap()
        .0;
    let after = moved.snapshot().unwrap();
    assert_eq!(after.notebooks, before.notebooks);
    assert_eq!(after.folders[1].parent_folder_id, Some(fd(4)));
    assert_eq!(after.folders[2].parent_folder_id, Some(fd(2)));
    assert_eq!(
        after.hierarchy().unwrap().path(fd(3)).unwrap(),
        vec![fd(4), fd(2), fd(3)]
    );
    assert_ne!(
        snapshot_v2_sha256(&before).unwrap(),
        snapshot_v2_sha256(&after).unwrap()
    );
}

#[test]
fn delete_promotes_direct_members_and_children_without_losing_content() {
    let mut author = Author::new(replica(1));
    let state = tree(&mut author);
    let before = state.snapshot().unwrap();
    let next = state.apply(&delete(&mut author, 2)).unwrap().0;
    let mut expected = before;
    expected.folders.remove(1);
    expected.folders[1].parent_folder_id = Some(fd(1));
    expected.notebooks[0].folder_id = Some(fd(1));
    assert_eq!(next.snapshot().unwrap(), expected);
    assert!(next.history().deleted_folders.contains(&fd(2)));
    let again = next.apply(&delete(&mut author, 2)).unwrap();
    assert!(matches!(again.1, Outcome::NoOp(_)));
    assert_eq!(again.0, next);
}

#[test]
fn reject_cycles_depth_overflow_and_unknown_destinations_atomically() {
    let mut author = Author::new(replica(1));
    let state = tree(&mut author);
    let before = state.clone();
    let operations = [
        move_to(&mut author, 1, Some(fd(3))),
        move_to(&mut author, 4, Some(fd(3))),
        create(&mut author, 5, Some(fd(3))),
        move_to(&mut author, 2, Some(fd(99))),
        move_to(&mut author, 4, Some(fd(4))),
    ];
    for op in operations {
        assert!(state.apply(&op).is_err());
        assert_eq!(state, before);
    }
}

#[test]
fn deletion_wins_over_offline_moves_and_prevents_id_reuse() {
    let mut author = Author::new(replica(1));
    let mut offline = Author::new(replica(2));
    let state = tree(&mut author);
    let deleted = state.apply(&delete(&mut author, 4)).unwrap().0;
    for op in [
        move_to(&mut offline, 4, Some(fd(1))),
        move_to(&mut offline, 2, Some(fd(4))),
        file(&mut offline, 3, 4),
    ] {
        let (next, outcome) = deleted.apply(&op).unwrap();
        assert!(matches!(outcome, Outcome::NoOp(_)));
        assert_eq!(next, deleted);
    }
    let reuse = create(&mut offline, 4, None);
    assert_eq!(
        deleted.apply(&reuse).unwrap_err().code,
        SemanticErrorCode::DuplicateFolder
    );
    let child = create(&mut offline, 5, Some(fd(4)));
    assert_eq!(
        deleted.apply(&child).unwrap_err().code,
        SemanticErrorCode::UnknownFolder
    );
}

#[test]
fn competing_moves_follow_canonical_order_and_refuse_cycles() {
    let mut a = Author::new(replica(1));
    let mut b = Author::new(replica(2));
    let first = [create(&mut a, 1, None), create(&mut a, 2, None)];
    let state = replay_v2(initial(), &first).unwrap();
    let left = move_to(&mut a, 1, Some(fd(2)));
    let right = move_to(&mut b, 2, Some(fd(1)));
    let next = state.apply(&left).unwrap().0;
    assert!(next.apply(&right).is_err());
    let other = state.apply(&right).unwrap().0;
    assert!(other.apply(&left).is_err());
    let home = move_to(&mut b, 1, None);
    let all = [first[0].clone(), first[1].clone(), left, home];
    let one = replay_v2(initial(), &all).unwrap();
    let two = replay_v2(initial(), &all).unwrap();
    assert_eq!(one, two);
    assert_eq!(one.snapshot().unwrap().folders[0].parent_folder_id, None);
}

#[test]
fn envelope_versions_validation_and_identity_are_strict() {
    let mut author = Author::new(replica(1));
    let old = author.env(SyncOperationV1::DeleteFolder { folder_id: fd(1) });
    let new = SyncEnvelopeV2::from_v1(old.clone()).unwrap();
    assert_eq!(new.operation_id, old.operation_id);
    assert_eq!(new.client_seq, old.client_seq);
    assert_eq!(new.library_id, old.library_id);
    assert_eq!(new.replica_id, old.replica_id);
    assert!(SyncEnvelopeV2::parse(&old.to_canonical_bytes().unwrap()).is_err());
    let bytes = new.to_canonical_bytes().unwrap();
    assert_eq!(SyncEnvelopeV2::parse(&bytes).unwrap(), new);
    assert!(SyncEnvelopeV1::parse(&bytes).is_err());
    let nested = create(&mut author, 2, Some(fd(1)));
    let bytes = nested.to_canonical_bytes().unwrap();
    assert_eq!(SyncEnvelopeV2::parse(&bytes).unwrap(), nested);
    let mut bad = nested;
    bad.client_seq = 0;
    assert!(bad.to_canonical_bytes().is_err());
    let bad = move_to(&mut author, 1, Some(fd(1)));
    assert!(bad.to_canonical_bytes().is_err());
}

#[test]
fn restored_state_retains_tombstones_and_nested_paths() {
    let mut author = Author::new(replica(1));
    let state = tree(&mut author);
    let state = state.apply(&delete(&mut author, 4)).unwrap().0;
    let snapshot = state.snapshot().unwrap();
    let restored = LibraryStateV2::from_parts(snapshot, state.history().clone()).unwrap();
    assert_eq!(restored, state);
    let duplicate = create(&mut author, 4, None);
    assert!(restored.apply(&duplicate).is_err());
    let invalid = LibraryState::genesis(genesis()).unwrap();
    let mut history = invalid.history;
    history.deleted_folders.insert(fd(1));
    assert!(LibraryStateV2::from_parts(state.snapshot().unwrap(), history).is_err());
}

#[test]
fn borrowed_snapshot_encoding_matches_owned_canonical_state() {
    let mut author = Author::new(replica(1));
    let mut state = LibraryStateV2::genesis(initial()).unwrap();
    let operations = [
        create(&mut author, 1, None),
        create(&mut author, 2, Some(fd(1))),
        file(&mut author, 1, 2),
        move_to(&mut author, 2, None),
        delete(&mut author, 1),
        delete(&mut author, 2),
    ];
    for env in &operations {
        let expected = state.apply(env).unwrap();
        let (actual, outcome) = state.apply_owned(env).unwrap();
        assert_eq!(actual, expected.0);
        assert_eq!(outcome, expected.1);
        let snapshot = actual.snapshot().unwrap();
        assert_eq!(actual.clone().into_snapshot().unwrap(), snapshot);
        assert_eq!(
            actual.snapshot_bytes().unwrap(),
            snapshot.to_canonical_bytes().unwrap()
        );
        assert_eq!(
            actual.snapshot_sha256().unwrap(),
            snapshot_v2_sha256(&snapshot).unwrap()
        );
        state = actual;
    }
}
