mod common;

use std::io::{Cursor, Write};
use std::sync::atomic::Ordering;

use backup_archive::{
    inspect_reader, inspect_versioned_reader, verify_versioned_reader_into, RestoreErrorKind,
    VersionedEntrySink, ZipErrorCode,
};
use backup_export::{
    export_backup, export_backup_versioned, Credential, ExportOptions, HttpSource, Secret,
};
use common::*;
use portable_backup::{
    BackupErrorCode, BackupManifestV2, Limits, SnapshotSource, VerifiedSnapshotV2,
    VersionedSnapshot,
};
use scribe_sync_server::{ServerConfig, ServerHandle, Store, TokenVerifier};
use sync_engine::testkit::{fd, replica, Author};
use sync_protocol::{
    sha256_hex, Sha256Hex, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2, SyncSnapshotV2,
};

fn nested_entries() -> Vec<(String, Vec<u8>)> {
    let mut entries = logical_entries();
    let mut deep = SyncSnapshotV2::from_v1(library_a()).unwrap();
    deep.folders[1].parent_folder_id = Some(fd(1));
    entries[1].1 = deep.to_canonical_bytes().unwrap();
    let manifest = BackupManifestV2::for_snapshots(
        &[
            SnapshotSource {
                through_server_seq: 4211,
                canonical_bytes: &entries[1].1,
            },
            SnapshotSource {
                through_server_seq: 7,
                canonical_bytes: &entries[2].1,
            },
        ],
        &Limits::DEFAULT,
    )
    .unwrap();
    entries[0].1 = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    entries
}

#[derive(Default)]
struct Sink {
    snapshots: Vec<VerifiedSnapshotV2>,
    blobs: Vec<Sha256Hex>,
}

impl VersionedEntrySink for Sink {
    fn snapshot(&mut self, snapshot: VerifiedSnapshotV2) -> Result<(), String> {
        self.snapshots.push(snapshot);
        Ok(())
    }

    fn begin_blob(&mut self, _: &Sha256Hex, _: u64) -> Result<Box<dyn Write>, String> {
        Ok(Box::new(std::io::sink()))
    }

    fn blob_verified(&mut self, sha: &Sha256Hex, _: Box<dyn Write>) -> Result<(), String> {
        self.blobs.push(sha.clone());
        Ok(())
    }
}

#[test]
fn versioned_zip_stages_exact_mixed_snapshots_and_fences_legacy_reader() {
    let entries = nested_entries();
    let mut reversed = entries.clone();
    reversed.reverse();
    let bytes = RawZip::of(&reversed).build();
    let mut sink = Sink::default();
    let plan = verify_versioned_reader_into(&mut Cursor::new(&bytes), &Limits::DEFAULT, &mut sink)
        .unwrap();
    assert_eq!(plan.archive_sha256, sha256_hex(&bytes));
    assert_eq!(sink.blobs.len(), 2);
    assert_eq!(sink.snapshots.len(), 2);
    for snapshot in sink.snapshots {
        let source = snapshot.source();
        let path = format!(
            "libraries/{}/snapshot.json",
            source.library.source_library_id
        );
        let expected = &entries.iter().find(|(n, _)| *n == path).unwrap().1;
        assert_eq!(&snapshot.snapshot().to_canonical_bytes().unwrap(), expected);
    }
    let error = inspect_reader(&mut Cursor::new(&bytes), &Limits::DEFAULT).unwrap_err();
    assert_eq!(
        error.kind,
        RestoreErrorKind::Backup(BackupErrorCode::UnsupportedVersion)
    );
}

