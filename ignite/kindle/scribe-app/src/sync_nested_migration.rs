use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use control_protocol::ServerId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sync_protocol::{
    snapshot_sha256, snapshot_v2_sha256, LibraryId, ReplicaStateV1, Sha256Hex, SyncSnapshotV2,
    REPLICA_STATE_FILE,
};

use super::{
    confirmed, is_within, read_confirmed_state, read_json, write_json, SyncStateV1, APPLY_FILE,
    CONFIRMED_LOG_FILE, GENESIS_FILE, HISTORY_FILE, INBOX_FILE, LOCK_FILE, OUTBOX_FILE, STATE_FILE,
    SYNC_STATE_VERSION,
};
use crate::folders::versioned::{migrate_offline, read_local, FoldersFileV2, LocalFolders};
use crate::folders::{FoldersFileV1, FOLDERS_DIR};
use crate::sync_local::{
    build_snapshot_read_only, build_snapshot_v2_read_only, read_identity, SYNC_DIR,
};
use crate::sync_verified::{self, RECOVERY_INTENT_FILE, RECOVERY_MAINTENANCE_FILE};

use super::versioned_journal::VERSIONED_EPOCH;

pub const MIGRATION_FILE: &str = "nested-migration-v1.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedFlatHead {
    pub library_id: LibraryId,
    pub server_base_url: String,
    pub server_id: Option<ServerId>,
    pub genesis_sha256: Sha256Hex,
    pub snapshot_sha256: Sha256Hex,
    pub through_server_seq: u64,
    pub accept_nested_folders: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    v: u32,
    epoch: SyncStateV1,
    head: VerifiedFlatHead,
    folders: FoldersFileV1,
}

fn marker(root: &Path) -> PathBuf {
    root.join(SYNC_DIR).join(MIGRATION_FILE)
}

fn present(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("inspect {}: {e}", path.display())),
    }
}

pub fn migration_present(root: &Path) -> Result<bool, String> {
    present(&marker(root))
}

pub fn refuse_legacy_runtime(root: &Path, dir: Option<&Path>) -> Result<(), String> {
    if migration_present(root)? {
        return Err(
            "nested folder migration requires versioned maintenance; ordinary runtime is not enabled"
                .into(),
        );
    }
    #[derive(Deserialize)]
    struct Header {
        v: u32,
    }
    fn version(path: &Path) -> Option<u32> {
        let file = File::open(path).ok()?;
        serde_json::from_reader::<_, Header>(std::io::BufReader::new(file))
            .ok()
            .map(|header| header.v)
    }
    if dir.is_some_and(|dir| version(&dir.join(STATE_FILE)).is_some_and(|v| v > 2)) {
        return Err("versioned sync epoch cannot open in the ordinary runtime".into());
    }
    let folder_path = root.join(FOLDERS_DIR).join(crate::folders::FOLDERS_FILE);
    if version(&folder_path).is_some_and(|v| v > 1) {
        return Err("versioned folder metadata cannot open in the ordinary runtime".into());
    }
    Ok(())
}

pub(crate) fn resume_drained_migration(root: &Path, dir: &Path) -> Result<SyncStateV1, String> {
    let intent: Intent = read_json(&marker(root))?;
    migrate_drained_epoch(root, dir, &intent.head)
}

fn migrated_epoch(intent: &Intent) -> SyncStateV1 {
    let mut expected = intent.epoch.clone();
    expected.v = VERSIONED_EPOCH;
    expected.server_id = intent.head.server_id;
    expected.server_base_url = Some(intent.head.server_base_url.clone());
    expected
}

pub(crate) fn migration_target_epoch(root: &Path) -> Result<SyncStateV1, String> {
    let intent: Intent = read_json(&marker(root))?;
    if intent.v != 1 || intent.epoch.v != SYNC_STATE_VERSION {
        return Err("invalid versioned migration intent".into());
    }
    Ok(migrated_epoch(&intent))
}

pub(crate) fn verify_epoch_binding(root: &Path, epoch: &SyncStateV1) -> Result<(), String> {
    if &migration_target_epoch(root)? != epoch {
        return Err("versioned epoch does not match migration intent".into());
    }
    Ok(())
}

