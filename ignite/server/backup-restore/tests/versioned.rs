mod common;

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use backup_restore::{
    restore_backup, restore_backup_versioned, ImportErrorKind, RestoreOptions,
};
use common::*;
use portable_backup::{BackupManifestV2, Limits, SnapshotSource};
use scribe_sync_server::{Store, StoreError};
use sync_engine::testkit::{fd, replica, Author};
use sync_protocol::{
    SyncEnvelopeV2, SyncOperationV1, SyncOperationV2, SyncSnapshotV1, SyncSnapshotV2,
};

struct MixedBackup {
    _backup: Backup,
    path: PathBuf,
    nested: SyncSnapshotV2,
    flat: SyncSnapshotV1,
}

impl MixedBackup {
    fn new() -> Self {
        let backup = Backup::create();
        let mut nested =
            SyncSnapshotV2::from_v1(SyncSnapshotV1::parse(&backup.source_snapshot(lib_a())).unwrap())
                .unwrap();
        nested.folders[1].parent_folder_id = Some(fd(1));
        let flat = SyncSnapshotV1::parse(&backup.source_snapshot(lib_b())).unwrap();
        let a = nested.to_canonical_bytes().unwrap();
        let b = flat.to_canonical_bytes().unwrap();
        let manifest = BackupManifestV2::for_snapshots(
            &[
                SnapshotSource {
                    through_server_seq: 3,
                    canonical_bytes: &a,
                },
                SnapshotSource {
                    through_server_seq: 0,
                    canonical_bytes: &b,
                },
            ],
            &Limits::DEFAULT,
        )
        .unwrap();
        let path = backup.variant("mixed.zip", |entries| {
            entries[0].1 = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
            let name = format!("libraries/{}/snapshot.json", lib_a());
            entries.iter_mut().find(|(n, _)| *n == name).unwrap().1 = a;
        });
        Self {
            _backup: backup,
            path,
            nested,
            flat,
        }
    }

    fn expected(&self) -> (Vec<u8>, Vec<u8>) {
        let mut nested = self.nested.clone();
        let mut flat = self.flat.clone();
        nested.library_id = dest(1);
        flat.library_id = dest(2);
        (
            nested.to_canonical_bytes().unwrap(),
            flat.to_canonical_bytes().unwrap(),
        )
    }
}

fn assert_published(store: &Store, backup: &MixedBackup) {
    let (nested, flat) = backup.expected();
    let a = dest(1).to_string();
    let b = dest(2).to_string();
    let list = store.list_libraries_v2().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].0.library_id, dest(1));
    assert_eq!(list[0].1, 2);
    assert_eq!(list[1].0.library_id, dest(2));
    assert_eq!(list[1].1, 1);
    assert!(store.nested_folders_active(&a).unwrap());
    assert!(!store.nested_folders_active(&b).unwrap());
    assert_eq!(store.genesis_v2(&a).unwrap(), nested);
    assert_eq!(store.snapshot_v2(&a).unwrap().snapshot_bytes, nested);
    assert_eq!(store.genesis(&b).unwrap(), flat);
    assert_eq!(store.snapshot(&b).unwrap().snapshot_bytes, flat);
    for id in [&a, &b] {
        assert_eq!(store.head_v2(id).unwrap().0.head_server_seq, 0);
        assert!(store.tail_v2(id, 0, 10).unwrap().1.is_empty());
        assert!(store.verify_replay(id).unwrap());
    }
    assert!(matches!(
        store.snapshot(&a),
        Err(StoreError::Conflict {
            code: "upgrade_required",
            ..
        })
    ));
    assert!(store.list_libraries().is_err());
    assert!(store.unindexed_blob_files().unwrap().is_empty());
}

