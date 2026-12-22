use sync_engine::testkit::{fd, genesis, replica, Author};
use sync_engine::{
    project_pending, AuthoringHead, AuthoringVersion, EnvelopeIdentity, LibraryState, Outcome,
    PendingEnvelope, ProjectionState,
};
use sync_protocol::{SyncEnvelopeV1, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2};

fn flat() -> ProjectionState {
    ProjectionState::V1(LibraryState::genesis(genesis()).unwrap())
}

fn head() -> AuthoringHead {
    AuthoringHead {
        protocol_version: 2,
        snapshot_version: 1,
        nested_folders_active: false,
        accept_nested_folders: true,
    }
}

fn create(author: &mut Author, id: u64) -> SyncEnvelopeV1 {
    author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(id),
        title: format!("Folder {id}"),
    })
}

fn identity(env: &SyncEnvelopeV1) -> EnvelopeIdentity {
    EnvelopeIdentity {
        operation_id: env.operation_id,
        library_id: env.library_id,
        replica_id: env.replica_id,
        client_seq: env.client_seq,
    }
}

fn nested(author: &mut Author, id: u64, parent: u64) -> Vec<u8> {
    let env = create(author, id);
    AuthoringVersion::V2
        .encode(
            identity(&env),
            SyncOperationV2::CreateNestedFolder {
                folder_id: fd(id),
                title: format!("Folder {id}"),
                parent_folder_id: Some(fd(parent)),
            },
        )
        .unwrap()
}

fn row(bytes: &[u8], accepted_server_seq: Option<u64>) -> PendingEnvelope<'_> {
    PendingEnvelope {
        bytes,
        accepted_server_seq,
    }
}

#[test]
fn authoring_requires_explicit_activation_and_drained_v1_outbox() {
    let state = flat();
    assert_eq!(
        AuthoringVersion::select(&state, head(), false, false).unwrap(),
        AuthoringVersion::V1
    );
    assert_eq!(
        AuthoringVersion::select(&state, head(), false, true).unwrap(),
        AuthoringVersion::V2
    );
    assert!(AuthoringVersion::select(&state, head(), true, true).is_err());
    let mut denied = head();
    denied.accept_nested_folders = false;
    assert!(AuthoringVersion::select(&state, denied, false, true).is_err());
    denied = head();
    denied.protocol_version = 1;
    assert!(AuthoringVersion::select(&state, denied, false, true).is_err());
}

#[test]
fn flat_authoring_preserves_existing_canonical_bytes() {
    let mut author = Author::new(replica(1));
    let env = create(&mut author, 1);
    let operation = SyncOperationV2::Legacy {
        operation: env.operation.clone(),
    };
    let bytes = AuthoringVersion::V1
        .encode(identity(&env), operation.clone())
        .unwrap();
    assert_eq!(bytes, env.to_canonical_bytes().unwrap());
    let v2 = AuthoringVersion::V2
        .encode(identity(&env), operation)
        .unwrap();
    assert_eq!(
        SyncEnvelopeV2::parse(&v2).unwrap(),
        SyncEnvelopeV2::from_v1(env).unwrap()
    );
}

#[test]
fn acknowledged_rows_are_not_reapplied_and_activation_preserves_parent() {
    let mut author = Author::new(replica(1));
    let parent = create(&mut author, 1);
    let bytes = parent.to_canonical_bytes().unwrap();
    let confirmed = LibraryState::genesis(genesis())
        .unwrap()
        .apply(&parent)
        .unwrap()
        .0;
    let state = ProjectionState::V1(confirmed);
    let child = nested(&mut author, 2, 1);
    let projected = project_pending(
        &state,
        5,
        replica(1),
        &[row(&bytes, Some(5)), row(&child, None)],
    )
    .unwrap();
    assert_eq!(projected.outcomes, vec![None, Some(Outcome::Applied)]);
    let ProjectionState::V2(next) = projected.state else {
        panic!("expected V2");
    };
    assert_eq!(
        next.snapshot()
            .unwrap()
            .hierarchy()
            .unwrap()
            .path(fd(2))
            .unwrap(),
        vec![fd(1), fd(2)]
    );
    assert_eq!(state.version(), 1);
}

