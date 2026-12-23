mod common;

use common::{blob_map, library_a, library_a_id, library_b, library_b_id};
use portable_backup::{
    rekey_versioned_library, BackupErrorCode as C, BackupManifestV1, BackupManifestV2,
    BackupVerifier, BackupVerifierV2, Limits, SnapshotSource, VersionedSnapshot,
};
use sync_engine::testkit::{fd, uuid7};
use sync_protocol::{sha256_hex, LibraryId, SnapshotFolderV2, SyncSnapshotV2};

fn nested() -> SyncSnapshotV2 {
    let mut s = SyncSnapshotV2::from_v1(library_a()).unwrap();
    s.folders[1].parent_folder_id = Some(fd(1));
    s.folders.push(SnapshotFolderV2 {
        folder_id: fd(3),
        title: "Deep".into(),
        parent_folder_id: Some(fd(2)),
    });
    s.notebooks[0].folder_id = Some(fd(3));
    s
}

fn fixture() -> (BackupManifestV2, Vec<u8>, Vec<u8>) {
    let a = nested().to_canonical_bytes().unwrap();
    let b = library_b().to_canonical_bytes().unwrap();
    let manifest = BackupManifestV2::for_snapshots(
        &[
            SnapshotSource {
                through_server_seq: 71,
                canonical_bytes: &a,
            },
            SnapshotSource {
                through_server_seq: 12,
                canonical_bytes: &b,
            },
        ],
        &Limits::DEFAULT,
    )
    .unwrap();
    (manifest, a, b)
}

#[test]
fn mixed_versions_preserve_original_bytes_and_share_blobs() {
    let (manifest, a, b) = fixture();
    assert_eq!(manifest.format_version, 2);
    assert_eq!(manifest.libraries[0].snapshot_version, 2);
    assert_eq!(manifest.libraries[1].snapshot_version, 1);
    assert_eq!(manifest.blobs.len(), 2);
    let bytes = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    assert_eq!(
        BackupManifestV2::parse(&bytes, &Limits::DEFAULT).unwrap(),
        manifest
    );
    let reversed = BackupManifestV2::for_snapshots(
        &[
            SnapshotSource {
                through_server_seq: 12,
                canonical_bytes: &b,
            },
            SnapshotSource {
                through_server_seq: 71,
                canonical_bytes: &a,
            },
        ],
        &Limits::DEFAULT,
    )
    .unwrap();
    assert_eq!(reversed, manifest);
    let mut verifier = BackupVerifierV2::new(&bytes, &Limits::DEFAULT).unwrap();
    let flat = verifier.add_snapshot(library_b_id(), &b[..]).unwrap();
    for (sha, blob) in blob_map() {
        verifier.verify_blob(&sha, &blob[..]).unwrap();
    }
    let deep = verifier.add_snapshot(library_a_id(), &a[..]).unwrap();
    assert_eq!(flat.snapshot(), &VersionedSnapshot::V1(library_b()));
    assert_eq!(deep.snapshot(), &VersionedSnapshot::V2(nested()));
    assert_eq!(flat.snapshot().to_canonical_bytes().unwrap(), b);
    assert_eq!(deep.snapshot().to_canonical_bytes().unwrap(), a);
    assert_eq!(deep.source().library.source_through_server_seq, 71);
    assert_eq!(verifier.finish().unwrap().manifest(), &manifest);
}

#[test]
fn rekey_preserves_nested_hierarchy_and_all_page_content() {
    let (manifest, a, b) = fixture();
    let bytes = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    let mut verifier = BackupVerifierV2::new(&bytes, &Limits::DEFAULT).unwrap();
    let deep = verifier.add_snapshot(library_a_id(), &a[..]).unwrap();
    let flat = verifier.add_snapshot(library_b_id(), &b[..]).unwrap();
    for (sha, blob) in blob_map() {
        verifier.verify_blob(&sha, &blob[..]).unwrap();
    }
    verifier.finish().unwrap();
    let new_id = LibraryId::from_uuid(uuid7(1, 91)).unwrap();
    let restored = rekey_versioned_library(&deep, new_id).unwrap();
    let mut expected = nested();
    expected.library_id = new_id;
    assert_eq!(
        SyncSnapshotV2::parse(&restored.canonical_bytes).unwrap(),
        expected
    );
    assert_eq!(restored.source_snapshot_sha256, sha256_hex(&a));
    assert_ne!(
        restored.source_snapshot_sha256,
        restored.restored_snapshot_sha256
    );
    assert_eq!(
        rekey_versioned_library(&deep, library_a_id())
            .unwrap_err()
            .code,
        C::SameLibrary
    );
    let mut expected_flat = library_b();
    expected_flat.library_id = new_id;
    assert_eq!(
        rekey_versioned_library(&flat, new_id)
            .unwrap()
            .canonical_bytes,
        expected_flat.to_canonical_bytes().unwrap()
    );
}