pub(crate) fn initial_local_hash(
    root: &Path,
    dir: &Path,
    epoch: &SyncStateV1,
) -> Result<Sha256Hex, String> {
    verify_epoch_binding(root, epoch)?;
    let intent: Intent = read_json(&marker(root))?;
    let (state, through) = read_confirmed_state(dir, epoch.library_id)?;
    if through != intent.head.through_server_seq
        || state.snapshot.library_id != epoch.library_id
        || snapshot_sha256(&state.snapshot).map_err(|e| e.to_string())?
            != intent.head.snapshot_sha256
    {
        return Err("migrated baseline no longer matches the confirmed state".into());
    }
    let snapshot = SyncSnapshotV2::from_v1(state.snapshot).map_err(|e| e.to_string())?;
    snapshot_v2_sha256(&snapshot).map_err(|e| e.to_string())
}

pub(crate) fn genesis_digest(path: &Path) -> Result<Sha256Hex, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Sha256Hex::parse(&format!("{:x}", hash.finalize())).map_err(|e| e.to_string())
}

fn endpoint_matches(epoch: &SyncStateV1, head: &VerifiedFlatHead) -> bool {
    match (epoch.server_id, head.server_id) {
        (Some(old), Some(new)) => old == new,
        (None, None) => epoch.server_base_url.as_deref().is_some_and(|url| {
            !url.is_empty()
                && url.trim_end_matches('/') == head.server_base_url.trim_end_matches('/')
        }),
        _ => false,
    }
}

fn durable_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("sync directory {}: {e}", dir.display()))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn require_empty(dir: &Path, name: &str) -> Result<(), String> {
    let path = dir.join(name);
    let meta = fs::metadata(&path).map_err(|e| format!("inspect {}: {e}", path.display()))?;
    if !meta.is_file() || meta.len() != 0 {
        return Err(format!("migration requires drained {name}"));
    }
    Ok(())
}

fn verify_baseline(root: &Path, dir: &Path, intent: &Intent) -> Result<SyncStateV1, String> {
    let epoch: SyncStateV1 = read_json(&dir.join(STATE_FILE))?;
    let head = &intent.head;
    let expected_epoch = if epoch.v == VERSIONED_EPOCH {
        migrated_epoch(intent)
    } else {
        intent.epoch.clone()
    };
    if intent.v != 1
        || intent.epoch.v != SYNC_STATE_VERSION
        || !matches!(epoch.v, SYNC_STATE_VERSION | VERSIONED_EPOCH)
        || epoch != expected_epoch
        || !epoch.genesis_uploaded
        || epoch.next_client_seq == 0
        || epoch.acked_client_seq.checked_add(1) != Some(epoch.next_client_seq)
        || epoch.library_id != head.library_id
        || epoch.server_cursor != head.through_server_seq
        || epoch.genesis_sha256 != head.genesis_sha256
        || head.server_base_url.is_empty()
        || !(endpoint_matches(&intent.epoch, head)
            || (intent.epoch.server_id.is_none() && head.server_id.is_some()))
        || !head.accept_nested_folders
    {
        return Err("migration requires the exact drained V1 epoch and verified flat head".into());
    }
    if crate::sync_adopt::adoption_pending(dir)
        || present(&dir.join(RECOVERY_INTENT_FILE))?
        || present(&root.join(SYNC_DIR).join(RECOVERY_MAINTENANCE_FILE))?
        || present(&dir.join(APPLY_FILE))?
    {
        return Err("another sync maintenance transaction is pending".into());
    }
    for name in [OUTBOX_FILE, HISTORY_FILE, INBOX_FILE] {
        require_empty(dir, name)?;
        if present(&dir.join(format!("{name}.tmp")))? {
            return Err(format!("migration refuses unfinished {name} replacement"));
        }
    }
    if present(&dir.join(format!("{CONFIRMED_LOG_FILE}.tmp")))? {
        return Err("migration refuses unfinished confirmed log replacement".into());
    }
    let replica =
        ReplicaStateV1::parse(&fs::read(dir.join(REPLICA_STATE_FILE)).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let identity = read_identity(root)?.ok_or("migration requires library identity")?;
    if replica.replica_id != epoch.replica_id || identity.library_id != epoch.library_id {
        return Err("migration replica or library identity mismatch".into());
    }
    if genesis_digest(&dir.join(GENESIS_FILE))? != epoch.genesis_sha256 {
        return Err("migration genesis hash mismatch".into());
    }
    if !dir.join(CONFIRMED_LOG_FILE).is_file() {
        return Err("migration requires the confirmed log".into());
    }
    let log = confirmed::scan_log(&dir.join(CONFIRMED_LOG_FILE), |_, _| Ok(()))?;
    if log.torn_tail {
        return Err("migration refuses torn confirmed log".into());
    }
    let (confirmed, through) = read_confirmed_state(dir, epoch.library_id)?;
    confirmed.validate().map_err(|e| e.to_string())?;
    if through != epoch.server_cursor
        || confirmed.snapshot.library_id != epoch.library_id
        || snapshot_sha256(&confirmed.snapshot).map_err(|e| e.to_string())? != head.snapshot_sha256
    {
        return Err("migration confirmed state does not match verified head".into());
    }
    let expected = FoldersFileV2::from_v1(&intent.folders, epoch.library_id)?;
    match read_local(root, epoch.library_id)? {
        LocalFolders::V1(current) if epoch.v == SYNC_STATE_VERSION && current == intent.folders => {
            if build_snapshot_read_only(root, &identity)? != confirmed.snapshot {
                return Err("migration local snapshot diverges from confirmed state".into());
            }
        }
        LocalFolders::V2(current) if current == expected => {
            let upgraded =
                SyncSnapshotV2::from_v1(confirmed.snapshot).map_err(|e| e.to_string())?;
            if build_snapshot_v2_read_only(root, &identity)? != upgraded {
                return Err("migration versioned snapshot diverges from confirmed state".into());
            }
        }
        _ => return Err("migration local folder metadata changed".into()),
    }
    Ok(epoch)
}

pub fn migrate_drained_epoch(
    root: &Path,
    dir: &Path,
    head: &VerifiedFlatHead,
) -> Result<SyncStateV1, String> {
    migrate_with_hook(root, dir, head, &|_| Ok(()))
}

fn migration_lock(root: &Path, dir: &Path) -> Result<File, String> {
    if !root.is_dir() || !dir.is_dir() || is_within(dir, root) || is_within(root, dir) {
        return Err("migration requires separate existing library and sync directories".into());
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))
        .map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|e| e.to_string())?;
    Ok(lock)
}