#[test]
fn versioned_restore_publishes_exact_genesis_and_replays_after_restart() {
    let backup = MixedBackup::new();
    let data = TempDir::new("mixed-restore");
    let store = Store::open(&data.0).unwrap();
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    let report = restore_backup_versioned(
        &store,
        &backup.path,
        &mapping(),
        &RestoreOptions::default(),
    )
    .unwrap();
    assert_eq!(report.libraries.len(), 2);
    assert_eq!(report.blobs_installed, 2);
    assert_published(&store, &backup);
    drop(store);
    let store = Store::open(&data.0).unwrap();
    assert!(!store.accept_nested_folders.load(Ordering::SeqCst));
    assert_published(&store, &backup);

    let mut author = Author::new(replica(1));
    let mut env = SyncEnvelopeV2::from_v1(author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(3),
        title: "Third level".into(),
    }))
    .unwrap();
    env.library_id = dest(1);
    env.operation = SyncOperationV2::CreateNestedFolder {
        folder_id: fd(3),
        title: "Third level".into(),
        parent_folder_id: Some(fd(2)),
    };
    let bytes = env.to_canonical_bytes().unwrap();
    let id = dest(1).to_string();
    assert!(store.submit_v2(&id, std::slice::from_ref(&bytes)).is_err());
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    assert_eq!(store.submit_v2(&id, &[bytes]).unwrap().0, 1);
    assert!(store.verify_replay(&id).unwrap());
    let current = store.snapshot_v2(&id).unwrap();
    let snapshot = SyncSnapshotV2::parse(&current.snapshot_bytes).unwrap();
    assert_eq!(snapshot.folders[2].parent_folder_id, Some(fd(2)));
}

#[test]
fn default_gate_and_legacy_restore_refuse_without_installing_blobs() {
    let backup = MixedBackup::new();
    let data = TempDir::new("mixed-refusal");
    let store = Store::open(&data.0).unwrap();
    let before = observe(&store, &data.0);
    let err = restore_backup_versioned(
        &store,
        &backup.path,
        &mapping(),
        &RestoreOptions::default(),
    )
    .unwrap_err();
    assert_eq!(
        err.kind,
        ImportErrorKind::Store("unsupported_version".into())
    );
    assert_eq!(observe(&store, &data.0), before);
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    assert!(restore_backup(&store, &backup.path, &mapping(), &RestoreOptions::default()).is_err());
    assert_eq!(observe(&store, &data.0), before);
}

#[test]
fn failure_after_nested_insert_rolls_back_library_marker_and_blob_index() {
    let backup = MixedBackup::new();
    let data = TempDir::new("mixed-rollback");
    let store = Store::open(&data.0).unwrap();
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    store
        .hooks
        .fail_bootstrap_many_after_libraries
        .store(1, Ordering::SeqCst);
    assert!(restore_backup_versioned(
        &store,
        &backup.path,
        &mapping(),
        &RestoreOptions::default(),
    )
    .is_err());
    assert!(store.list_libraries().unwrap().is_empty());
    assert!(store.list_libraries_v2().unwrap().is_empty());
    assert_eq!(store.unindexed_blob_files().unwrap().len(), 2);
    drop(store);
    let store = Store::open(&data.0).unwrap();
    assert!(store.list_libraries().unwrap().is_empty());
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    let report = restore_backup_versioned(
        &store,
        &backup.path,
        &mapping(),
        &RestoreOptions::default(),
    )
    .unwrap();
    assert_eq!(report.blobs_already_present, 2);
    assert_published(&store, &backup);
}

#[test]
fn commit_uncertainty_preserves_entire_batch_and_refuses_replacement() {
    let backup = MixedBackup::new();
    let data = TempDir::new("mixed-uncertain");
    let store = Store::open(&data.0).unwrap();
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    store
        .hooks
        .fail_bootstrap_many_after_commit
        .store(true, Ordering::SeqCst);
    let err = restore_backup_versioned(
        &store,
        &backup.path,
        &mapping(),
        &RestoreOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.kind, ImportErrorKind::Store("commit_uncertain".into()));
    drop(store);
    let store = Store::open(&data.0).unwrap();
    assert_published(&store, &backup);
    let err = restore_backup_versioned(
        &store,
        &backup.path,
        &mapping(),
        &RestoreOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.kind, ImportErrorKind::Conflict);
    assert_published(&store, &backup);
}