#[test]
fn versioned_zip_rejects_bad_crc_and_missing_entries() {
    let entries = nested_entries();
    let mut raw = RawZip::of(&entries);
    raw.entries[1].crc = Some(0);
    let err =
        inspect_versioned_reader(&mut Cursor::new(raw.build()), &Limits::DEFAULT).unwrap_err();
    assert_eq!(err.kind, RestoreErrorKind::Zip(ZipErrorCode::CrcMismatch));

    let mut raw = RawZip::of(&entries);
    raw.entries.pop();
    let err =
        inspect_versioned_reader(&mut Cursor::new(raw.build()), &Limits::DEFAULT).unwrap_err();
    assert_eq!(
        err.kind,
        RestoreErrorKind::Backup(BackupErrorCode::MissingBlob)
    );
}

#[test]
fn negotiated_export_reads_actual_mixed_server_without_mutating_it() {
    const TOKEN: &str = "archive-reader-versioned-token";
    let data = TempDir::new("versioned-server");
    let store = Store::open(&data.0).unwrap();
    for (name, bytes) in logical_entries() {
        if let Some(sha) = name.strip_prefix("blobs/") {
            store.put_blob(sha, &bytes).unwrap();
        }
    }
    for snapshot in [library_a(), library_b()] {
        store
            .bootstrap(&snapshot.to_canonical_bytes().unwrap())
            .unwrap();
    }
    let mut author = Author::new(replica(1));
    let mut env = SyncEnvelopeV2::from_v1(author.env(SyncOperationV1::CreateFolder {
        folder_id: fd(3),
        title: "Nested".into(),
    }))
    .unwrap();
    env.operation = SyncOperationV2::CreateNestedFolder {
        folder_id: fd(3),
        title: "Nested".into(),
        parent_folder_id: Some(fd(1)),
    };
    store.accept_nested_folders.store(true, Ordering::SeqCst);
    store
        .submit_v2(&lib_a().to_string(), &[env.to_canonical_bytes().unwrap()])
        .unwrap();
    store.accept_nested_folders.store(false, Ordering::SeqCst);
    let before = store.snapshot_v2(&lib_a().to_string()).unwrap();
    let server = ServerHandle::start_with(
        "127.0.0.1:0".parse().unwrap(),
        store,
        ServerConfig {
            auth: Some(TokenVerifier::for_token(TOKEN)),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let out = TempDir::new("versioned-export");
    let destination = out.0.join("mixed.zip");
    let source = HttpSource::new(
        &server.base_url(),
        Some(Credential::Bearer(Secret::new(TOKEN))),
    )
    .unwrap();
    let report = export_backup_versioned(
        &source,
        &destination,
        &Limits::DEFAULT,
        &ExportOptions::default(),
    )
    .unwrap();
    let mut sink = Sink::default();
    let plan = verify_versioned_reader_into(
        &mut std::fs::File::open(&destination).unwrap(),
        &Limits::DEFAULT,
        &mut sink,
    )
    .unwrap();
    assert_eq!(plan.manifest, report.manifest);
    assert_eq!(plan.archive_sha256, report.archive_sha256);
    assert_eq!(plan.manifest.libraries[0].snapshot_version, 2);
    assert_eq!(plan.manifest.libraries[1].snapshot_version, 1);
    let deep = sink
        .snapshots
        .iter()
        .find(|s| s.snapshot().library_id() == lib_a())
        .unwrap();
    assert_eq!(
        deep.snapshot().to_canonical_bytes().unwrap(),
        before.snapshot_bytes
    );
    let VersionedSnapshot::V2(snapshot) = deep.snapshot() else {
        panic!("expected nested snapshot");
    };
    assert_eq!(snapshot.folders[2].parent_folder_id, Some(fd(1)));
    let old = out.0.join("old.zip");
    assert!(export_backup(&source, &old, &Limits::DEFAULT).is_err());
    assert!(!old.exists());
    let repeated = out.0.join("repeated.zip");
    let again = export_backup_versioned(
        &source,
        &repeated,
        &Limits::DEFAULT,
        &ExportOptions::default(),
    )
    .unwrap();
    assert_eq!(again.archive_sha256, report.archive_sha256);
    server.shutdown();
}