pub(crate) fn migrate_authenticated(
    root: &Path,
    dir: &Path,
    verify: impl FnOnce(&SyncStateV1) -> Result<VerifiedFlatHead, String>,
) -> Result<SyncStateV1, String> {
    let _lock = migration_lock(root, dir)?;
    if migration_present(root)? {
        return Err("resume existing migration before starting verification".into());
    }
    let epoch: SyncStateV1 = read_json(&dir.join(STATE_FILE))?;
    if epoch.v != SYNC_STATE_VERSION {
        return Err("migration requires a V1 sync epoch".into());
    }
    let head = verify(&epoch)?;
    migrate_locked(root, dir, &head, true, &|_| Ok(()))
}

fn migrate_with_hook(
    root: &Path,
    dir: &Path,
    head: &VerifiedFlatHead,
    hook: &dyn Fn(&str) -> Result<(), String>,
) -> Result<SyncStateV1, String> {
    let _lock = migration_lock(root, dir)?;
    migrate_locked(root, dir, head, false, hook)
}

fn migrate_locked(
    root: &Path,
    dir: &Path,
    head: &VerifiedFlatHead,
    verified_binding: bool,
    hook: &dyn Fn(&str) -> Result<(), String>,
) -> Result<SyncStateV1, String> {
    let intent = if migration_present(root)? {
        let intent: Intent = read_json(&marker(root))?;
        if &intent.head != head {
            return Err("migration retry must use the original verified head".into());
        }
        intent
    } else {
        let epoch: SyncStateV1 = read_json(&dir.join(STATE_FILE))?;
        if epoch.v != SYNC_STATE_VERSION {
            return Err("migration requires a V1 sync epoch".into());
        }
        if !endpoint_matches(&epoch, head)
            && !(verified_binding && epoch.server_id.is_none() && head.server_id.is_some())
        {
            return Err("migration endpoint binding has not been verified".into());
        }
        let LocalFolders::V1(folders) = read_local(root, epoch.library_id)? else {
            return Err("migration refuses independently converted folder metadata".into());
        };
        let intent = Intent {
            v: 1,
            epoch,
            head: head.clone(),
            folders,
        };
        verify_baseline(root, dir, &intent)?;
        write_json(&root.join(SYNC_DIR), MIGRATION_FILE, &intent)?;
        durable_dir(&root.join(SYNC_DIR))?;
        durable_dir(root)?;
        hook("after_intent")?;
        intent
    };
    durable_dir(&root.join(SYNC_DIR))?;
    durable_dir(root)?;
    let hold = sync_verified::hold_authoring_for_maintenance(root)?;
    let epoch = verify_baseline(root, dir, &intent)?;
    drop(hold);
    if epoch.v == VERSIONED_EPOCH {
        durable_dir(&root.join(FOLDERS_DIR))?;
        durable_dir(dir)?;
        return Ok(epoch);
    }
    sync_verified::permit_sync_mutations(|| {
        migrate_offline(root, epoch.library_id, &intent.folders)
    })?;
    durable_dir(&root.join(FOLDERS_DIR))?;
    durable_dir(root)?;
    hook("after_folders")?;
    verify_baseline(root, dir, &intent)?;
    let epoch = migrated_epoch(&intent);
    write_json(dir, STATE_FILE, &epoch)?;
    durable_dir(dir)?;
    hook("after_epoch")?;
    Ok(epoch)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sync_engine::LibraryState;
    use sync_protocol::sha256_hex;

    use super::*;
    use crate::folders::{read_folders, FolderStore};
    use crate::sync_outbound::{
        initial_base_store, tests::env, versioned_journal::VersionedJournal, write_atomic,
        OutboundSync,
    };

    struct Fixture {
        root: PathBuf,
        dir: PathBuf,
        epoch: SyncStateV1,
        head: VerifiedFlatHead,
    }

    impl Fixture {
        fn new() -> Self {
            let e = env("nested-migration");
            fs::create_dir_all(&e.sync).unwrap();
            let mut folders = FolderStore::open(&e.lib);
            let live = vec!["notebook-1".to_owned()];
            let parent = folders.create("Parent", &live).unwrap();
            folders
                .set_folder("notebook-1", Some(&parent), &live)
                .unwrap();
            let identity = crate::sync_local::ensure_sync_identity(&e.lib)
                .unwrap()
                .identity;
            let replica = crate::sync_local::ensure_replica_state(&e.sync, Some(&e.lib)).unwrap();
            let snapshot = crate::sync_local::build_snapshot(&e.lib, &identity).unwrap();
            let raw = snapshot.to_canonical_bytes().unwrap();
            let hash = sha256_hex(&raw);
            let epoch = SyncStateV1 {
                v: SYNC_STATE_VERSION,
                library_id: identity.library_id,
                replica_id: replica.replica_id,
                genesis_sha256: hash.clone(),
                genesis_uploaded: true,
                acked_client_seq: 0,
                next_client_seq: 1,
                server_base_url: Some("http://127.0.0.1:1".into()),
                server_cursor: 0,
                server_id: None,
            };
            let head = VerifiedFlatHead {
                library_id: epoch.library_id,
                server_base_url: epoch.server_base_url.clone().unwrap(),
                server_id: epoch.server_id,
                genesis_sha256: hash.clone(),
                snapshot_sha256: hash,
                through_server_seq: 0,
                accept_nested_folders: true,
            };
            write_atomic(&e.sync, GENESIS_FILE, &raw).unwrap();
            let state = LibraryState::genesis(snapshot).unwrap();
            drop(initial_base_store(&e.sync, state, 0).unwrap());
            for name in [OUTBOX_FILE, HISTORY_FILE, INBOX_FILE] {
                write_atomic(&e.sync, name, b"").unwrap();
            }
            write_json(&e.sync, STATE_FILE, &epoch).unwrap();
            Self {
                root: e.lib,
                dir: e.sync,
                epoch,
                head,
            }
        }

        fn migrate(&self) -> Result<SyncStateV1, String> {
            migrate_drained_epoch(&self.root, &self.dir, &self.head)
        }

        fn assert_finished(&self) {
            let mut expected = self.epoch.clone();
            expected.v = VERSIONED_EPOCH;
            assert_eq!(
                read_json::<SyncStateV1>(&self.dir.join(STATE_FILE)).unwrap(),
                expected
            );
            assert!(matches!(
                read_local(&self.root, self.epoch.library_id).unwrap(),
                LocalFolders::V2(_)
            ));
            assert!(read_folders(&self.root).is_err());
            assert!(migration_present(&self.root).unwrap());
            assert!(sync_verified::note_library_mutation(&self.root).is_err());
            let journal = VersionedJournal::open(&self.dir).unwrap();
            assert_eq!(journal.next_client_seq(), Some(self.epoch.next_client_seq));
            assert!(journal.pending().is_empty());
            assert!(journal.accepted().is_empty());
            drop(journal);
            assert_eq!(self.migrate().unwrap(), expected);
            let legacy = OutboundSync::open(&self.root, &self.dir);
            match legacy {
                Ok(sync) => {
                    sync.shutdown(Duration::from_millis(100));
                    panic!("V1 runtime opened a migrated epoch");
                }
                Err(e) => assert!(e.contains("nested folder migration")),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            sync_verified::clear_registry_for(&self.root);
            let _ = fs::remove_dir_all(self.root.parent().unwrap());
        }
    }

    #[test]
    fn legacy_startup_fences_each_independent_versioned_indicator() {
        let f = Fixture::new();
        assert!(refuse_legacy_runtime(&f.root, Some(&f.dir)).is_ok());
        assert!(refuse_legacy_runtime(&f.root, None).is_ok());
        f.migrate().unwrap();
        assert!(refuse_legacy_runtime(&f.root, Some(&f.dir)).is_err());
        assert!(refuse_legacy_runtime(&f.root, None).is_err());
        fs::remove_file(marker(&f.root)).unwrap();
        assert!(refuse_legacy_runtime(&f.root, None).is_err());
        fs::remove_file(f.root.join(FOLDERS_DIR).join(crate::folders::FOLDERS_FILE)).unwrap();
        assert!(refuse_legacy_runtime(&f.root, Some(&f.dir)).is_err());
        assert!(refuse_legacy_runtime(&f.root, None).is_ok());
    }

    #[test]
    fn migration_preserves_confirmed_checkpoint_and_genesis() {
        let f = Fixture::new();
        let old = read_folders(&f.root).unwrap();
        let (before, through) = read_confirmed_state(&f.dir, f.epoch.library_id).unwrap();
        let genesis = fs::read(f.dir.join(GENESIS_FILE)).unwrap();
        f.migrate().unwrap();
        f.assert_finished();
        assert_eq!(fs::read(f.dir.join(GENESIS_FILE)).unwrap(), genesis);
        let (after, cursor) = read_confirmed_state(&f.dir, f.epoch.library_id).unwrap();
        assert_eq!(after, before);
        assert_eq!(cursor, through);
        let LocalFolders::V2(folders) = read_local(&f.root, f.epoch.library_id).unwrap() else {
            panic!("expected V2 folders");
        };
        assert_eq!(folders.into_flat(f.epoch.library_id).unwrap(), old);
    }

    #[test]
    fn every_durable_boundary_resumes_without_reauthoring() {
        for point in ["after_intent", "after_folders", "after_epoch"] {
            let f = Fixture::new();
            let hook = |at: &str| {
                if at == point {
                    Err("interrupted".into())
                } else {
                    Ok(())
                }
            };
            assert!(migrate_with_hook(&f.root, &f.dir, &f.head, &hook).is_err());
            assert!(migration_present(&f.root).unwrap());
            assert!(sync_verified::note_library_mutation(&f.root).is_err());
            let epoch: SyncStateV1 = read_json(&f.dir.join(STATE_FILE)).unwrap();
            if point != "after_epoch" {
                assert_eq!(epoch, f.epoch);
                assert!(VersionedJournal::open(&f.dir).is_err());
            }
            f.migrate().unwrap();
            f.assert_finished();
        }
    }

    #[test]
    fn dirty_replica_and_wrong_head_refuse_before_intent() {
        let f = Fixture::new();
        let mut wrong = f.head.clone();
        wrong.through_server_seq += 1;
        assert!(migrate_drained_epoch(&f.root, &f.dir, &wrong).is_err());
        wrong = f.head.clone();
        wrong.accept_nested_folders = false;
        assert!(migrate_drained_epoch(&f.root, &f.dir, &wrong).is_err());
        for name in [OUTBOX_FILE, HISTORY_FILE, INBOX_FILE] {
            write_atomic(&f.dir, name, b"unconsumed").unwrap();
            assert!(f.migrate().is_err());
            assert_eq!(fs::read(f.dir.join(name)).unwrap(), b"unconsumed");
            write_atomic(&f.dir, name, b"").unwrap();
        }
        assert!(!migration_present(&f.root).unwrap());
        assert!(read_folders(&f.root).is_ok());
        assert_eq!(
            read_json::<SyncStateV1>(&f.dir.join(STATE_FILE)).unwrap(),
            f.epoch
        );
    }

    #[test]
    fn adopted_epoch_with_no_url_and_address_change_preserve_identity() {
        for old_url in [None, Some("http://127.0.0.1:1".to_owned())] {
            let mut f = Fixture::new();
            let server = ServerId::from_parts(1, &[1; 10]);
            f.epoch.server_id = Some(server);
            f.epoch.server_base_url = old_url;
            write_json(&f.dir, STATE_FILE, &f.epoch).unwrap();
            f.head.server_id = Some(server);
            f.head.server_base_url = "http://127.0.0.1:2".into();
            let mut wrong = f.head.clone();
            wrong.server_id = Some(ServerId::from_parts(1, &[2; 10]));
            assert!(migrate_drained_epoch(&f.root, &f.dir, &wrong).is_err());
            wrong.server_id = None;
            assert!(migrate_drained_epoch(&f.root, &f.dir, &wrong).is_err());
            assert!(!migration_present(&f.root).unwrap());
            let migrated = f.migrate().unwrap();
            assert_eq!(migrated.server_id, Some(server));
            assert_eq!(
                migrated.server_base_url.as_deref(),
                Some("http://127.0.0.1:2")
            );
            assert_eq!(migrated.replica_id, f.epoch.replica_id);
            assert_eq!(migrated.library_id, f.epoch.library_id);
            assert_eq!(migrated.genesis_sha256, f.epoch.genesis_sha256);
            verify_epoch_binding(&f.root, &migrated).unwrap();
            assert_eq!(f.migrate().unwrap(), migrated);
            let journal = VersionedJournal::open(&f.dir).unwrap();
            assert_eq!(journal.next_client_seq(), Some(1));
        }
    }

    #[test]
    fn new_server_binding_requires_verified_admission_and_survives_each_boundary() {
        for point in ["after_intent", "after_folders", "after_epoch"] {
            let f = Fixture::new();
            let mut head = f.head.clone();
            head.server_id = Some(ServerId::from_parts(1, &[3; 10]));
            head.server_base_url = "http://127.0.0.1:2".into();
            assert!(migrate_drained_epoch(&f.root, &f.dir, &head).is_err());
            assert!(!migration_present(&f.root).unwrap());
            let lock = migration_lock(&f.root, &f.dir).unwrap();
            let hook = |at: &str| {
                if at == point {
                    Err("interrupted".into())
                } else {
                    Ok(())
                }
            };
            assert!(migrate_locked(&f.root, &f.dir, &head, true, &hook).is_err());
            drop(lock);
            let intended = migration_target_epoch(&f.root).unwrap();
            assert_eq!(intended.server_id, head.server_id);
            assert_eq!(intended.replica_id, f.epoch.replica_id);
            if point != "after_epoch" {
                assert_eq!(
                    read_json::<SyncStateV1>(&f.dir.join(STATE_FILE)).unwrap(),
                    f.epoch
                );
            }
            let actual = resume_drained_migration(&f.root, &f.dir).unwrap();
            assert_eq!(actual, intended);
            verify_epoch_binding(&f.root, &actual).unwrap();
            assert_eq!(actual.acked_client_seq, f.epoch.acked_client_seq);
            assert_eq!(actual.next_client_seq, f.epoch.next_client_seq);
        }
    }

    #[test]
    fn local_divergence_and_changed_retry_are_refused() {
        let f = Fixture::new();
        let mut folders = FolderStore::open(&f.root);
        folders.create("Unjournaled", &[]).unwrap();
        assert!(f.migrate().is_err());
        assert!(!migration_present(&f.root).unwrap());

        let f = Fixture::new();
        assert!(
            migrate_with_hook(&f.root, &f.dir, &f.head, &|_| Err("interrupted".into())).is_err()
        );
        let mut changed = f.head.clone();
        changed.through_server_seq += 1;
        assert!(migrate_drained_epoch(&f.root, &f.dir, &changed).is_err());
        assert!(migration_present(&f.root).unwrap());
        f.migrate().unwrap();
        f.assert_finished();
    }
}