#[test]
fn legacy_reader_refuses_new_format_and_v2_reader_refuses_legacy_format() {
    let (manifest, _, _) = fixture();
    let bytes = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    assert_eq!(
        BackupVerifier::new(&bytes, &Limits::DEFAULT)
            .unwrap_err()
            .code,
        C::UnsupportedVersion
    );
    let old = common::backup();
    assert_eq!(
        BackupVerifierV2::new(&old.manifest, &Limits::DEFAULT)
            .unwrap_err()
            .code,
        C::UnsupportedVersion
    );
    assert_eq!(
        BackupManifestV1::parse(&old.manifest, &Limits::DEFAULT)
            .unwrap()
            .to_canonical_bytes(&Limits::DEFAULT)
            .unwrap(),
        old.manifest
    );
}

#[test]
fn wrong_snapshot_version_poisoning_and_invalid_hierarchy() {
    let (mut manifest, a, _) = fixture();
    manifest.libraries[0].snapshot_version = 1;
    let bytes = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    let mut verifier = BackupVerifierV2::new(&bytes, &Limits::DEFAULT).unwrap();
    assert_eq!(
        verifier
            .add_snapshot(library_a_id(), &a[..])
            .unwrap_err()
            .code,
        C::UnsupportedVersion
    );
    assert_eq!(verifier.finish().unwrap_err().code, C::Aborted);

    let (mut manifest, _, _) = fixture();
    let mut invalid = nested();
    invalid.folders[0].parent_folder_id = Some(fd(3));
    let bytes = serde_json::to_vec(&invalid).unwrap();
    manifest.libraries[0].library.source_snapshot_sha256 = sha256_hex(&bytes);
    manifest.libraries[0].library.source_snapshot_bytes = bytes.len() as u64;
    let manifest = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    let mut verifier = BackupVerifierV2::new(&manifest, &Limits::DEFAULT).unwrap();
    assert_eq!(
        verifier
            .add_snapshot(library_a_id(), &bytes[..])
            .unwrap_err()
            .code,
        C::InvalidSnapshot
    );
    assert_eq!(verifier.finish().unwrap_err().code, C::Aborted);
}

#[test]
fn exact_hash_canonicality_and_complete_blob_set_are_required() {
    let (manifest, a, b) = fixture();
    let bytes = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    let mut verifier = BackupVerifierV2::new(&bytes, &Limits::DEFAULT).unwrap();
    verifier.add_snapshot(library_a_id(), &a[..]).unwrap();
    verifier.add_snapshot(library_b_id(), &b[..]).unwrap();
    assert_eq!(verifier.finish().unwrap_err().code, C::MissingBlob);

    let mut verifier = BackupVerifierV2::new(&bytes, &Limits::DEFAULT).unwrap();
    let mut corrupt = a.clone();
    corrupt[0] = b'[';
    assert_eq!(
        verifier
            .add_snapshot(library_a_id(), &corrupt[..])
            .unwrap_err()
            .code,
        C::HashMismatch
    );

    let mut manifest = manifest;
    let pretty = serde_json::to_vec_pretty(&nested()).unwrap();
    manifest.libraries[0].library.source_snapshot_sha256 = sha256_hex(&pretty);
    manifest.libraries[0].library.source_snapshot_bytes = pretty.len() as u64;
    let bytes = manifest.to_canonical_bytes(&Limits::DEFAULT).unwrap();
    let mut verifier = BackupVerifierV2::new(&bytes, &Limits::DEFAULT).unwrap();
    assert_eq!(
        verifier
            .add_snapshot(library_a_id(), &pretty[..])
            .unwrap_err()
            .code,
        C::NonCanonical
    );
}

#[test]
fn versioned_manifest_enforces_existing_bounds_and_duplicate_rules() {
    let (mut manifest, a, _) = fixture();
    let limits = Limits {
        max_libraries: 1,
        ..Limits::DEFAULT
    };
    assert_eq!(
        manifest.validate(&limits).unwrap_err().code,
        C::LimitExceeded
    );
    manifest.libraries[1] = manifest.libraries[0].clone();
    assert_eq!(
        manifest.validate(&Limits::DEFAULT).unwrap_err().code,
        C::DuplicateEntry
    );
    let mut builder = portable_backup::ManifestBuilderV2::new();
    let source = SnapshotSource {
        through_server_seq: 71,
        canonical_bytes: &a,
    };
    builder.add_snapshot(source, &Limits::DEFAULT).unwrap();
    assert_eq!(
        builder
            .add_snapshot(source, &Limits::DEFAULT)
            .unwrap_err()
            .code,
        C::DuplicateEntry
    );
}
