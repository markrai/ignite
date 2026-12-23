use std::collections::BTreeMap;
use std::io::Read;

use serde::{Deserialize, Serialize};
use sync_engine::LibraryStateV2;
use sync_protocol::{
    from_json, sha256_hex, to_canonical_json, LibraryId, Sha256Hex, SnapshotNotebook,
    SyncSnapshotV1, SyncSnapshotV2, NESTED_SNAPSHOT_VERSION, SNAPSHOT_VERSION,
};

use crate::error::{fail, BackupError, BackupErrorCode as C, Result};
use crate::manifest::{
    validate_entries, Limits, ManifestBlob, ManifestLibrary, SnapshotSource, BACKUP_FORMAT,
};
use crate::verify::{inspect_pages, inspect_snapshot, Inspected, VerificationState};
use crate::RestoredSnapshot;

pub const VERSIONED_BACKUP_FORMAT_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestLibraryV2 {
    pub snapshot_version: u32,
    pub library: ManifestLibrary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupManifestV2 {
    pub format: String,
    pub format_version: u32,
    pub libraries: Vec<ManifestLibraryV2>,
    pub blobs: Vec<ManifestBlob>,
}

impl BackupManifestV2 {
    pub fn parse(bytes: &[u8], limits: &Limits) -> Result<Self> {
        if bytes.len() as u64 > limits.max_manifest_bytes {
            return fail(C::LimitExceeded, "versioned manifest exceeds byte limit");
        }
        #[derive(Deserialize)]
        struct Header {
            format: String,
            format_version: u32,
        }
        let header: Header =
            from_json(bytes).map_err(|e| BackupError::new(C::InvalidManifest, e))?;
        check_header(&header.format, header.format_version)?;
        let manifest: Self =
            from_json(bytes).map_err(|e| BackupError::new(C::InvalidManifest, e))?;
        manifest.validate(limits)?;
        if manifest.to_canonical_bytes(limits)? != bytes {
            return fail(C::NonCanonical, "manifest is not canonical versioned bytes");
        }
        Ok(manifest)
    }

    pub fn validate(&self, limits: &Limits) -> Result<()> {
        check_header(&self.format, self.format_version)?;
        if self.libraries.len() > limits.max_libraries {
            return fail(C::LimitExceeded, "too many libraries");
        }
        for entry in &self.libraries {
            check_snapshot_version(entry.snapshot_version)?;
        }
        let entries: Vec<_> = self.libraries.iter().map(|l| l.library.clone()).collect();
        validate_entries(&entries, &self.blobs, limits)
    }

    pub fn to_canonical_bytes(&self, limits: &Limits) -> Result<Vec<u8>> {
        self.validate(limits)?;
        let bytes = to_canonical_json(self).map_err(|e| BackupError::new(C::InvalidManifest, e))?;
        if bytes.len() as u64 > limits.max_manifest_bytes {
            return fail(C::LimitExceeded, "versioned manifest exceeds byte limit");
        }
        Ok(bytes)
    }

    pub fn for_snapshots(sources: &[SnapshotSource<'_>], limits: &Limits) -> Result<Self> {
        let mut builder = ManifestBuilderV2::new();
        for source in sources {
            builder.add_snapshot(*source, limits)?;
        }
        builder.finish(limits)
    }
}

fn check_header(format: &str, version: u32) -> Result<()> {
    if format != BACKUP_FORMAT {
        return fail(C::InvalidManifest, "invalid backup format");
    }
    if version != VERSIONED_BACKUP_FORMAT_VERSION {
        return fail(
            C::UnsupportedVersion,
            format!("backup format version {version}"),
        );
    }
    Ok(())
}

fn check_snapshot_version(version: u32) -> Result<()> {
    if !matches!(version, SNAPSHOT_VERSION | NESTED_SNAPSHOT_VERSION) {
        return fail(C::UnsupportedVersion, format!("snapshot version {version}"));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub enum VersionedSnapshot {
    V1(SyncSnapshotV1),
    V2(SyncSnapshotV2),
}

impl VersionedSnapshot {
    pub fn version(&self) -> u32 {
        match self {
            Self::V1(_) => SNAPSHOT_VERSION,
            Self::V2(_) => NESTED_SNAPSHOT_VERSION,
        }
    }

    pub fn library_id(&self) -> LibraryId {
        match self {
            Self::V1(s) => s.library_id,
            Self::V2(s) => s.library_id,
        }
    }

    pub fn notebooks(&self) -> &[SnapshotNotebook] {
        match self {
            Self::V1(s) => &s.notebooks,
            Self::V2(s) => &s.notebooks,
        }
    }

    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::V1(s) => s.to_canonical_bytes(),
            Self::V2(s) => s.to_canonical_bytes(),
        }
        .map_err(|e| BackupError::new(C::InvalidSnapshot, e))
    }
}

fn inspect_versioned(bytes: &[u8], declared: Option<u32>) -> Result<Inspected<VersionedSnapshot>> {
    #[derive(Deserialize)]
    struct Header {
        v: u32,
    }
    let header: Header = from_json(bytes).map_err(|e| BackupError::new(C::InvalidSnapshot, e))?;
    check_snapshot_version(header.v)?;
    if declared.is_some_and(|v| v != header.v) {
        return fail(
            C::UnsupportedVersion,
            "snapshot version differs from manifest",
        );
    }
    if header.v == SNAPSHOT_VERSION {
        let ins = inspect_snapshot(bytes)?;
        return Ok(Inspected {
            snapshot: VersionedSnapshot::V1(ins.snapshot),
            library_id: ins.library_id,
            notebooks: ins.notebooks,
            pages: ins.pages,
            blobs: ins.blobs,
        });
    }
    let snapshot =
        SyncSnapshotV2::parse(bytes).map_err(|e| BackupError::new(C::InvalidSnapshot, e))?;
    let canonical = snapshot
        .to_canonical_bytes()
        .map_err(|e| BackupError::new(C::InvalidSnapshot, e))?;
    if canonical != bytes {
        return fail(C::NonCanonical, "versioned snapshot is not canonical");
    }
    drop(canonical);
    let state =
        LibraryStateV2::genesis(snapshot).map_err(|e| BackupError::new(C::InvalidState, e))?;
    let snapshot = state
        .snapshot()
        .map_err(|e| BackupError::new(C::InvalidState, e))?;
    drop(state);
    let library_id = snapshot.library_id;
    let (pages, blobs) = inspect_pages(library_id, &snapshot.notebooks)?;
    Ok(Inspected {
        library_id,
        notebooks: snapshot.notebooks.len() as u64,
        pages,
        blobs,
        snapshot: VersionedSnapshot::V2(snapshot),
    })
}

#[derive(Clone, Debug, Default)]
pub struct ManifestBuilderV2 {
    libraries: Vec<ManifestLibraryV2>,
    blobs: BTreeMap<Sha256Hex, u64>,
}

impl ManifestBuilderV2 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_snapshot(
        &mut self,
        source: SnapshotSource<'_>,
        limits: &Limits,
    ) -> Result<&ManifestLibraryV2> {
        let len = source.canonical_bytes.len() as u64;
        if len > limits.max_snapshot_bytes || self.libraries.len() >= limits.max_libraries {
            return fail(C::LimitExceeded, "snapshot or library count exceeds limit");
        }
        let ins = inspect_versioned(source.canonical_bytes, None)?;
        if self
            .libraries
            .iter()
            .any(|l| l.library.source_library_id == ins.library_id)
        {
            return fail(C::DuplicateEntry, "library was added twice");
        }
        for (sha, len) in &ins.blobs {
            if self.blobs.get(sha).is_some_and(|old| old != len) {
                return fail(
                    C::BlobLengthMismatch,
                    format!("conflicting blob length {sha}"),
                );
            }
        }
        self.blobs.extend(ins.blobs);
        self.libraries.push(ManifestLibraryV2 {
            snapshot_version: ins.snapshot.version(),
            library: ManifestLibrary {
                source_library_id: ins.library_id,
                source_snapshot_sha256: sha256_hex(source.canonical_bytes),
                source_snapshot_bytes: len,
                source_through_server_seq: source.through_server_seq,
                notebook_count: ins.notebooks,
                page_count: ins.pages,
            },
        });
        Ok(self.libraries.last().expect("just pushed"))
    }

    pub fn finish(mut self, limits: &Limits) -> Result<BackupManifestV2> {
        self.libraries.sort_by_key(|l| l.library.source_library_id);
        let manifest = BackupManifestV2 {
            format: BACKUP_FORMAT.to_owned(),
            format_version: VERSIONED_BACKUP_FORMAT_VERSION,
            libraries: self.libraries,
            blobs: self
                .blobs
                .into_iter()
                .map(|(sha256, byte_len)| ManifestBlob { sha256, byte_len })
                .collect(),
        };
        manifest.validate(limits)?;
        Ok(manifest)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedSnapshotV2 {
    snapshot: VersionedSnapshot,
    source: ManifestLibraryV2,
}

impl VerifiedSnapshotV2 {
    pub fn snapshot(&self) -> &VersionedSnapshot {
        &self.snapshot
    }

    pub fn source(&self) -> &ManifestLibraryV2 {
        &self.source
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedBackupV2 {
    manifest: BackupManifestV2,
}

impl VerifiedBackupV2 {
    pub fn manifest(&self) -> &BackupManifestV2 {
        &self.manifest
    }
}

#[derive(Debug)]
pub struct BackupVerifierV2 {
    manifest: BackupManifestV2,
    versions: BTreeMap<LibraryId, u32>,
    state: VerificationState,
}

impl BackupVerifierV2 {
    pub fn new(manifest_bytes: &[u8], limits: &Limits) -> Result<Self> {
        let manifest = BackupManifestV2::parse(manifest_bytes, limits)?;
        let entries: Vec<_> = manifest
            .libraries
            .iter()
            .map(|l| l.library.clone())
            .collect();
        let versions = manifest
            .libraries
            .iter()
            .map(|l| (l.library.source_library_id, l.snapshot_version))
            .collect();
        let state = VerificationState::new(&entries, &manifest.blobs);
        Ok(Self {
            manifest,
            versions,
            state,
        })
    }

    pub fn manifest(&self) -> &BackupManifestV2 {
        &self.manifest
    }

    pub fn add_snapshot<R: Read>(
        &mut self,
        library_id: LibraryId,
        reader: R,
    ) -> Result<VerifiedSnapshotV2> {
        let version = self.versions.get(&library_id).copied();
        let (snapshot, library) = self.state.add_snapshot(library_id, reader, |bytes| {
            inspect_versioned(bytes, version)
        })?;
        Ok(VerifiedSnapshotV2 {
            source: ManifestLibraryV2 {
                snapshot_version: snapshot.version(),
                library,
            },
            snapshot,
        })
    }

    pub fn verify_blob<R: Read>(&mut self, sha: &Sha256Hex, reader: R) -> Result<()> {
        self.state.verify_blob(sha, reader)
    }

    pub fn finish(self) -> Result<VerifiedBackupV2> {
        self.state.finish()?;
        Ok(VerifiedBackupV2 {
            manifest: self.manifest,
        })
    }
}

pub fn rekey_versioned_library(
    source: &VerifiedSnapshotV2,
    library_id: LibraryId,
) -> Result<RestoredSnapshot> {
    let source_library_id = source.snapshot.library_id();
    if source_library_id == library_id {
        return fail(C::SameLibrary, "restored library requires a new identity");
    }
    let mut snapshot = source.snapshot.clone();
    match &mut snapshot {
        VersionedSnapshot::V1(s) => s.library_id = library_id,
        VersionedSnapshot::V2(s) => s.library_id = library_id,
    }
    let canonical_bytes = snapshot.to_canonical_bytes()?;
    drop(snapshot);
    inspect_versioned(&canonical_bytes, Some(source.source.snapshot_version))?;
    Ok(RestoredSnapshot {
        source_library_id,
        source_snapshot_sha256: source.source.library.source_snapshot_sha256.clone(),
        library_id,
        restored_snapshot_sha256: sha256_hex(&canonical_bytes),
        canonical_bytes,
    })
}
