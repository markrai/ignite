use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use control_protocol::ServerId;
use serde::{Deserialize, Serialize};
use sync_protocol::{
    sha256_hex, LibraryId, ReplicaStateV1, Sha256Hex, SyncSnapshotV2, REPLICA_STATE_FILE,
};

use super::{
    confirmed, inbound, is_within, read_confirmed_state, read_json, write_json, SyncStateV1,
    APPLY_FILE, CONFIRMED_LOG_FILE, GENESIS_FILE, HISTORY_FILE, INBOX_FILE, LOCK_FILE, OUTBOX_FILE,
    STATE_FILE, SYNC_STATE_VERSION,
};
use crate::folders::versioned::{migrate_offline, read_local, FoldersFileV2, LocalFolders};
use crate::folders::{FoldersFileV1, FOLDERS_DIR};
use crate::sync_local::{build_snapshot_read_only, build_snapshot_v2_read_only, read_identity, SYNC_DIR};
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

fn verify_baseline(
    root: &Path,
    dir: &Path,
    intent: &Intent,
) -> Result<SyncStateV1, String> {
    let epoch: SyncStateV1 = read_json(&dir.join(STATE_FILE))?;
    let head = &intent.head;
    let mut expected_epoch = intent.epoch.clone();
    expected_epoch.v = epoch.v;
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
        || epoch.server_id != head.server_id
        || epoch.server_base_url.as_deref() != Some(head.server_base_url.as_str())
        || !head.accept_nested_folders
    {
        return Err("migration requires the exact drained V1 epoch and verified flat head".into());
    }
    if crate::sync_adopt::adoption_pending(dir)
        || present(&dir.join(RECOVERY_INTENT_FILE))?
        || present(&root.join(SYNC_DIR).join(RECOVERY_MAINTENANCE_FILE))?
        || present(&dir.join(APPLY_FILE))?
        || inbound::read_marker(dir)?.is_some()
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
    let replica = ReplicaStateV1::parse(
        &fs::read(dir.join(REPLICA_STATE_FILE)).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let identity = read_identity(root)?.ok_or("migration requires library identity")?;
    if replica.replica_id != epoch.replica_id || identity.library_id != epoch.library_id {
        return Err("migration replica or library identity mismatch".into());
    }
    let genesis = fs::read(dir.join(GENESIS_FILE)).map_err(|e| e.to_string())?;
    if sha256_hex(&genesis) != epoch.genesis_sha256 {
        return Err("migration genesis hash mismatch".into());
    }
    let log = confirmed::scan_log(&dir.join(CONFIRMED_LOG_FILE), |_, _| Ok(()))?;
    if log.torn_tail {
        return Err("migration refuses torn confirmed log".into());
    }
    let (confirmed, through) = read_confirmed_state(dir, epoch.library_id)?;
    confirmed.validate().map_err(|e| e.to_string())?;
    if through != epoch.server_cursor
        || confirmed.snapshot.library_id != epoch.library_id
        || sha256_hex(&confirmed.snapshot.to_canonical_bytes().map_err(|e| e.to_string())?)
            != head.snapshot_sha256
    {
        return Err("migration confirmed state does not match verified head".into());
    }
    let expected = FoldersFileV2::from_v1(&intent.folders, epoch.library_id)?;
    match read_local(root, epoch.library_id)? {
        LocalFolders::V1(current)
            if epoch.v == SYNC_STATE_VERSION && current == intent.folders =>
        {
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

fn migrate_with_hook(
    root: &Path,
    dir: &Path,
    head: &VerifiedFlatHead,
    hook: &dyn Fn(&str) -> Result<(), String>,
) -> Result<SyncStateV1, String> {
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
        hook("after_intent")?;
        intent
    };
    let _hold = sync_verified::hold_authoring_for_maintenance(root)?;
    let mut epoch = verify_baseline(root, dir, &intent)?;
    if epoch.v == VERSIONED_EPOCH {
        return Ok(epoch);
    }
    sync_verified::permit_sync_mutations(|| {
        migrate_offline(root, epoch.library_id, &intent.folders)
    })?;
    durable_dir(&root.join(FOLDERS_DIR))?;
    durable_dir(root)?;
    hook("after_folders")?;
    verify_baseline(root, dir, &intent)?;
    epoch.v = VERSIONED_EPOCH;
    write_json(dir, STATE_FILE, &epoch)?;
    durable_dir(dir)?;
    hook("after_epoch")?;
    Ok(epoch)
}