#[test]
fn accepted_but_not_displayed_remains_in_overlay() {
    let mut author = Author::new(replica(1));
    let bytes = create(&mut author, 1).to_canonical_bytes().unwrap();
    let result = project_pending(&flat(), 4, replica(1), &[row(&bytes, Some(5))]).unwrap();
    assert_eq!(result.outcomes, vec![Some(Outcome::Applied)]);
    let ProjectionState::V1(next) = result.state else {
        panic!("expected V1");
    };
    assert_eq!(next.snapshot.folders[0].folder_id, fd(1));
}

#[test]
fn outstanding_mixed_versions_refuse_without_mutating_confirmed() {
    let mut author = Author::new(replica(1));
    let parent = create(&mut author, 1).to_canonical_bytes().unwrap();
    let child = nested(&mut author, 2, 1);
    let state = flat();
    let before = state.clone();
    assert!(project_pending(
        &state,
        0,
        replica(1),
        &[row(&parent, None), row(&child, None)],
    )
    .is_err());
    assert_eq!(state, before);
}

#[test]
fn active_projection_refuses_v1_and_authoring_cannot_downgrade() {
    let mut author = Author::new(replica(1));
    let first = create(&mut author, 1);
    let bytes = AuthoringVersion::V2
        .encode(
            identity(&first),
            SyncOperationV2::Legacy {
                operation: first.operation.clone(),
            },
        )
        .unwrap();
    let active = project_pending(&flat(), 0, replica(1), &[row(&bytes, None)])
        .unwrap()
        .state;
    let next = create(&mut author, 2).to_canonical_bytes().unwrap();
    assert!(project_pending(&active, 1, replica(1), &[row(&next, None)]).is_err());
    let mut h = head();
    h.snapshot_version = 2;
    h.nested_folders_active = true;
    assert_eq!(
        AuthoringVersion::select(&active, h, false, false).unwrap(),
        AuthoringVersion::V2
    );
    h.accept_nested_folders = false;
    assert!(AuthoringVersion::select(&active, h, false, false).is_err());
}

#[test]
fn invalid_outbox_identity_order_and_bytes_refuse() {
    let mut author = Author::new(replica(1));
    let a = create(&mut author, 1).to_canonical_bytes().unwrap();
    let b = create(&mut author, 2).to_canonical_bytes().unwrap();
    let state = flat();
    assert!(project_pending(&state, 0, replica(2), &[row(&a, None)]).is_err());
    assert!(project_pending(&state, 0, replica(1), &[row(&b, None), row(&a, None)]).is_err());
    assert!(project_pending(&state, 0, replica(1), &[row(&a, None), row(&b, Some(2))]).is_err());
    assert!(project_pending(&state, 0, replica(1), &[row(&a, Some(0))]).is_err());
    let mut noncanonical = a.clone();
    noncanonical.push(b' ');
    assert!(project_pending(&state, 0, replica(1), &[row(&noncanonical, None)]).is_err());
}

#[test]
fn semantic_conflict_does_not_publish_partial_projection() {
    let mut author = Author::new(replica(1));
    let root = create(&mut author, 1);
    let confirmed = LibraryState::genesis(genesis())
        .unwrap()
        .apply(&root)
        .unwrap()
        .0;
    let state = ProjectionState::V1(confirmed);
    let first = nested(&mut author, 2, 1);
    let invalid = nested(&mut author, 3, 99);
    let before = state.clone();
    assert!(project_pending(
        &state,
        1,
        replica(1),
        &[row(&first, None), row(&invalid, None)],
    )
    .is_err());
    assert_eq!(state, before);
}
