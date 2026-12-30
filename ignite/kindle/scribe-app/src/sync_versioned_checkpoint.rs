use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use notebook_core::Stroke;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use sync_engine::{
    AuthoringHead, ConfirmedHead, ConfirmedReplay, HistoryV1, LibraryState, LibraryStateV2,
    PendingProjection, ProjectionState, ResumableCheckpoint,
};
use sync_protocol::{
    sha256_hex, BackgroundRef, LibraryId, LineageReplacement, NotebookId, OperationId, PageId,
    ReplicaId, ReplicaStateV1, Sha256Hex, SnapshotPage, StrokeId, StrokeStyle, SyncEnvelopeV1,
    SyncEnvelopeV2, SyncOperationV1, SyncOperationV2, SyncPoint, SyncSnapshotV1, SyncSnapshotV2,
    SyncStroke, REPLICA_STATE_FILE,
};

use super::versioned_journal::{VersionedJournal, VersionedOp};
use super::{
    is_within, read_json, redact, write_atomic, write_json, SyncConfigV1, SyncStateV1, BLOB_DIR,
    GENESIS_FILE, HTTP_CONNECT_TIMEOUT, HTTP_IO_TIMEOUT, HTTP_REQUEST_DEADLINE, MAX_BATCH_BYTES,
    MAX_BATCH_OPS, OUTBOX_FILE,
};

use crate::pressure_curve::{STYLE_LEGACY_FIXED_V1, STYLE_PRESSURE_WIDTH_V1};
use crate::store::{
    load_existing_page, prepare_replace_strokes, stroke_record_line, FsPageStore, LoadedPage,
    PageStore, PersistTiming, PersistedReplacementV2, VisibleModel,
};
use crate::sync_materialize::{
    no_hook, profile_for, DeviceGeometry, Hook, LocalMaterializer, MaterializeReport,
};

pub const CHECKPOINT_FILE: &str = "confirmed-versioned-v1.json";
const MAX_REPLAY_BYTES: usize = 32 * 1024 * 1024;
const MAX_LEGACY_BINDING_OPERATIONS: u64 = 50_000;
const PAGE_SIZE: u64 = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    library_id: LibraryId,
    genesis_sha256: Sha256Hex,
    head_server_seq: u64,
    snapshot_sha256: Sha256Hex,
    protocol_version: u32,
    snapshot_version: u32,
    nested_folders_active: bool,
    accept_nested_folders: bool,
    accept_set_page_background: bool,
    accept_replace_stroke_lineages: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Genesis<'a> {
    library_id: LibraryId,
    genesis_sha256: Sha256Hex,
    #[serde(borrow)]
    snapshot: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry<'a> {
    server_seq: u64,
    #[serde(borrow)]
    envelope: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tail<'a> {
    library_id: LibraryId,
    head_server_seq: u64,
    #[serde(borrow)]
    operations: Vec<Entry<'a>>,
    next_after: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    client_seq: u64,
    server_seq: u64,
    operation_id: OperationId,
    envelope: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DurableCheckpoint {
    v: u32,
    library_id: LibraryId,
    replica_id: ReplicaId,
    genesis_sha256: Sha256Hex,
    through: u64,
    snapshot_version: u32,
    snapshot_sha256: Sha256Hex,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation_sha256: Option<Sha256Hex>,
    receipts: Vec<Receipt>,
}

struct Verified {
    checkpoint: ResumableCheckpoint,
    receipts: Vec<Receipt>,
    accept_nested_folders: bool,
    accept_set_page_background: bool,
    accept_replace_stroke_lineages: bool,
}

const AUTHORING_FILE: &str = "versioned-authoring-v1.json";
const GENERATION_DIR: &str = "versioned-replay-chunks";
const GENERATION_LIMIT: usize = 16 * 1024 * 1024;
const BOOTSTRAP_DIR: &str = "versioned-replay-staging";
const BOOTSTRAP_FILE: &str = "progress.json";
const BOOTSTRAP_INTERVAL: u64 = 4096;
const BOOTSTRAP_BYTES: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapProgress {
    v: u32,
    epoch: SyncStateV1,
    target: ConfirmedHead,
    through: u64,
    generation_sha256: Sha256Hex,
    #[serde(default, skip_serializing)]
    remaining: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_checkpoint_sha256: Option<Sha256Hex>,
    legacy_client: u64,
    receipts: Vec<Receipt>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedAuthoring {
    v: u32,
    checkpoint_sha256: Sha256Hex,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation_sha256: Option<Sha256Hex>,
    accept_nested_folders: bool,
    accept_set_page_background: bool,
    accept_replace_stroke_lineages: bool,
}

pub struct VersionedCatchUp {
    pub through: u64,
    pub accept_nested_folders: bool,
    pub projection: PendingProjection,
}

fn validate_head_identity(epoch: &SyncStateV1, head: &Head) -> Result<(), String> {
    if head.protocol_version != 2
        || head.library_id != epoch.library_id
        || head.genesis_sha256 != epoch.genesis_sha256
        || head.head_server_seq < epoch.server_cursor
        || !matches!(head.snapshot_version, 1 | 2)
        || head.nested_folders_active != (head.snapshot_version == 2)
    {
        return Err("negotiated head does not match versioned epoch".into());
    }
    Ok(())
}

fn read_generation_chunk(dir: &Path, hash: &Sha256Hex, limit: usize) -> Result<Vec<u8>, String> {
    let path = dir.join(GENERATION_DIR).join(hash.as_str());
    if !fs::symlink_metadata(&path)
        .map_err(|e| e.to_string())?
        .is_file()
    {
        return Err("invalid replay generation chunk file".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit || sha256_hex(&bytes) != *hash {
        return Err("replay generation chunk digest or size mismatch".into());
    }
    Ok(bytes)
}

fn write_generation_chunk(dir: &Path, hash: &Sha256Hex, bytes: &[u8]) -> Result<(), String> {
    let chunks = dir.join(GENERATION_DIR);
    match fs::symlink_metadata(chunks.join(hash.as_str())) {
        Ok(_) => {
            if read_generation_chunk(dir, hash, GENERATION_LIMIT)? != bytes {
                return Err("existing replay generation chunk differs".into());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_atomic(&chunks, hash.as_str(), bytes)?;
        }
        Err(e) => return Err(e.to_string()),
    }
    Ok(())
}

fn prune_generation_chunks(dir: &Path, retained: &BTreeSet<Sha256Hex>) -> Result<(), String> {
    let chunks = dir.join(GENERATION_DIR);
    for entry in fs::read_dir(&chunks).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(hash) = Sha256Hex::parse(name) else {
            continue;
        };
        if !retained.contains(&hash) && entry.file_type().map_err(|e| e.to_string())?.is_file() {
            fs::remove_file(entry.path()).map_err(|e| e.to_string())?;
        }
    }
    sync_directory(&chunks)
}

fn validate_checkpoint_record(
    epoch: &SyncStateV1,
    record: &DurableCheckpoint,
) -> Result<(), String> {
    let format_ok = match record.v {
        1 => {
            record.snapshot.is_some()
                && record.history.is_some()
                && record.generation_sha256.is_none()
        }
        2 => {
            record.snapshot.is_none()
                && record.history.is_none()
                && record.generation_sha256.is_some()
        }
        _ => false,
    };
    if !format_ok
        || record.library_id != epoch.library_id
        || record.replica_id != epoch.replica_id
        || record.genesis_sha256 != epoch.genesis_sha256
        || record.through < epoch.server_cursor
        || !matches!(record.snapshot_version, 1 | 2)
    {
        return Err("versioned checkpoint identity or format mismatch".into());
    }
    Ok(())
}

fn restore_bound_generation(
    dir: &Path,
    epoch: &SyncStateV1,
    record: &DurableCheckpoint,
    hash: &Sha256Hex,
) -> Result<ResumableCheckpoint, String> {
    validate_checkpoint_record(epoch, record)?;
    let manifest = read_generation_chunk(dir, hash, GENERATION_LIMIT)?;
    let checkpoint = ResumableCheckpoint::restore_generation(&manifest, hash, |hash, limit| {
        read_generation_chunk(dir, hash, limit)
    })
    .map_err(|e| e.to_string())?;
    let head = checkpoint.verified().head();
    if head.library_id != record.library_id
        || head.genesis_sha256 != record.genesis_sha256
        || head.through_server_seq != record.through
        || head.snapshot_version != record.snapshot_version
        || head.snapshot_sha256 != record.snapshot_sha256
        || checkpoint
            .replica_sequences()
            .get(&epoch.replica_id)
            .copied()
            .unwrap_or(0)
            != epoch
                .acked_client_seq
                .checked_add(record.receipts.len() as u64)
                .ok_or("replay receipt count overflow")?
    {
        return Err("replay generation does not match published checkpoint metadata".into());
    }
    Ok(checkpoint)
}

fn restore_replay_cache(
    dir: &Path,
    epoch: &SyncStateV1,
) -> Result<Option<(ResumableCheckpoint, Vec<Receipt>)>, String> {
    let raw = match fs::read(dir.join(CHECKPOINT_FILE)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match fs::symlink_metadata(dir.join(AUTHORING_FILE)) {
                Ok(_) => Err("published replay checkpoint is missing".into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.to_string()),
            };
        }
        Err(e) => return Err(e.to_string()),
    };
    let record: DurableCheckpoint = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    validate_checkpoint_record(epoch, &record)?;
    let cached: Option<CachedAuthoring> = match fs::symlink_metadata(dir.join(AUTHORING_FILE)) {
        Ok(_) => Some(read_json(&dir.join(AUTHORING_FILE))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    if let Some(cached) = &cached {
        if !capabilities_bound(cached, &record, &raw) {
            return Err("replay generation is not bound to the published checkpoint".into());
        }
    }
    drop(raw);
    let hash = record.generation_sha256.as_ref().or_else(|| {
        cached
            .as_ref()
            .and_then(|value| value.generation_sha256.as_ref())
    });
    let Some(hash) = hash else {
        return Ok(None);
    };
    let checkpoint = restore_bound_generation(dir, epoch, &record, hash)?;
    Ok(Some((checkpoint, record.receipts)))
}

fn clear_bootstrap(dir: &Path) -> Result<(), String> {
    let stage = dir.join(BOOTSTRAP_DIR);
    match fs::symlink_metadata(&stage) {
        Ok(metadata) if metadata.is_dir() => {
            fs::remove_dir_all(&stage).map_err(|e| e.to_string())?;
            sync_directory(dir)
        }
        Ok(_) => Err("invalid bootstrap staging directory".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn restore_bootstrap(
    dir: &Path,
    epoch: &SyncStateV1,
    target: &ConfirmedHead,
    base_checkpoint_sha256: &Option<Sha256Hex>,
) -> Result<Option<(ConfirmedReplay, BootstrapProgress)>, String> {
    let stage = dir.join(BOOTSTRAP_DIR);
    match fs::symlink_metadata(&stage) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err("invalid bootstrap staging directory".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let restore = || -> Result<(ConfirmedReplay, BootstrapProgress), String> {
        let record: BootstrapProgress = read_json(&stage.join(BOOTSTRAP_FILE))?;
        if record.v != 1
            || &record.epoch != epoch
            || &record.base_checkpoint_sha256 != base_checkpoint_sha256
            || record.through == 0
            || record.through >= record.target.through_server_seq
            || record
                .remaining
                .is_some_and(|value| value > MAX_REPLAY_BYTES)
            || record.legacy_client > epoch.acked_client_seq
        {
            return Err("bootstrap staging binding changed".into());
        }
        let hash = &record.generation_sha256;
        let manifest = read_generation_chunk(&stage, hash, GENERATION_LIMIT)?;
        let replay = ConfirmedReplay::restore_staging_generation(
            &manifest,
            hash,
            &record.target,
            |h, limit| read_generation_chunk(&stage, h, limit),
        )
        .map_err(|e| e.to_string())?
        .retarget_staging(target.clone())
        .map_err(|e| e.to_string())?;
        if replay.through() != record.through {
            return Err("bootstrap staging cursor mismatch".into());
        }
        Ok((replay, record))
    };
    match restore() {
        Ok(progress) => Ok(Some(progress)),
        Err(_) => {
            clear_bootstrap(dir)?;
            eprintln!("Discarded unusable provisional replay progress; restarting verification");
            Ok(None)
        }
    }
}

fn save_bootstrap(
    dir: &Path,
    replay: &ConfirmedReplay,
    mut record: BootstrapProgress,
) -> Result<(), String> {
    let stage = dir.join(BOOTSTRAP_DIR);
    match fs::symlink_metadata(&stage) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err("invalid bootstrap staging directory".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&stage).map_err(|e| e.to_string())?;
        }
        Err(e) => return Err(e.to_string()),
    }
    let mut retained = BTreeSet::new();
    let manifest = replay
        .write_staging_generation(|hash, bytes| {
            write_generation_chunk(&stage, hash, bytes)?;
            retained.insert(hash.clone());
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    let hash = sha256_hex(&manifest);
    write_generation_chunk(&stage, &hash, &manifest)?;
    retained.insert(hash.clone());
    record.generation_sha256 = hash;
    sync_directory(&stage.join(GENERATION_DIR))?;
    sync_directory(&stage)?;
    sync_directory(dir)?;
    write_json(&stage, BOOTSTRAP_FILE, &record)?;
    sync_directory(&stage)?;
    prune_generation_chunks(&stage, &retained)
}

#[cfg(test)]
fn fetch(
    epoch: &SyncStateV1,
    get: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
) -> Result<Verified, String> {
    fetch_with_cache(epoch, None, get)
}

fn fetch_with_cache(
    epoch: &SyncStateV1,
    dir: Option<&Path>,
    get: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
) -> Result<Verified, String> {
    fetch_with_bootstrap(epoch, dir, BOOTSTRAP_INTERVAL, get)
}

fn fetch_with_bootstrap(
    epoch: &SyncStateV1,
    dir: Option<&Path>,
    stage_interval: u64,
    mut get: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
) -> Result<Verified, String> {
    let root = format!("/v1/libraries/{}", epoch.library_id);
    let mut read = |path: &str, limit: usize| {
        let bytes = get(path, limit)?;
        if bytes.len() > limit {
            return Err("versioned response byte limit exceeded".into());
        }
        Ok::<_, String>(bytes)
    };
    let raw = read(&format!("{root}?protocol=2"), 64 * 1024)?;
    let head: Head = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    drop(raw);
    validate_head_identity(epoch, &head)?;
    let target = ConfirmedHead {
        library_id: head.library_id,
        genesis_sha256: head.genesis_sha256,
        through_server_seq: head.head_server_seq,
        snapshot_version: head.snapshot_version,
        snapshot_sha256: head.snapshot_sha256,
    };
    let mut cached = match dir {
        Some(dir) => restore_replay_cache(dir, epoch)?,
        None => None,
    };
    let base_checkpoint_sha256 = match dir {
        Some(dir) => {
            let path = dir.join(CHECKPOINT_FILE);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    Some(super::nested_migration::genesis_digest(&path)?)
                }
                Ok(_) => return Err("invalid replay checkpoint file".into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.to_string()),
            }
        }
        None => None,
    };
    let staged = match dir {
        Some(dir) => match fs::symlink_metadata(dir.join(BOOTSTRAP_DIR)) {
            Ok(_) => {
                drop(cached.take());
                let staged = restore_bootstrap(dir, epoch, &target, &base_checkpoint_sha256)?;
                if staged.is_none() {
                    cached = restore_replay_cache(dir, epoch)?;
                }
                staged
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        },
        None => None,
    };
    let (mut replay, mut receipts, mut legacy_client) = match (cached, staged) {
        (_, Some((replay, record))) => (replay, record.receipts, record.legacy_client),
        (Some((checkpoint, receipts)), None) => (
            ConfirmedReplay::resume(checkpoint, target.clone()).map_err(|e| e.to_string())?,
            receipts,
            epoch.acked_client_seq,
        ),
        (None, None) => {
            let local = dir.map(|dir| dir.join(GENESIS_FILE));
            let replay = match local.as_deref().map(fs::symlink_metadata) {
                Some(Ok(metadata)) => {
                    if !metadata.is_file() || metadata.len() > MAX_REPLAY_BYTES as u64 {
                        return Err("local genesis exceeds replay budget or is not a file".into());
                    }
                    let mut bytes = Vec::new();
                    fs::File::open(local.as_ref().unwrap())
                        .map_err(|e| e.to_string())?
                        .take(MAX_REPLAY_BYTES as u64 + 1)
                        .read_to_end(&mut bytes)
                        .map_err(|e| e.to_string())?;
                    if bytes.len() > MAX_REPLAY_BYTES {
                        return Err("local genesis exceeds replay budget".into());
                    }
                    ConfirmedReplay::new(target.clone(), &bytes).map_err(|e| e.to_string())?
                }
                Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e.to_string());
                }
                _ => {
                    let raw = read(&format!("{root}/genesis?protocol=2"), MAX_REPLAY_BYTES)?;
                    let genesis: Genesis<'_> =
                        serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                    if genesis.library_id != epoch.library_id
                        || genesis.genesis_sha256 != epoch.genesis_sha256
                    {
                        return Err("versioned genesis identity mismatch".into());
                    }
                    ConfirmedReplay::new(target.clone(), genesis.snapshot.get().as_bytes())
                        .map_err(|e| e.to_string())?
                }
            };
            (replay, Vec::new(), 0)
        }
    };
    let mut staged_through = replay.through();
    let mut staged_bytes = 0_usize;
    let mut page_size = PAGE_SIZE;
    while replay.through() < head.head_server_seq {
        let after = replay.through();
        let mut limit = page_size.min(head.head_server_seq - after);
        let raw = loop {
            match read(
                &format!("{root}/operations?protocol=2&after={after}&limit={limit}"),
                MAX_REPLAY_BYTES,
            ) {
                Err(e) if e == "versioned response byte limit exceeded" && limit > 1 => {
                    limit /= 2;
                    page_size = limit;
                }
                result => break result?,
            }
        };
        staged_bytes = staged_bytes.saturating_add(raw.len());
        let page: Tail<'_> = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if page.library_id != epoch.library_id
            || page.head_server_seq < head.head_server_seq
            || page.operations.is_empty()
            || page.operations.len() as u64 > limit
        {
            return Err("invalid versioned tail page".into());
        }
        for entry in page.operations {
            let bytes = entry.envelope.get().as_bytes();
            replay = replay
                .advance(entry.server_seq, bytes)
                .map_err(|e| e.to_string())?;
            if let Ok(env) = SyncEnvelopeV1::parse(bytes) {
                if env.replica_id == epoch.replica_id {
                    if env.client_seq > epoch.acked_client_seq
                        || entry.server_seq > epoch.server_cursor
                    {
                        return Err("unexpected V1 operation after migrated baseline".into());
                    }
                    legacy_client = env.client_seq;
                }
            } else {
                let env = SyncEnvelopeV2::parse(bytes).map_err(|e| e.to_string())?;
                if env.replica_id == epoch.replica_id {
                    if env.client_seq <= epoch.acked_client_seq
                        || entry.server_seq <= epoch.server_cursor
                    {
                        return Err("unexpected V2 operation before migrated baseline".into());
                    }
                    receipts.push(Receipt {
                        client_seq: env.client_seq,
                        server_seq: entry.server_seq,
                        operation_id: env.operation_id,
                        envelope: entry.envelope.get().to_owned(),
                    });
                }
            }
        }
        if page.next_after != replay.through() {
            return Err("versioned tail cursor mismatch".into());
        }
        drop(raw);
        if let Some(dir) = dir {
            if replay.through() < target.through_server_seq
                && (replay.through() - staged_through >= stage_interval
                    || staged_bytes >= BOOTSTRAP_BYTES)
            {
                save_bootstrap(
                    dir,
                    &replay,
                    BootstrapProgress {
                        v: 1,
                        epoch: epoch.clone(),
                        target: target.clone(),
                        through: replay.through(),
                        generation_sha256: sha256_hex(b""),
                        remaining: None,
                        base_checkpoint_sha256: base_checkpoint_sha256.clone(),
                        legacy_client,
                        receipts: receipts.clone(),
                    },
                )?;
                staged_through = replay.through();
                staged_bytes = 0;
            }
        }
    }
    if legacy_client != epoch.acked_client_seq {
        return Err("verified ledger does not contain migrated replica baseline".into());
    }
    let checkpoint = replay.finish_resumable().map_err(|e| e.to_string())?;
    if checkpoint
        .replica_sequences()
        .get(&epoch.replica_id)
        .copied()
        .unwrap_or(0)
        != epoch
            .acked_client_seq
            .checked_add(receipts.len() as u64)
            .ok_or("replay receipt count overflow")?
    {
        return Err("verified replica receipt count mismatch".into());
    }
    Ok(Verified {
        checkpoint,
        receipts,
        accept_nested_folders: head.accept_nested_folders,
        accept_set_page_background: head.accept_set_page_background,
        accept_replace_stroke_lineages: head.accept_replace_stroke_lineages,
    })
}

fn validate_receipts(
    journal: &VersionedJournal,
    through: u64,
    proof: &[Receipt],
) -> Result<Vec<(u64, OperationId, u64)>, String> {
    if journal.unresolved_prep().is_some() {
        return Err("versioned PREP requires recovery before catch-up".into());
    }
    let mut receipts = proof.iter().peekable();
    for accepted in journal.accepted() {
        if accepted.server_seq > through {
            if receipts.peek().is_some() {
                return Err("confirmed ledger conflicts with accepted suffix".into());
            }
            continue;
        }
        let receipt = receipts
            .next()
            .ok_or("confirmed ACK has no ledger receipt")?;
        if receipt.client_seq != accepted.op.envelope.client_seq
            || receipt.operation_id != accepted.op.envelope.operation_id
            || receipt.server_seq != accepted.server_seq
            || receipt.envelope.as_bytes() != accepted.op.bytes
        {
            return Err("confirmed ACK does not match original journal bytes".into());
        }
    }
    let mut recovered = Vec::new();
    for pending in journal.pending() {
        let Some(receipt) = receipts.next() else {
            break;
        };
        if receipt.client_seq != pending.envelope.client_seq
            || receipt.operation_id != pending.envelope.operation_id
            || receipt.envelope.as_bytes() != pending.bytes
        {
            return Err("lost ACK does not match original journal bytes".into());
        }
        recovered.push((receipt.client_seq, receipt.operation_id, receipt.server_seq));
    }
    if receipts.next().is_some() {
        return Err("ledger contains unknown operations for this replica".into());
    }
    Ok(recovered)
}

fn publish(
    dir: &Path,
    journal: &mut VersionedJournal,
    verified: Verified,
) -> Result<VersionedCatchUp, String> {
    publish_with_hook(dir, journal, verified, &no_hook)
}

fn publish_with_hook(
    dir: &Path,
    journal: &mut VersionedJournal,
    verified: Verified,
    hook: Hook<'_>,
) -> Result<VersionedCatchUp, String> {
    let head = verified.checkpoint.verified().head();
    let epoch = journal.epoch();
    if head.library_id != epoch.library_id
        || head.genesis_sha256 != epoch.genesis_sha256
        || head.through_server_seq < epoch.server_cursor
    {
        return Err("checkpoint does not match migrated epoch".into());
    }
    let recovered = validate_receipts(journal, head.through_server_seq, &verified.receipts)?;
    let mut record = DurableCheckpoint {
        v: 2,
        library_id: epoch.library_id,
        replica_id: epoch.replica_id,
        genesis_sha256: epoch.genesis_sha256.clone(),
        through: head.through_server_seq,
        snapshot_version: head.snapshot_version,
        snapshot_sha256: head.snapshot_sha256.clone(),
        snapshot: None,
        history: None,
        generation_sha256: None,
        receipts: verified.receipts,
    };
    let path = dir.join(CHECKPOINT_FILE);
    let old_generation = match fs::symlink_metadata(&path) {
        Ok(_) => {
            let old: DurableCheckpoint = read_json(&path)?;
            validate_checkpoint_record(epoch, &old)?;
            if old.through > record.through
                || old.snapshot_version > record.snapshot_version
                || !record.receipts.starts_with(&old.receipts)
                || (old.through == record.through
                    && (old.snapshot_version != record.snapshot_version
                        || old.snapshot_sha256 != record.snapshot_sha256
                        || old.receipts != record.receipts))
            {
                return Err("versioned checkpoint regressed or changed".into());
            }
            if old.through == record.through && old.v == 1 {
                let old_snapshot = old.snapshot.as_deref().ok_or("missing legacy snapshot")?;
                let old_history = old.history.as_deref().ok_or("missing legacy history")?;
                if old_snapshot.as_bytes()
                    != verified
                        .checkpoint
                        .verified()
                        .snapshot_bytes()
                        .map_err(|e| e.to_string())?
                    || old_history.as_bytes()
                        != verified
                            .checkpoint
                            .verified()
                            .history_bytes()
                            .map_err(|e| e.to_string())?
                {
                    return Err("legacy checkpoint differs at the same cursor".into());
                }
            }
            if old.through == record.through {
                old.generation_sha256
            } else {
                None
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    let mut retained = BTreeSet::new();
    let manifest = verified
        .checkpoint
        .write_generation(|hash, bytes| {
            write_generation_chunk(dir, hash, bytes)?;
            retained.insert(hash.clone());
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    let generation_sha256 = sha256_hex(&manifest);
    if old_generation
        .as_ref()
        .is_some_and(|old| *old != generation_sha256)
    {
        return Err("verified replay generation changed at the same cursor".into());
    }
    record.generation_sha256 = Some(generation_sha256.clone());
    write_generation_chunk(dir, &generation_sha256, &manifest)?;
    retained.insert(generation_sha256.clone());
    sync_directory(&dir.join(GENERATION_DIR))?;
    sync_directory(dir)?;
    hook("after_checkpoint_chunks")?;
    match fs::remove_file(dir.join(AUTHORING_FILE)) {
        Ok(()) => sync_directory(dir)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    for (client, op, server) in recovered {
        journal.acknowledge(client, op, server)?;
    }
    hook("after_checkpoint_acks")?;
    let projection = journal.project(verified.checkpoint.verified().state(), record.through)?;
    write_json(dir, CHECKPOINT_FILE, &record)?;
    #[cfg(unix)]
    fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    hook("after_checkpoint_publish")?;
    let cached = CachedAuthoring {
        v: 1,
        checkpoint_sha256: sha256_hex(&fs::read(&path).map_err(|e| e.to_string())?),
        generation_sha256: Some(generation_sha256),
        accept_nested_folders: verified.accept_nested_folders,
        accept_set_page_background: verified.accept_set_page_background,
        accept_replace_stroke_lineages: verified.accept_replace_stroke_lineages,
    };
    write_json(dir, AUTHORING_FILE, &cached)?;
    sync_directory(dir)?;
    hook("after_checkpoint_capabilities")?;
    if let Err(e) = clear_bootstrap(dir) {
        eprintln!("provisional replay cleanup deferred: {e}");
    }
    if let Err(e) = prune_generation_chunks(dir, &retained) {
        eprintln!("versioned replay chunk cleanup deferred: {e}");
    }
    Ok(VersionedCatchUp {
        through: record.through,
        accept_nested_folders: verified.accept_nested_folders,
        projection,
    })
}

fn open_migrated(root: &Path, dir: &Path) -> Result<VersionedJournal, String> {
    if !root.is_dir()
        || !dir.is_dir()
        || is_within(dir, root)
        || is_within(root, dir)
        || !super::nested_migration::migration_present(root)?
    {
        return Err("versioned sync requires the offline migrated library hold".into());
    }
    let journal = VersionedJournal::open(dir)?;
    let epoch = journal.epoch();
    super::nested_migration::verify_epoch_binding(root, epoch)?;
    let identity = crate::sync_local::read_identity(root)?.ok_or("missing library identity")?;
    let replica =
        ReplicaStateV1::parse(&fs::read(dir.join(REPLICA_STATE_FILE)).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if identity.library_id != epoch.library_id
        || replica.replica_id != epoch.replica_id
        || super::nested_migration::genesis_digest(&dir.join(GENESIS_FILE))? != epoch.genesis_sha256
    {
        return Err("versioned sync library identity mismatch".into());
    }
    Ok(journal)
}

fn check_config(cfg: &SyncConfigV1) -> Result<(), String> {
    if cfg.v != 1 || cfg.server_base_url.trim_end_matches('/').is_empty() || cfg.token.is_empty() {
        return Err("invalid versioned sync endpoint configuration".into());
    }
    Ok(())
}

fn check_link(epoch: &SyncStateV1, cfg: &SyncConfigV1) -> Result<(), String> {
    check_config(cfg)?;
    let matches = match (epoch.server_id, cfg.server_id) {
        (Some(old), Some(new)) => old == new,
        (None, None) => epoch.server_base_url.as_deref().is_some_and(|url| {
            url.trim_end_matches('/') == cfg.server_base_url.trim_end_matches('/')
        }),
        _ => false,
    };
    if !matches {
        return Err("versioned sync endpoint identity mismatch".into());
    }
    Ok(())
}

fn verify_server_identity(
    expected: control_protocol::ServerId,
    mut status: impl FnMut(bool) -> Result<(control_protocol::ServerId, bool), String>,
) -> Result<(), String> {
    let (public_id, _) = status(false)?;
    if public_id != expected {
        return Err("versioned sync server identity mismatch before authentication".into());
    }
    let (authenticated_id, session) = status(true)?;
    if authenticated_id != expected || !session {
        return Err("versioned sync server identity or authenticated session mismatch".into());
    }
    Ok(())
}

fn verify_server_link(agent: &ureq::Agent, cfg: &SyncConfigV1) -> Result<(), String> {
    let Some(expected) = cfg.server_id else {
        return Ok(());
    };
    verify_server_identity(expected, |authenticated| {
        let url = format!(
            "{}{}/status",
            cfg.server_base_url.trim_end_matches('/'),
            control_protocol::CONTROL_BASE
        );
        let mut request = agent.get(&url).set(control_protocol::CSRF_HEADER, "1");
        if authenticated {
            request = request.set("Authorization", &format!("Bearer {}", cfg.token));
        }
        let response = request.call().map_err(|e| redact(&e.to_string(), cfg))?;
        if response.status() != 200 {
            return Err("versioned sync server status refused".into());
        }
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 64 * 1024 {
            return Err("versioned sync server status exceeds limit".into());
        }
        let status: control_protocol::StatusResponse =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if status.v != 1 {
            return Err("unsupported versioned sync server status".into());
        }
        Ok((status.server_id, status.session.is_some()))
    })
}

fn bounded_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(HTTP_CONNECT_TIMEOUT)
        .timeout_read(HTTP_IO_TIMEOUT)
        .timeout_write(HTTP_IO_TIMEOUT)
        .timeout(HTTP_REQUEST_DEADLINE)
        .redirects(0)
        .max_idle_connections(0)
        .build()
}

fn bounded_get(
    agent: &ureq::Agent,
    cfg: &SyncConfigV1,
    path: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let url = format!("{}{path}", cfg.server_base_url.trim_end_matches('/'));
    let response = agent
        .get(&url)
        .set("Authorization", &format!("Bearer {}", cfg.token))
        .call()
        .map_err(|e| redact(&e.to_string(), cfg))?;
    if response.status() != 200 {
        return Err(format!("versioned sync HTTP {}", response.status()));
    }
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit {
        return Err("versioned response byte limit exceeded".into());
    }
    Ok(bytes)
}

fn verify_legacy_binding(
    dir: &Path,
    epoch: &SyncStateV1,
    mut get: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    if epoch.server_cursor > MAX_LEGACY_BINDING_OPERATIONS {
        return Err("legacy server binding exceeds exact continuity verification limit".into());
    }
    let mut hashes = Vec::new();
    let mut sequences = std::collections::BTreeMap::new();
    let mut operations = BTreeSet::new();
    let scan = super::confirmed::scan_log(&dir.join(super::CONFIRMED_LOG_FILE), |seq, bytes| {
        if seq != hashes.len() as u64 + 1 || seq > epoch.server_cursor {
            return Err("legacy server binding requires complete retained history".into());
        }
        let env = SyncEnvelopeV1::parse(bytes).map_err(|e| e.to_string())?;
        if env.library_id != epoch.library_id
            || env.to_canonical_bytes().map_err(|e| e.to_string())? != bytes
            || !operations.insert(env.operation_id)
        {
            return Err("legacy server binding has invalid retained operation".into());
        }
        let last = sequences.entry(env.replica_id).or_insert(0_u64);
        if last.checked_add(1) != Some(env.client_seq) {
            return Err("legacy server binding has a retained replica sequence gap".into());
        }
        *last = env.client_seq;
        hashes.push(sha256_hex(bytes));
        Ok(())
    })?;
    if scan.torn_tail
        || hashes.len() as u64 != epoch.server_cursor
        || sequences.get(&epoch.replica_id).copied().unwrap_or(0) != epoch.acked_client_seq
    {
        return Err("legacy server binding cannot prove complete retained history".into());
    }
    let root = format!("/v1/libraries/{}", epoch.library_id);
    let mut after = 0;
    while after < epoch.server_cursor {
        let limit = PAGE_SIZE.min(epoch.server_cursor - after);
        let path = format!("{root}/operations?protocol=2&after={after}&limit={limit}");
        let raw = get(&path, MAX_REPLAY_BYTES)?;
        if raw.len() > MAX_REPLAY_BYTES {
            return Err("legacy server binding response exceeds limit".into());
        }
        let page: Tail<'_> = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if page.library_id != epoch.library_id
            || page.head_server_seq < epoch.server_cursor
            || page.operations.is_empty()
            || page.operations.len() as u64 > limit
        {
            return Err("legacy server binding invalid ledger page".into());
        }
        for entry in page.operations {
            if entry.server_seq != after + 1
                || hashes.get(after as usize) != Some(&sha256_hex(entry.envelope.get().as_bytes()))
            {
                return Err("legacy server binding ledger differs from retained history".into());
            }
            after += 1;
        }
        if page.next_after != after {
            return Err("legacy server binding cursor mismatch".into());
        }
    }
    Ok(())
}

fn migration_flat_head(
    epoch: &SyncStateV1,
    cfg: &SyncConfigV1,
    head: Head,
) -> Result<super::nested_migration::VerifiedFlatHead, String> {
    validate_head_identity(epoch, &head)?;
    if head.snapshot_version != 1
        || head.head_server_seq != epoch.server_cursor
        || !head.accept_nested_folders
    {
        return Err("migration requires an enabled, fully caught-up flat server head".into());
    }
    Ok(super::nested_migration::VerifiedFlatHead {
        library_id: epoch.library_id,
        server_base_url: cfg.server_base_url.clone(),
        server_id: cfg.server_id,
        genesis_sha256: head.genesis_sha256,
        snapshot_sha256: head.snapshot_sha256,
        through_server_seq: head.head_server_seq,
        accept_nested_folders: true,
    })
}

pub fn migrate_verified(
    root: &Path,
    dir: &Path,
    cfg: &SyncConfigV1,
) -> Result<SyncStateV1, String> {
    if !root.is_dir() || !dir.is_dir() || is_within(dir, root) || is_within(root, dir) {
        return Err("migration requires separate existing library and sync directories".into());
    }
    let agent = bounded_agent();
    if super::nested_migration::migration_present(root)? {
        let epoch = super::nested_migration::migration_target_epoch(root)?;
        check_link(&epoch, cfg)?;
        verify_server_link(&agent, cfg)?;
        return super::nested_migration::resume_drained_migration(root, dir);
    }
    super::nested_migration::migrate_authenticated(root, dir, |epoch| {
        let binding = epoch.server_id.is_none() && cfg.server_id.is_some();
        if binding {
            check_config(cfg)?;
        } else {
            check_link(epoch, cfg)?;
        }
        verify_server_link(&agent, cfg)?;
        let path = format!("/v1/libraries/{}?protocol=2", epoch.library_id);
        let raw = bounded_get(&agent, cfg, &path, 64 * 1024)?;
        let head: Head = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let verified = migration_flat_head(epoch, cfg, head)?;
        if binding {
            verify_legacy_binding(dir, epoch, |path, limit| {
                bounded_get(&agent, cfg, path, limit)
            })?;
        }
        verify_server_link(&agent, cfg)?;
        Ok(verified)
    })
}

pub fn catch_up(root: &Path, dir: &Path, cfg: &SyncConfigV1) -> Result<VersionedCatchUp, String> {
    let mut journal = open_migrated(root, dir)?;
    if read_apply(dir)?.is_some_and(|record| !record.finished) || read_capture(dir)?.is_some() {
        return Err("resume versioned materialization before fetching another head".into());
    }
    check_link(journal.epoch(), cfg)?;
    let agent = bounded_agent();
    verify_server_link(&agent, cfg)?;
    let verified = fetch_with_cache(journal.epoch(), Some(dir), |path, remaining| {
        bounded_get(&agent, cfg, path, remaining)
    })?;
    publish(dir, &mut journal, verified)
}

pub const VERSIONED_APPLY_FILE: &str = "versioned-apply-v1.json";
const MAX_BLOB_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyRecord {
    v: u32,
    library_id: LibraryId,
    replica_id: ReplicaId,
    through: u64,
    checkpoint_sha256: Sha256Hex,
    target_sha256: Sha256Hex,
    journal_sha256: String,
    next_client_seq: Option<u64>,
    acked_client_seq: u64,
    geometry: [u32; 3],
    finished: bool,
}

fn read_apply(dir: &Path) -> Result<Option<ApplyRecord>, String> {
    let path = dir.join(VERSIONED_APPLY_FILE);
    match fs::symlink_metadata(&path) {
        Ok(_) => read_json(&path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn sync_directory(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn journal_hash(dir: &Path) -> Result<String, String> {
    let mut file = fs::File::open(dir.join(OUTBOX_FILE)).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn confirmed_from_checkpoint(
    dir: &Path,
    journal: &VersionedJournal,
    record: &DurableCheckpoint,
) -> Result<ProjectionState, String> {
    let epoch = journal.epoch();
    validate_checkpoint_record(epoch, record)?;
    if !validate_receipts(journal, record.through, &record.receipts)?.is_empty() {
        return Err("checkpoint requires verified ACK recovery before materialization".into());
    }
    if let Some(hash) = &record.generation_sha256 {
        return Ok(restore_bound_generation(dir, epoch, record, hash)?
            .into_verified()
            .into_state());
    }
    let snapshot_bytes = record
        .snapshot
        .as_deref()
        .ok_or("missing legacy snapshot")?
        .as_bytes();
    let history_bytes = record
        .history
        .as_deref()
        .ok_or("missing legacy history")?
        .as_bytes();
    if sha256_hex(snapshot_bytes) != record.snapshot_sha256 {
        return Err("versioned checkpoint identity or digest mismatch".into());
    }
    let history = HistoryV1::parse(history_bytes).map_err(|e| e.to_string())?;
    if history.to_canonical_bytes().map_err(|e| e.to_string())? != history_bytes {
        return Err("noncanonical versioned checkpoint history".into());
    }
    let state = match record.snapshot_version {
        1 => {
            let snapshot = SyncSnapshotV1::parse(snapshot_bytes).map_err(|e| e.to_string())?;
            if snapshot.to_canonical_bytes().map_err(|e| e.to_string())? != snapshot_bytes {
                return Err("noncanonical flat checkpoint".into());
            }
            let state = LibraryState { snapshot, history };
            state.validate().map_err(|e| e.to_string())?;
            ProjectionState::V1(state)
        }
        2 => {
            let snapshot = SyncSnapshotV2::parse(snapshot_bytes).map_err(|e| e.to_string())?;
            if snapshot.to_canonical_bytes().map_err(|e| e.to_string())? != snapshot_bytes {
                return Err("noncanonical nested checkpoint".into());
            }
            ProjectionState::V2(
                LibraryStateV2::from_parts(snapshot, history).map_err(|e| e.to_string())?,
            )
        }
        _ => return Err("unsupported checkpoint snapshot version".into()),
    };
    if state.library_id() != epoch.library_id {
        return Err("checkpoint library mismatch before materialization".into());
    }
    Ok(state)
}

fn projection_snapshot(state: ProjectionState) -> Result<SyncSnapshotV2, String> {
    match state {
        ProjectionState::V1(state) => {
            SyncSnapshotV2::from_v1(state.snapshot).map_err(|e| e.to_string())
        }
        ProjectionState::V2(state) => state.into_snapshot().map_err(|e| e.to_string()),
    }
}

fn projected_target(
    dir: &Path,
    journal: &VersionedJournal,
    record: &DurableCheckpoint,
) -> Result<SyncSnapshotV2, String> {
    let confirmed = confirmed_from_checkpoint(dir, journal, record)?;
    projection_snapshot(journal.project(&confirmed, record.through)?.state)
}

fn actual_hash(root: &Path) -> Result<Sha256Hex, String> {
    let identity = crate::sync_local::read_identity(root)?.ok_or("missing library identity")?;
    let snapshot = crate::sync_local::build_snapshot_v2_read_only(root, &identity)?;
    snapshot_hash(&snapshot)
}

fn preflight_backgrounds(
    materializer: &LocalMaterializer<'_>,
    target: &SyncSnapshotV2,
    cfg: Option<&SyncConfigV1>,
) -> Result<(), String> {
    let agent = cfg.map(|_| bounded_agent());
    let mut endpoint_verified = false;
    for page in target.notebooks.iter().flat_map(|nb| &nb.pages) {
        profile_for(&page.render)?;
        if let BackgroundRef::Blob {
            sha256,
            byte_len,
            format,
        } = &page.background
        {
            let size = usize::try_from(*byte_len).map_err(|e| e.to_string())?;
            let device = materializer.device;
            if size > MAX_BLOB_BYTES
                || format.width != device.width
                || format.height != device.height
                || !(format.stride == device.width || format.stride == device.line_length)
            {
                return Err("unsupported versioned background size or geometry".into());
            }
            let path = materializer.blob_dir.join(sha256.as_str());
            let valid = fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == *byte_len)
                && fs::read(&path).is_ok_and(|bytes| sha256_hex(&bytes) == *sha256);
            if !valid {
                let (Some(agent), Some(cfg)) = (&agent, cfg) else {
                    return Err(format!("verified background {sha256} unavailable"));
                };
                if !endpoint_verified {
                    verify_server_link(agent, cfg)?;
                    endpoint_verified = true;
                }
                let bytes = bounded_get(agent, cfg, &format!("/v1/blobs/{sha256}"), size)?;
                if bytes.len() != size || sha256_hex(&bytes) != *sha256 {
                    return Err("versioned background verification failed".into());
                }
                write_atomic(materializer.blob_dir, sha256.as_str(), &bytes)?;
                sync_directory(materializer.blob_dir)?;
            }
            materializer.background(&page.background)?;
        }
    }
    Ok(())
}

pub fn apply_checkpoint(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: Option<&SyncConfigV1>,
) -> Result<MaterializeReport, String> {
    apply_with_hook(root, dir, device, cfg, &no_hook)
}

fn apply_with_hook(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: Option<&SyncConfigV1>,
    hook: Hook<'_>,
) -> Result<MaterializeReport, String> {
    let journal = open_migrated(root, dir)?;
    recover_capture(root, dir, device, &journal)?;
    apply_locked(root, dir, device, cfg, hook, &journal)
}

fn apply_locked(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: Option<&SyncConfigV1>,
    hook: Hook<'_>,
    journal: &VersionedJournal,
) -> Result<MaterializeReport, String> {
    let epoch = journal.epoch();
    if let Some(cfg) = cfg {
        check_link(epoch, cfg)?;
    }
    let hold = crate::sync_verified::hold_authoring_for_maintenance(root)?;
    drop(hold);
    let bytes = fs::read(dir.join(CHECKPOINT_FILE)).map_err(|e| e.to_string())?;
    let checkpoint: DurableCheckpoint =
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let target = projected_target(dir, journal, &checkpoint)?;
    let mut record = ApplyRecord {
        v: 1,
        library_id: epoch.library_id,
        replica_id: epoch.replica_id,
        through: checkpoint.through,
        checkpoint_sha256: sha256_hex(&bytes),
        target_sha256: snapshot_hash(&target)?,
        journal_sha256: journal_hash(dir)?,
        next_client_seq: journal.next_client_seq(),
        acked_client_seq: journal.acked_client_seq(),
        geometry: [device.width, device.height, device.line_length],
        finished: false,
    };
    drop(bytes);
    drop(checkpoint);
    let prior = read_apply(dir)?;
    if let Some(previous) = &prior {
        if previous.v != 1
            || previous.library_id != record.library_id
            || previous.replica_id != record.replica_id
            || previous.through > record.through
            || previous.geometry != record.geometry
        {
            return Err("versioned apply marker identity or cursor mismatch".into());
        }
        if !previous.finished && previous != &record {
            return Err("interrupted versioned apply target changed".into());
        }
    }
    if prior.as_ref().is_none_or(|p| p.finished) {
        let baseline = match &prior {
            Some(previous) => previous.target_sha256.clone(),
            None => super::nested_migration::initial_local_hash(root, dir, epoch)?,
        };
        if actual_hash(root)? != baseline {
            return Err("local library differs from the last verified materialization".into());
        }
    }
    let blobs = dir.join(BLOB_DIR);
    let materializer = LocalMaterializer {
        library_root: root,
        device,
        blob_dir: &blobs,
        hook,
        scope: None,
    };
    preflight_backgrounds(&materializer, &target, cfg)?;
    record.finished = true;
    if prior.as_ref() == Some(&record) {
        return Ok(MaterializeReport::default());
    }
    record.finished = false;
    write_json(dir, VERSIONED_APPLY_FILE, &record)?;
    sync_directory(dir)?;
    hook("after_versioned_apply_intent")?;
    let report = materializer.reconcile_v2(&target)?;
    if actual_hash(root)? != record.target_sha256 {
        return Err("versioned local canonical snapshot digest mismatch".into());
    }
    sync_directory(&root.join(crate::folders::FOLDERS_DIR))?;
    sync_directory(root)?;
    hook("before_versioned_apply_finish")?;
    record.finished = true;
    write_json(dir, VERSIONED_APPLY_FILE, &record)?;
    sync_directory(dir)?;
    Ok(report)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionedSyncReport {
    pub through: u64,
    pub uploaded: usize,
    pub pending: usize,
    pub accept_nested_folders: bool,
}

fn bounded_batch(journal: &VersionedJournal) -> Result<(Vec<VersionedOp>, Vec<u8>), String> {
    let mut batch = Vec::new();
    let mut body = b"{\"envelopes\":[".to_vec();
    let mut expected = journal.acked_client_seq();
    for op in journal.pending().iter().take(MAX_BATCH_OPS) {
        if expected.checked_add(1) != Some(op.envelope.client_seq) {
            return Err("versioned upload sequence gap".into());
        }
        if body.len() + op.bytes.len() + usize::from(!batch.is_empty()) + 2 > MAX_BATCH_BYTES {
            if batch.is_empty() {
                return Err("versioned operation exceeds upload byte limit".into());
            }
            break;
        }
        if !batch.is_empty() {
            body.push(b',');
        }
        body.extend_from_slice(&op.bytes);
        expected = op.envelope.client_seq;
        batch.push(op.clone());
    }
    body.extend_from_slice(b"]}");
    Ok((batch, body))
}

fn upload_batch(
    agent: &ureq::Agent,
    cfg: &SyncConfigV1,
    dir: &Path,
    library: LibraryId,
    batch: &[VersionedOp],
    body: &[u8],
    cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    let base = cfg.server_base_url.trim_end_matches('/');
    for op in batch {
        if cancelled() {
            return Err("versioned synchronization cancelled".into());
        }
        let SyncOperationV2::Legacy { operation } = &op.envelope.operation else {
            continue;
        };
        let Some(BackgroundRef::Blob {
            sha256, byte_len, ..
        }) = super::operation_background(operation)
        else {
            continue;
        };
        if *byte_len > MAX_BLOB_BYTES as u64 {
            return Err("versioned upload background exceeds byte limit".into());
        }
        let path = dir.join(BLOB_DIR).join(sha256.as_str());
        if fs::metadata(&path).map_err(|e| e.to_string())?.len() != *byte_len {
            return Err("versioned upload background length mismatch".into());
        }
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        if bytes.len() as u64 != *byte_len || sha256_hex(&bytes) != *sha256 {
            return Err("versioned upload background hash mismatch".into());
        }
        let response = agent
            .put(&format!("{base}/v1/blobs/{sha256}"))
            .set("Authorization", &format!("Bearer {}", cfg.token))
            .send_bytes(&bytes)
            .map_err(|e| redact(&e.to_string(), cfg))?;
        if !matches!(response.status(), 200 | 201) {
            return Err(format!("versioned blob upload HTTP {}", response.status()));
        }
    }
    if cancelled() {
        return Err("versioned synchronization cancelled".into());
    }
    let response = agent
        .post(&format!(
            "{base}/v1/libraries/{library}/operations?protocol=2"
        ))
        .set("Authorization", &format!("Bearer {}", cfg.token))
        .set("Content-Type", "application/json")
        .send_bytes(body)
        .map_err(|e| redact(&e.to_string(), cfg))?;
    if response.status() != 200 {
        return Err(format!(
            "versioned operation upload HTTP {}",
            response.status()
        ));
    }
    Ok(())
}

fn require_batch_receipts(batch: &[VersionedOp], verified: &Verified) -> Result<(), String> {
    for op in batch {
        if !verified.receipts.iter().any(|receipt| {
            receipt.client_seq == op.envelope.client_seq
                && receipt.operation_id == op.envelope.operation_id
                && receipt.envelope.as_bytes() == op.bytes
        }) {
            return Err("uploaded operation not yet proven by verified ledger".into());
        }
    }
    Ok(())
}

fn resume_apply(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: Option<&SyncConfigV1>,
    journal: &VersionedJournal,
) -> Result<(), String> {
    recover_capture(root, dir, device, journal)?;
    if read_apply(dir)?.is_some_and(|record| !record.finished) {
        apply_locked(root, dir, device, cfg, &no_hook, journal)?;
    }
    Ok(())
}

fn synchronize_locked(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: Option<&SyncConfigV1>,
    journal: &mut VersionedJournal,
    mut refresh: impl FnMut(&SyncStateV1) -> Result<Verified, String>,
    mut submit: impl FnMut(LibraryId, &[VersionedOp], &[u8]) -> Result<(), String>,
) -> Result<VersionedSyncReport, String> {
    resume_apply(root, dir, device, cfg, journal)?;
    let verified = refresh(journal.epoch())?;
    let caught = publish(dir, journal, verified)?;
    let mut through = caught.through;
    let mut enabled = caught.accept_nested_folders;
    drop(caught);
    apply_locked(root, dir, device, cfg, &no_hook, journal)?;
    let mut uploaded = 0;
    if enabled {
        let (batch, body) = bounded_batch(journal)?;
        if !batch.is_empty() {
            submit(journal.epoch().library_id, &batch, &body)?;
            let verified = refresh(journal.epoch())?;
            require_batch_receipts(&batch, &verified)?;
            let caught = publish(dir, journal, verified)?;
            through = caught.through;
            enabled = caught.accept_nested_folders;
            drop(caught);
            apply_locked(root, dir, device, cfg, &no_hook, journal)?;
            uploaded = batch.len();
        }
    }
    Ok(VersionedSyncReport {
        through,
        uploaded,
        pending: journal.pending().len(),
        accept_nested_folders: enabled,
    })
}

fn head_needs_sync(dir: &Path, epoch: &SyncStateV1, head: &Head) -> Result<bool, String> {
    validate_head_identity(epoch, head)?;
    let Some(applied) = read_apply(dir)? else {
        return Ok(true);
    };
    if !applied.finished || read_capture(dir)?.is_some() {
        return Ok(true);
    }
    let raw = fs::read(dir.join(CHECKPOINT_FILE)).map_err(|e| e.to_string())?;
    let checkpoint: DurableCheckpoint = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let cached = match read_json::<CachedAuthoring>(&dir.join(AUTHORING_FILE)) {
        Ok(cached) => cached,
        Err(_) => return Ok(true),
    };
    let digest = sha256_hex(&raw);
    if applied.v != 1
        || validate_checkpoint_record(epoch, &checkpoint).is_err()
        || !capabilities_bound(&cached, &checkpoint, &raw)
        || applied.library_id != epoch.library_id
        || applied.replica_id != epoch.replica_id
        || checkpoint.library_id != epoch.library_id
        || checkpoint.replica_id != epoch.replica_id
        || checkpoint.genesis_sha256 != epoch.genesis_sha256
        || applied.checkpoint_sha256 != digest
        || applied.through != checkpoint.through
        || head.head_server_seq != checkpoint.through
        || head.snapshot_version != checkpoint.snapshot_version
        || head.snapshot_sha256 != checkpoint.snapshot_sha256
        || cached.accept_nested_folders != head.accept_nested_folders
        || cached.accept_set_page_background != head.accept_set_page_background
        || cached.accept_replace_stroke_lineages != head.accept_replace_stroke_lineages
    {
        return Ok(true);
    }
    Ok(head.accept_nested_folders
        && applied.next_client_seq != applied.acked_client_seq.checked_add(1))
}

pub fn probe_home_sync(dir: &Path, cfg: &SyncConfigV1) -> Result<bool, String> {
    let epoch: SyncStateV1 = read_json(&dir.join(super::STATE_FILE))?;
    check_link(&epoch, cfg)?;
    let agent = bounded_agent();
    verify_server_link(&agent, cfg)?;
    let path = format!("/v1/libraries/{}?protocol=2", epoch.library_id);
    let raw = bounded_get(&agent, cfg, &path, 64 * 1024)?;
    let head: Head = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    head_needs_sync(dir, &epoch, &head)
}

pub fn synchronize_once(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: &SyncConfigV1,
) -> Result<VersionedSyncReport, String> {
    synchronize_cancellable(root, dir, device, cfg, || false)
}

pub fn synchronize_cancellable(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: &SyncConfigV1,
    cancelled: impl Fn() -> bool,
) -> Result<VersionedSyncReport, String> {
    if cancelled() {
        return Err("versioned synchronization cancelled".into());
    }
    let mut journal = open_migrated(root, dir)?;
    check_link(journal.epoch(), cfg)?;
    let agent = bounded_agent();
    verify_server_link(&agent, cfg)?;
    synchronize_locked(
        root,
        dir,
        device,
        Some(cfg),
        &mut journal,
        |epoch| {
            fetch_with_cache(epoch, Some(dir), |path, limit| {
                if cancelled() {
                    return Err("versioned synchronization cancelled".into());
                }
                bounded_get(&agent, cfg, path, limit)
            })
        },
        |library, batch, body| upload_batch(&agent, cfg, dir, library, batch, body, &cancelled),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderAuthorResult {
    Materialized,
    JournaledNeedsRecovery(String),
}

fn folder_operation(operation: &SyncOperationV2) -> bool {
    match operation {
        SyncOperationV2::CreateNestedFolder { .. } | SyncOperationV2::MoveFolder { .. } => true,
        SyncOperationV2::Legacy { operation } => matches!(
            operation,
            SyncOperationV1::CreateFolder { .. }
                | SyncOperationV1::RenameFolder { .. }
                | SyncOperationV1::DeleteFolder { .. }
                | SyncOperationV1::SetNotebookFolder { .. }
        ),
    }
}

fn author_folder_locked(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: Option<&SyncConfigV1>,
    journal: &mut VersionedJournal,
    verified: Verified,
    operation_id: OperationId,
    operation: SyncOperationV2,
) -> Result<FolderAuthorResult, String> {
    if !folder_operation(&operation) {
        return Err("only folder operations are supported by the held authoring boundary".into());
    }
    let head = AuthoringHead {
        protocol_version: 2,
        snapshot_version: verified.checkpoint.verified().head().snapshot_version,
        nested_folders_active: verified.checkpoint.verified().head().snapshot_version == 2,
        accept_nested_folders: verified.accept_nested_folders,
    };
    let confirmed = verified.checkpoint.verified().state().clone();
    let caught = publish(dir, journal, verified)?;
    let through = caught.through;
    drop(caught);
    apply_locked(root, dir, device, cfg, &no_hook, journal)?;
    let bytes = journal.prepare_operation(&confirmed, through, head, operation_id, operation)?;
    if bytes.len() + 16 > MAX_BATCH_BYTES {
        return Err("versioned folder operation exceeds upload byte limit".into());
    }
    journal.append_operation(&bytes, false)?;
    match apply_locked(root, dir, device, cfg, &no_hook, journal) {
        Ok(_) => Ok(FolderAuthorResult::Materialized),
        Err(error) => Ok(FolderAuthorResult::JournaledNeedsRecovery(error)),
    }
}

pub fn author_folder(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    cfg: &SyncConfigV1,
    operation_id: OperationId,
    operation: SyncOperationV2,
) -> Result<FolderAuthorResult, String> {
    if !folder_operation(&operation) {
        return Err("only folder operations are supported by the held authoring boundary".into());
    }
    let mut journal = open_migrated(root, dir)?;
    check_link(journal.epoch(), cfg)?;
    resume_apply(root, dir, device, Some(cfg), &journal)?;
    let agent = bounded_agent();
    verify_server_link(&agent, cfg)?;
    let verified = fetch_with_cache(journal.epoch(), Some(dir), |path, limit| {
        bounded_get(&agent, cfg, path, limit)
    })?;
    author_folder_locked(
        root,
        dir,
        device,
        Some(cfg),
        &mut journal,
        verified,
        operation_id,
        operation,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfflineAuthorResult {
    Materialized,
    AlreadyJournaled,
    JournaledNeedsRecovery(String),
}

fn capabilities_bound(cached: &CachedAuthoring, record: &DurableCheckpoint, bytes: &[u8]) -> bool {
    cached.v == 1
        && cached.checkpoint_sha256 == sha256_hex(bytes)
        && (record.v != 2 || cached.generation_sha256 == record.generation_sha256)
}

fn cached_authoring(
    dir: &Path,
    record: &DurableCheckpoint,
    checkpoint_bytes: &[u8],
    operation: &SyncOperationV2,
) -> Result<CachedAuthoring, String> {
    let cached: CachedAuthoring = read_json(&dir.join(AUTHORING_FILE))?;
    if !capabilities_bound(&cached, record, checkpoint_bytes) || !cached.accept_nested_folders {
        return Err("offline authoring requires a matching enabled verified head".into());
    }
    if let SyncOperationV2::Legacy { operation } = operation {
        match operation {
            SyncOperationV1::SetPageBackground { .. } if !cached.accept_set_page_background => {
                return Err("verified head does not accept page background operations".into());
            }
            SyncOperationV1::ReplaceStrokeLineages { .. }
                if !cached.accept_replace_stroke_lineages =>
            {
                return Err("verified head does not accept stroke lineage replacement".into());
            }
            _ => {}
        }
    }
    Ok(cached)
}

fn known_operation(
    journal: &VersionedJournal,
    id: OperationId,
    operation: &SyncOperationV2,
) -> Result<bool, String> {
    let known = journal
        .accepted()
        .iter()
        .map(|accepted| &accepted.op)
        .chain(journal.pending().iter())
        .find(|op| op.envelope.operation_id == id);
    let Some(known) = known else {
        return Ok(false);
    };
    let mut candidate = known.envelope.clone();
    candidate.operation = operation.clone();
    if candidate.to_canonical_bytes().map_err(|e| e.to_string())? != known.bytes {
        return Err("operation ID already journaled with different canonical bytes".into());
    }
    Ok(true)
}

fn author_offline_with_hook(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    operation_id: OperationId,
    operation: SyncOperationV2,
    hook: Hook<'_>,
) -> Result<OfflineAuthorResult, String> {
    let mut journal = open_migrated(root, dir)?;
    resume_apply(root, dir, device, None, &journal)?;
    apply_locked(root, dir, device, None, &no_hook, &journal)?;
    if known_operation(&journal, operation_id, &operation)? {
        return Ok(OfflineAuthorResult::AlreadyJournaled);
    }
    let raw = fs::read(dir.join(CHECKPOINT_FILE)).map_err(|e| e.to_string())?;
    let record: DurableCheckpoint = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if record.snapshot_version != 2 {
        return Err("offline authoring requires confirmed V2 activation".into());
    }
    cached_authoring(dir, &record, &raw, &operation)?;
    let confirmed = confirmed_from_checkpoint(dir, &journal, &record)?;
    let head = AuthoringHead {
        protocol_version: 2,
        snapshot_version: 2,
        nested_folders_active: true,
        accept_nested_folders: true,
    };
    let bytes =
        journal.prepare_operation(&confirmed, record.through, head, operation_id, operation)?;
    if bytes.len() + 16 > MAX_BATCH_BYTES {
        return Err("offline operation exceeds upload byte limit".into());
    }
    let ProjectionState::V2(projected) = journal.project(&confirmed, record.through)?.state else {
        return Err("offline authoring projection is not V2".into());
    };
    let envelope = SyncEnvelopeV2::parse(&bytes).map_err(|e| e.to_string())?;
    let target = projected
        .apply_owned(&envelope)
        .map_err(|e| e.to_string())?
        .0
        .into_snapshot()
        .map_err(|e| e.to_string())?;
    let blobs = dir.join(BLOB_DIR);
    let materializer = LocalMaterializer {
        library_root: root,
        device,
        blob_dir: &blobs,
        hook: &no_hook,
        scope: None,
    };
    preflight_backgrounds(&materializer, &target, None)?;
    drop(target);
    drop(record);
    drop(raw);
    drop(confirmed);
    journal.append_operation(&bytes, false)?;
    let result = hook("after_offline_author_journal")
        .and_then(|()| apply_locked(root, dir, device, None, hook, &journal));
    match result {
        Ok(_) => Ok(OfflineAuthorResult::Materialized),
        Err(error) => Ok(OfflineAuthorResult::JournaledNeedsRecovery(error)),
    }
}

pub fn cache_local_background(
    dir: &Path,
    pixels: &[u8],
    device: DeviceGeometry,
) -> Result<BackgroundRef, String> {
    let background = crate::sync_local::background_ref_for(
        pixels,
        device.width,
        device.height,
        device.line_length,
    )?;
    if let BackgroundRef::Blob { sha256, .. } = &background {
        if pixels.len() > MAX_BLOB_BYTES {
            return Err("background exceeds versioned byte limit".into());
        }
        let cached = super::store_blob(dir, pixels)?;
        if &cached != sha256 {
            return Err("cached background identity mismatch".into());
        }
        sync_directory(&dir.join(BLOB_DIR))?;
    }
    Ok(background)
}

pub fn author_offline(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    operation_id: OperationId,
    operation: SyncOperationV2,
) -> Result<OfflineAuthorResult, String> {
    author_offline_with_hook(root, dir, device, operation_id, operation, &no_hook)
}

const CAPTURE_FILE: &str = "versioned-page-capture-v1.json";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureIntent {
    v: u32,
    baseline: ApplyRecord,
    journal_len: u64,
    notebook_id: NotebookId,
    page_id: PageId,
    notebook_local: String,
    page_local: String,
    stroke_count: usize,
}

fn read_capture(dir: &Path) -> Result<Option<CaptureIntent>, String> {
    let path = dir.join(CAPTURE_FILE);
    match fs::symlink_metadata(&path) {
        Ok(_) => read_json(&path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn snapshot_hash(snapshot: &SyncSnapshotV2) -> Result<Sha256Hex, String> {
    sync_protocol::snapshot_v2_sha256(snapshot).map_err(|e| e.to_string())
}

fn capture_page<'a>(
    snapshot: &'a mut SyncSnapshotV2,
    intent: &CaptureIntent,
) -> Result<&'a mut SnapshotPage, String> {
    snapshot
        .notebooks
        .iter_mut()
        .find(|n| n.notebook_id == intent.notebook_id)
        .and_then(|n| n.pages.iter_mut().find(|p| p.page_id == intent.page_id))
        .ok_or_else(|| "capture page not present in verified snapshot".into())
}

fn capture_prefix_hash(dir: &Path, len: u64) -> Result<String, String> {
    let file = fs::File::open(dir.join(OUTBOX_FILE)).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() < len {
        return Err("capture journal prefix is missing".into());
    }
    let mut reader = file.take(len);
    let mut hash = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    if reader.limit() != 0 {
        return Err("capture journal prefix is truncated".into());
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn recover_capture(
    root: &Path,
    dir: &Path,
    device: DeviceGeometry,
    journal: &VersionedJournal,
) -> Result<(), String> {
    let Some(intent) = read_capture(dir)? else {
        return Ok(());
    };
    let base = &intent.baseline;
    let epoch = journal.epoch();
    if intent.v != 1
        || base.v != 1
        || !base.finished
        || base.library_id != epoch.library_id
        || base.replica_id != epoch.replica_id
        || base.geometry != [device.width, device.height, device.line_length]
        || journal.acked_client_seq() != base.acked_client_seq
        || capture_prefix_hash(dir, intent.journal_len)? != base.journal_sha256
    {
        return Err("page capture baseline or journal prefix changed".into());
    }
    let start = base.next_client_seq.ok_or("capture sequence exhausted")?;
    let raw = fs::read(dir.join(CHECKPOINT_FILE)).map_err(|e| e.to_string())?;
    if sha256_hex(&raw) != base.checkpoint_sha256 {
        return Err("page capture checkpoint changed".into());
    }
    let record: DurableCheckpoint = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if record.through != base.through {
        return Err("page capture cursor changed".into());
    }
    let confirmed = confirmed_from_checkpoint(dir, journal, &record)?;
    let mut baseline = projection_snapshot(
        journal
            .project_before(&confirmed, record.through, start)?
            .state,
    )?;
    if snapshot_hash(&baseline)? != base.target_sha256 {
        return Err("page capture projection does not match original baseline".into());
    }
    let original = capture_page(&mut baseline, &intent)?.strokes.clone();
    if original.len() != intent.stroke_count {
        return Err("page capture baseline stroke count changed".into());
    }
    let mut last = None;
    for op in journal
        .pending()
        .iter()
        .filter(|op| op.envelope.client_seq >= start)
    {
        match &op.envelope.operation {
            SyncOperationV2::Legacy {
                operation:
                    SyncOperationV1::AddStroke {
                        notebook_id,
                        page_id,
                        ..
                    }
                    | SyncOperationV1::DeleteStrokeLineage {
                        notebook_id,
                        page_id,
                        ..
                    }
                    | SyncOperationV1::ReplaceStrokeLineages {
                        notebook_id,
                        page_id,
                        ..
                    },
            } if *notebook_id == intent.notebook_id && *page_id == intent.page_id => {}
            _ => return Err("unexpected operation during page capture".into()),
        }
        last = Some(op.envelope.client_seq);
    }
    let mut target = projection_snapshot(journal.project(&confirmed, record.through)?.state)?;
    let target_hash = snapshot_hash(&target)?;
    let final_strokes = capture_page(&mut target, &intent)?.strokes.clone();
    capture_page(&mut target, &intent)?.strokes = original.clone();
    if snapshot_hash(&target)? != base.target_sha256 {
        return Err("page capture target changed outside captured strokes".into());
    }
    let identity = crate::sync_local::read_identity(root)?.ok_or("missing library identity")?;
    if identity.notebook_id(&intent.notebook_local) != Some(intent.notebook_id)
        || identity.page_id(&intent.notebook_local, &intent.page_local) != Some(intent.page_id)
    {
        return Err("page capture identity binding changed".into());
    }
    let mut actual = crate::sync_local::build_snapshot_v2_read_only(root, &identity)?;
    let actual_strokes =
        std::mem::replace(&mut capture_page(&mut actual, &intent)?.strokes, original);
    if snapshot_hash(&actual)? != base.target_sha256 {
        return Err("page capture contains unrelated local changes".into());
    }
    let matches_last = if let Some(last) = last {
        let mut previous = projection_snapshot(
            journal
                .project_before(&confirmed, record.through, last)?
                .state,
        )?;
        capture_page(&mut previous, &intent)?.strokes == actual_strokes
    } else {
        false
    };
    let mut next = base.clone();
    next.target_sha256 = target_hash;
    next.journal_sha256 = journal_hash(dir)?;
    next.next_client_seq = journal.next_client_seq();
    next.finished = false;
    let prior = read_apply(dir)?.ok_or("missing page capture apply baseline")?;
    let mut completed = next.clone();
    completed.finished = true;
    if prior != *base && prior != next && prior != completed {
        return Err("page capture apply marker changed".into());
    }
    if prior == *base && actual_strokes != final_strokes && !matches_last {
        return Err("page capture local strokes do not match the final or preceding state".into());
    }
    if prior == completed && actual_strokes != final_strokes {
        return Err("completed page capture no longer matches its target".into());
    }
    let nb_dir = root.join("notebooks").join(&intent.notebook_local);
    crate::sync_verified::permit_sync_mutations(|| {
        load_existing_page(&nb_dir, &intent.page_local).map(|_| ())
    })?;
    write_json(dir, VERSIONED_APPLY_FILE, &next)?;
    sync_directory(dir)?;
    apply_locked(root, dir, device, None, &no_hook, journal)?;
    fs::remove_file(dir.join(CAPTURE_FILE)).map_err(|e| e.to_string())?;
    sync_directory(dir)
}

pub struct VersionedPageCapture {
    root: PathBuf,
    dir: PathBuf,
    device: DeviceGeometry,
    journal: VersionedJournal,
    store: FsPageStore,
    notebook_id: NotebookId,
    page_id: PageId,
    used: BTreeSet<StrokeId>,
    pressure_supported: bool,
    replace_supported: bool,
    background_supported: bool,
    model: VisibleModel,
    faulted: bool,
}

impl VersionedPageCapture {
    pub fn open(
        root: &Path,
        dir: &Path,
        device: DeviceGeometry,
        notebook_local: &str,
        page_local: &str,
    ) -> Result<Self, String> {
        Self::open_loaded(root, dir, device, notebook_local, page_local).map(|(capture, _)| capture)
    }

    pub fn open_loaded(
        root: &Path,
        dir: &Path,
        device: DeviceGeometry,
        notebook_local: &str,
        page_local: &str,
    ) -> Result<(Self, LoadedPage), String> {
        let journal = open_migrated(root, dir)?;
        resume_apply(root, dir, device, None, &journal)?;
        apply_locked(root, dir, device, None, &no_hook, &journal)?;
        let raw = fs::read(dir.join(CHECKPOINT_FILE)).map_err(|e| e.to_string())?;
        let record: DurableCheckpoint = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if record.snapshot_version != 2 {
            return Err("page capture requires confirmed V2 activation".into());
        }
        let cached: CachedAuthoring = read_json(&dir.join(AUTHORING_FILE))?;
        if !capabilities_bound(&cached, &record, &raw) || !cached.accept_nested_folders {
            return Err("page capture requires matching enabled capabilities".into());
        }
        let confirmed = confirmed_from_checkpoint(dir, &journal, &record)?;
        let ProjectionState::V2(projected) = journal.project(&confirmed, record.through)?.state
        else {
            return Err("page capture requires V2 projection".into());
        };
        let mut used = projected.history().known_roots.clone();
        used.extend(projected.history().deleted_strokes.iter().copied());
        let snapshot = projected.snapshot().map_err(|e| e.to_string())?;
        used.extend(
            snapshot
                .notebooks
                .iter()
                .flat_map(|n| &n.pages)
                .flat_map(|p| &p.strokes)
                .map(|s| s.stroke_id),
        );
        let identity = crate::sync_local::read_identity(root)?.ok_or("missing library identity")?;
        let notebook_id = identity
            .notebook_id(notebook_local)
            .ok_or("unbound capture notebook")?;
        let page_id = identity
            .page_id(notebook_local, page_local)
            .ok_or("unbound capture page")?;
        let page = snapshot
            .notebooks
            .iter()
            .find(|n| n.notebook_id == notebook_id)
            .and_then(|n| n.pages.iter().find(|p| p.page_id == page_id))
            .ok_or("capture page missing from verified projection")?;
        let stroke_count = page.strokes.len();
        let pressure_supported = page.render.pressure.is_some();
        let baseline = read_apply(dir)?.ok_or("missing completed capture baseline")?;
        if !baseline.finished || baseline.next_client_seq.is_none() {
            return Err("page capture baseline is incomplete or exhausted".into());
        }
        let nb_dir = root.join("notebooks").join(notebook_local);
        let (store, loaded) = crate::sync_verified::permit_sync_mutations(|| {
            load_existing_page(&nb_dir, page_local)
        })?;
        let model = VisibleModel {
            strokes: loaded.strokes.clone(),
            root_of: loaded.root_of.clone(),
            known_ids: store.ids_ever_used().clone(),
        };
        for local in store.ids_ever_used() {
            used.insert(crate::sync_local::kindle_global_stroke_id(page_id, local)?);
        }
        let intent = CaptureIntent {
            v: 1,
            baseline,
            journal_len: fs::metadata(dir.join(OUTBOX_FILE))
                .map_err(|e| e.to_string())?
                .len(),
            notebook_id,
            page_id,
            notebook_local: notebook_local.to_owned(),
            page_local: page_local.to_owned(),
            stroke_count,
        };
        write_json(dir, CAPTURE_FILE, &intent)?;
        sync_directory(dir)?;
        Ok((
            Self {
                root: root.to_path_buf(),
                dir: dir.to_path_buf(),
                device,
                journal,
                store,
                notebook_id,
                page_id,
                used,
                pressure_supported,
                replace_supported: cached.accept_replace_stroke_lineages,
                background_supported: cached.accept_set_page_background,
                model,
                faulted: false,
            },
            loaded,
        ))
    }

    pub fn accepts_background(&self) -> bool {
        !self.faulted && self.background_supported
    }

    pub fn context(&self) -> (PathBuf, PathBuf, DeviceGeometry) {
        (self.root.clone(), self.dir.clone(), self.device)
    }

    pub fn append_stroke(
        &mut self,
        operation_id: OperationId,
        stroke: &Stroke,
    ) -> Result<(), String> {
        self.append_with_hook(operation_id, stroke, &no_hook)
            .map(|_| ())
    }

    fn append_with_hook(
        &mut self,
        operation_id: OperationId,
        stroke: &Stroke,
        hook: Hook<'_>,
    ) -> Result<PersistTiming, String> {
        if self.faulted {
            return Err("page capture must be reopened for recovery".into());
        }
        if !stroke.finished {
            return Err("cannot capture an unfinished stroke".into());
        }
        let id = crate::sync_local::kindle_global_stroke_id(self.page_id, stroke.id.as_str())?;
        if self.used.contains(&id) {
            return Err("capture stroke identity already used".into());
        }
        let style = match stroke.brush.as_deref() {
            None | Some(STYLE_LEGACY_FIXED_V1) => StrokeStyle::LegacyFixedV1,
            Some(STYLE_PRESSURE_WIDTH_V1) if self.pressure_supported => {
                StrokeStyle::PressureWidthV1
            }
            _ => return Err("unsupported capture stroke style".into()),
        };
        stroke_record_line(stroke)?;
        let epoch = self.journal.epoch();
        let envelope = SyncEnvelopeV2 {
            v: 2,
            operation_id,
            library_id: epoch.library_id,
            replica_id: epoch.replica_id,
            client_seq: self
                .journal
                .next_client_seq()
                .ok_or("capture sequence exhausted")?,
            operation: SyncOperationV2::Legacy {
                operation: SyncOperationV1::AddStroke {
                    notebook_id: self.notebook_id,
                    page_id: self.page_id,
                    stroke: SyncStroke {
                        stroke_id: id,
                        root_id: id,
                        style,
                        points: stroke
                            .points
                            .iter()
                            .map(|p| SyncPoint::new(p.x, p.y, p.pressure))
                            .collect(),
                    },
                },
            },
        };
        let bytes = envelope.to_canonical_bytes().map_err(|e| e.to_string())?;
        if bytes.len() + 16 > MAX_BATCH_BYTES {
            return Err("captured stroke exceeds upload byte limit".into());
        }
        self.faulted = true;
        let start = std::time::Instant::now();
        self.journal.append_operation(&bytes, false)?;
        let journal_us = start.elapsed().as_micros() as u64;
        hook("after_capture_journal")?;
        let mut timing = crate::sync_verified::permit_sync_mutations(|| {
            self.store.append_committed_stroke(stroke)
        })?;
        hook("after_capture_local")?;
        timing.fsync_us = timing.fsync_us.saturating_add(journal_us);
        self.used.insert(id);
        let local = stroke.id.as_str().to_owned();
        self.model.known_ids.insert(local.clone());
        self.model.root_of.insert(local.clone(), local);
        let mut native = stroke.clone();
        if native.brush.as_deref() == Some(STYLE_LEGACY_FIXED_V1) {
            native.brush = None;
        }
        self.model.strokes.push(native);
        self.faulted = false;
        Ok(timing)
    }

    fn canonical_strokes(&self, model: &VisibleModel) -> Result<Vec<SyncStroke>, String> {
        model
            .strokes
            .iter()
            .map(|stroke| {
                let local = stroke.id.as_str();
                let root = model
                    .root_of
                    .get(local)
                    .map(String::as_str)
                    .unwrap_or(local);
                let style = match stroke.brush.as_deref() {
                    None | Some(STYLE_LEGACY_FIXED_V1) => StrokeStyle::LegacyFixedV1,
                    Some(STYLE_PRESSURE_WIDTH_V1) if self.pressure_supported => {
                        StrokeStyle::PressureWidthV1
                    }
                    _ => return Err("unsupported capture stroke style".into()),
                };
                Ok(SyncStroke {
                    stroke_id: crate::sync_local::kindle_global_stroke_id(self.page_id, local)?,
                    root_id: crate::sync_local::kindle_global_stroke_id(self.page_id, root)?,
                    style,
                    points: stroke
                        .points
                        .iter()
                        .map(|p| SyncPoint::new(p.x, p.y, p.pressure))
                        .collect(),
                })
            })
            .collect()
    }

    fn replace_with_hook(
        &mut self,
        replacements: &[PersistedReplacementV2],
        hook: Hook<'_>,
    ) -> Result<PersistTiming, String> {
        if self.faulted {
            return Err("page capture must be reopened for recovery".into());
        }
        let prepared = prepare_replace_strokes(&self.model, replacements)?;
        let candidate = VisibleModel {
            strokes: prepared.strokes,
            root_of: prepared.root_of,
            known_ids: prepared.known_ids,
        };
        let before = self.canonical_strokes(&self.model)?;
        let after = self.canonical_strokes(&candidate)?;
        if before == after {
            return Err("stroke replacement does not change canonical state".into());
        }
        let mut roots = BTreeSet::new();
        for replacement in replacements {
            let root = self
                .model
                .root_of
                .get(&replacement.target_stroke_id)
                .map(String::as_str)
                .unwrap_or(&replacement.target_stroke_id);
            roots.insert(crate::sync_local::kindle_global_stroke_id(
                self.page_id,
                root,
            )?);
        }
        let changes: Vec<_> = roots
            .into_iter()
            .filter_map(|root_id| {
                let expected: Vec<_> = before
                    .iter()
                    .filter(|s| s.root_id == root_id)
                    .cloned()
                    .collect();
                let next: Vec<_> = after
                    .iter()
                    .filter(|s| s.root_id == root_id)
                    .cloned()
                    .collect();
                (expected != next).then_some(LineageReplacement {
                    root_id,
                    expected,
                    after: next,
                })
            })
            .collect();
        let operation = if changes.len() == 1 && changes[0].after.is_empty() {
            SyncOperationV1::DeleteStrokeLineage {
                notebook_id: self.notebook_id,
                page_id: self.page_id,
                root_id: changes[0].root_id,
            }
        } else {
            if !self.replace_supported {
                return Err("verified head does not accept stroke lineage replacement".into());
            }
            SyncOperationV1::ReplaceStrokeLineages {
                notebook_id: self.notebook_id,
                page_id: self.page_id,
                replacements: changes,
            }
        };
        let raw = fs::read(self.dir.join(CHECKPOINT_FILE)).map_err(|e| e.to_string())?;
        let record: DurableCheckpoint = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let confirmed = confirmed_from_checkpoint(&self.dir, &self.journal, &record)?;
        let ProjectionState::V2(projected) =
            self.journal.project(&confirmed, record.through)?.state
        else {
            return Err("page capture requires V2 projection".into());
        };
        let epoch = self.journal.epoch();
        let envelope = SyncEnvelopeV2 {
            v: 2,
            operation_id: OperationId::from_uuid(uuid::Uuid::now_v7())
                .map_err(|e| e.to_string())?,
            library_id: epoch.library_id,
            replica_id: epoch.replica_id,
            client_seq: self
                .journal
                .next_client_seq()
                .ok_or("capture sequence exhausted")?,
            operation: SyncOperationV2::Legacy { operation },
        };
        let bytes = envelope.to_canonical_bytes().map_err(|e| e.to_string())?;
        if bytes.len() + 16 > MAX_BATCH_BYTES {
            return Err("captured replacement exceeds upload byte limit".into());
        }
        let page_strokes = |snapshot: SyncSnapshotV2| -> Result<Vec<SyncStroke>, String> {
            snapshot
                .notebooks
                .into_iter()
                .find(|n| n.notebook_id == self.notebook_id)
                .and_then(|n| n.pages.into_iter().find(|p| p.page_id == self.page_id))
                .map(|p| p.strokes)
                .ok_or_else(|| "capture page missing from projection".into())
        };
        if page_strokes(projected.snapshot().map_err(|e| e.to_string())?)? != before {
            return Err("native stroke model differs from canonical projection".into());
        }
        let (next, _) = projected.apply(&envelope).map_err(|e| e.to_string())?;
        if page_strokes(next.snapshot().map_err(|e| e.to_string())?)? != after {
            return Err("native replacement differs from canonical lineage ordering".into());
        }
        self.faulted = true;
        let start = std::time::Instant::now();
        self.journal.append_operation(&bytes, false)?;
        let journal_us = start.elapsed().as_micros() as u64;
        hook("after_capture_journal")?;
        let mut timing = crate::sync_verified::permit_sync_mutations(|| {
            self.store.append_replace_strokes(replacements)
        })?;
        hook("after_capture_local")?;
        timing.fsync_us = timing.fsync_us.saturating_add(journal_us);
        self.used
            .extend(after.iter().map(|stroke| stroke.stroke_id));
        self.model = candidate;
        self.faulted = false;
        Ok(timing)
    }

    pub fn finish(self) -> Result<(), String> {
        let Self {
            root,
            dir,
            device,
            journal,
            store,
            faulted,
            ..
        } = self;
        drop(store);
        if faulted {
            return Err("page capture requires reopening for recovery".into());
        }
        recover_capture(&root, &dir, device, &journal)
    }
}

impl PageStore for VersionedPageCapture {
    fn append_committed_stroke(&mut self, stroke: &Stroke) -> Result<PersistTiming, String> {
        let operation_id =
            OperationId::from_uuid(uuid::Uuid::now_v7()).map_err(|e| e.to_string())?;
        self.append_with_hook(operation_id, stroke, &no_hook)
    }

    fn append_delete_stroke(
        &mut self,
        stroke: &notebook_core::StrokeId,
    ) -> Result<PersistTiming, String> {
        self.replace_with_hook(
            &[PersistedReplacementV2 {
                target_stroke_id: stroke.as_str().to_owned(),
                fragments: Vec::new(),
            }],
            &no_hook,
        )
    }

    fn append_replace_strokes(
        &mut self,
        replacements: &[PersistedReplacementV2],
    ) -> Result<PersistTiming, String> {
        self.replace_with_hook(replacements, &no_hook)
    }

    fn is_writable(&self) -> bool {
        !self.faulted && self.store.is_writable()
    }

    fn stroke_count(&self) -> usize {
        self.store.stroke_count()
    }

    fn has_authored_history(&self) -> bool {
        self.store.has_authored_history()
    }
}

pub fn author_bound_page_edit(
    store: &mut crate::store::RuntimeStore,
    operation: SyncOperationV1,
) -> Result<OfflineAuthorResult, String> {
    let crate::store::RuntimeStore::Versioned(capture) = &*store else {
        return Err("page edit requires a bound versioned capture".into());
    };
    match &operation {
        SyncOperationV1::SetPageBackground { notebook_id, .. }
            if *notebook_id == capture.notebook_id && capture.accepts_background() => {}
        SyncOperationV1::AddPageLink {
            notebook_id,
            page_id,
            ..
        }
        | SyncOperationV1::DeletePageLink {
            notebook_id,
            page_id,
            ..
        } if *notebook_id == capture.notebook_id && *page_id == capture.page_id => {}
        _ => return Err("page edit is not admitted by this capture".into()),
    }
    let (root, dir, device) = capture.context();
    let id = OperationId::from_uuid(uuid::Uuid::now_v7()).map_err(|e| e.to_string())?;
    store.finish_versioned()?;
    author_offline(
        &root,
        &dir,
        device,
        id,
        SyncOperationV2::Legacy { operation },
    )
}

pub enum VersionedPageAction {
    Existing(String),
    Insert(String),
    Delete,
    Move(crate::notebook::MovePageDirection),
}

pub struct PageTransition {
    pub page_local: String,
    pub created: bool,
    pub deleted: bool,
}

pub fn transition_page(
    store: &mut crate::store::RuntimeStore,
    manifest: &mut crate::notebook::PersistedNotebookManifestV1,
    from: &str,
    action: VersionedPageAction,
) -> Result<Option<PageTransition>, String> {
    use sync_protocol::{PageId, PageSpec};

    let (root, dir, device) = store
        .versioned_context()
        .ok_or("missing versioned capture context")?;
    let data_dir = root.join("notebooks").join(&manifest.notebook_id);
    let identity = crate::sync_local::read_identity(&root)?.ok_or("missing library identity")?;
    let notebook = &manifest.notebook_id;
    let notebook_id = identity
        .notebook_id(notebook)
        .ok_or("missing notebook binding")?;
    let page_id = identity
        .page_id(notebook, from)
        .ok_or("missing page binding")?;
    let crate::store::RuntimeStore::Versioned(capture) = &*store else {
        return Err("missing versioned page capture".into());
    };
    if capture.notebook_id != notebook_id || capture.page_id != page_id {
        return Err("page transition does not match bound capture".into());
    }
    let (target, operation) = match action {
        VersionedPageAction::Existing(local) => {
            if !manifest.page_ids.contains(&local) || local == from {
                return Ok(None);
            }
            (
                identity
                    .page_id(notebook, &local)
                    .ok_or("missing target binding")?,
                None,
            )
        }
        VersionedPageAction::Insert(template) => {
            let template = identity
                .page_id(notebook, &template)
                .ok_or("missing template binding")?;
            let snapshot = crate::sync_local::build_snapshot_v2_read_only(&root, &identity)?;
            let template = snapshot
                .notebooks
                .iter()
                .find(|n| n.notebook_id == notebook_id)
                .and_then(|n| n.pages.iter().find(|p| p.page_id == template))
                .ok_or("missing canonical page template")?;
            let id = PageId::from_uuid(uuid::Uuid::now_v7()).map_err(|e| e.to_string())?;
            (
                id,
                Some(SyncOperationV1::CreatePage {
                    notebook_id,
                    page: PageSpec {
                        page_id: id,
                        background: template.background.clone(),
                        render: template.render.clone(),
                    },
                    after_page_id: Some(page_id),
                }),
            )
        }
        VersionedPageAction::Delete => {
            let Ok(successor) = crate::notebook::successor_after_delete(manifest, from) else {
                return Ok(None);
            };
            let target = identity
                .page_id(notebook, &successor)
                .ok_or("missing successor binding")?;
            (
                target,
                Some(SyncOperationV1::DeletePage {
                    notebook_id,
                    page_id,
                }),
            )
        }
        VersionedPageAction::Move(direction) => {
            let Ok((planned, _, to)) = crate::notebook::plan_move_page(manifest, from, direction)
            else {
                return Ok(None);
            };
            let after_page_id = to
                .checked_sub(1)
                .map(|i| {
                    identity
                        .page_id(notebook, &planned.page_ids[i])
                        .ok_or("missing anchor binding")
                })
                .transpose()?;
            (
                page_id,
                Some(SyncOperationV1::MovePage {
                    notebook_id,
                    page_id,
                    after_page_id,
                }),
            )
        }
    };
    store.finish_versioned()?;
    let mut created = false;
    let mut deleted = false;
    if let Some(operation) = operation {
        let id = OperationId::from_uuid(uuid::Uuid::now_v7()).map_err(|e| e.to_string())?;
        created = matches!(&operation, SyncOperationV1::CreatePage { .. });
        deleted = matches!(&operation, SyncOperationV1::DeletePage { .. });
        match author_offline(
            &root,
            &dir,
            device,
            id,
            SyncOperationV2::Legacy { operation },
        )? {
            OfflineAuthorResult::Materialized | OfflineAuthorResult::AlreadyJournaled => {}
            OfflineAuthorResult::JournaledNeedsRecovery(e) => return Err(e),
        }
    }
    let identity = crate::sync_local::read_identity(&root)?.ok_or("missing updated identity")?;
    *manifest = crate::library::read_notebook_manifest_read_only(&data_dir)?;
    let local = manifest
        .page_ids
        .iter()
        .find(|local| identity.page_id(&manifest.notebook_id, local) == Some(target))
        .cloned()
        .ok_or("versioned target page not materialized")?;
    Ok(Some(PageTransition {
        page_local: local,
        created,
        deleted,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use sync_engine::testkit::{fd, genesis, library, replica, Author};
    use sync_engine::{LibraryState, LibraryStateV2};

    use super::*;
    use crate::sync_outbound::{tests::tmp, versioned_journal::VERSIONED_EPOCH, STATE_FILE};

    struct Fixture {
        dir: PathBuf,
        epoch: SyncStateV1,
        genesis: Vec<u8>,
        env: SyncEnvelopeV2,
        snapshot_hash: Sha256Hex,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tmp("versioned-checkpoint");
            fs::create_dir_all(&dir).unwrap();
            let snapshot = genesis();
            let genesis = snapshot.to_canonical_bytes().unwrap();
            let epoch = SyncStateV1 {
                v: VERSIONED_EPOCH,
                library_id: library(),
                replica_id: replica(1),
                genesis_sha256: sha256_hex(&genesis),
                genesis_uploaded: true,
                acked_client_seq: 0,
                next_client_seq: 1,
                server_base_url: None,
                server_cursor: 0,
                server_id: None,
            };
            write_json(&dir, STATE_FILE, &epoch).unwrap();
            let mut author = Author::new(replica(1));
            let mut env = SyncEnvelopeV2::from_v1(author.env(SyncOperationV1::CreateFolder {
                folder_id: fd(1),
                title: "Parent".into(),
            }))
            .unwrap();
            env.operation = SyncOperationV2::CreateNestedFolder {
                folder_id: fd(1),
                title: "Parent".into(),
                parent_folder_id: None,
            };
            let state = LibraryStateV2::from_v1(LibraryState::genesis(snapshot).unwrap())
                .unwrap()
                .apply(&env)
                .unwrap()
                .0;
            let snapshot_hash =
                sha256_hex(&state.snapshot().unwrap().to_canonical_bytes().unwrap());
            Self {
                dir,
                epoch,
                genesis,
                env,
                snapshot_hash,
            }
        }

        fn replay(&self, through: u64, bad_cursor: bool) -> Result<Verified, String> {
            let id = self.epoch.library_id;
            let root = format!("/v1/libraries/{id}");
            let hash = &self.epoch.genesis_sha256;
            let snapshot_hash = if through == 0 {
                hash
            } else {
                &self.snapshot_hash
            };
            let version = if through == 0 { 1 } else { 2 };
            let raw = std::str::from_utf8(&self.genesis).unwrap();
            let envelope = self.env.to_canonical_bytes().unwrap();
            let envelope = std::str::from_utf8(&envelope).unwrap();
            fetch(&self.epoch, |path, _| {
                let bytes = if path == format!("{root}?protocol=2") {
                    serde_json::to_vec(&serde_json::json!({
                        "library_id": id, "genesis_sha256": hash,
                        "head_server_seq": through, "snapshot_sha256": snapshot_hash,
                        "protocol_version": 2, "snapshot_version": version,
                        "nested_folders_active": version == 2,
                        "accept_nested_folders": true, "accept_set_page_background": false,
                        "accept_replace_stroke_lineages": false
                    }))
                    .unwrap()
                } else if path == format!("{root}/genesis?protocol=2") {
                    format!(r#"{{"library_id":"{id}","genesis_sha256":"{hash}","snapshot":{raw}}}"#)
                        .into_bytes()
                } else if path == format!("{root}/operations?protocol=2&after=0&limit=1") {
                    let next = u64::from(!bad_cursor);
                    format!(
                        r#"{{"library_id":"{id}","head_server_seq":2,"operations":[{{"server_seq":1,"envelope":{envelope}}}],"next_after":{next}}}"#
                    )
                    .into_bytes()
                } else {
                    return Err("unexpected path".into());
                };
                Ok(bytes)
            })
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn verified_lost_ack_recovery_and_checkpoint_retry_survive_restart() {
        let f = Fixture::new();
        let mut journal = VersionedJournal::initialize(&f.dir).unwrap();
        let flat = publish(&f.dir, &mut journal, f.replay(0, false).unwrap()).unwrap();
        assert_eq!(flat.through, 0);
        let bytes = f.env.to_canonical_bytes().unwrap();
        journal.append_operation(&bytes, false).unwrap();
        let caught = publish(&f.dir, &mut journal, f.replay(1, false).unwrap()).unwrap();
        assert_eq!(caught.through, 1);
        assert_eq!(caught.projection.state.version(), 2);
        assert!(journal.pending().is_empty());
        assert_eq!(journal.accepted()[0].op.bytes, bytes);
        let durable = fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap();
        drop(journal);
        let mut journal = VersionedJournal::open(&f.dir).unwrap();
        assert_eq!(journal.acked_client_seq(), 1);
        publish(&f.dir, &mut journal, f.replay(1, false).unwrap()).unwrap();
        assert_eq!(fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap(), durable);
        assert!(publish(&f.dir, &mut journal, f.replay(0, false).unwrap()).is_err());
        assert_eq!(fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap(), durable);
    }

    #[test]
    fn wrong_receipt_and_malformed_tail_do_not_publish() {
        let f = Fixture::new();
        let mut journal = VersionedJournal::initialize(&f.dir).unwrap();
        let mut other = f.env.clone();
        other.operation = SyncOperationV2::CreateNestedFolder {
            folder_id: fd(2),
            title: "Other".into(),
            parent_folder_id: None,
        };
        let bytes = other.to_canonical_bytes().unwrap();
        journal.append_operation(&bytes, false).unwrap();
        assert!(f.replay(1, true).is_err());
        assert!(publish(&f.dir, &mut journal, f.replay(1, false).unwrap()).is_err());
        assert_eq!(journal.pending()[0].bytes, bytes);
        assert_eq!(journal.acked_client_seq(), 0);
        assert!(!f.dir.join(CHECKPOINT_FILE).exists());
    }

    #[test]
    fn unknown_receipt_refuses_and_preserves_epoch() {
        let f = Fixture::new();
        let mut journal = VersionedJournal::initialize(&f.dir).unwrap();
        assert!(publish(&f.dir, &mut journal, f.replay(1, false).unwrap()).is_err());
        assert!(!f.dir.join(CHECKPOINT_FILE).exists());
        let epoch: SyncStateV1 = read_json(&f.dir.join(STATE_FILE)).unwrap();
        assert_eq!(epoch, f.epoch);
    }

    struct ApplyFixture {
        root: PathBuf,
        dir: PathBuf,
        epoch: SyncStateV1,
        flat: SyncSnapshotV1,
    }

    impl ApplyFixture {
        fn new() -> Self {
            Self::with_server(None)
        }

        fn with_server(server: Option<&crate::sync_outbound::tests::Server>) -> Self {
            use crate::folders::FolderStore;
            use crate::sync_outbound::{
                initial_base_store, nested_migration::migrate_drained_epoch,
                nested_migration::VerifiedFlatHead, tests::env, HISTORY_FILE, INBOX_FILE,
                SYNC_STATE_VERSION,
            };

            let e = env("versioned-apply");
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
            let flat = crate::sync_local::build_snapshot(&e.lib, &identity).unwrap();
            let raw = flat.to_canonical_bytes().unwrap();
            let hash = sha256_hex(&raw);
            let epoch = SyncStateV1 {
                v: SYNC_STATE_VERSION,
                library_id: identity.library_id,
                replica_id: replica.replica_id,
                genesis_sha256: hash.clone(),
                genesis_uploaded: true,
                acked_client_seq: 0,
                next_client_seq: 1,
                server_base_url: Some(
                    server.map_or_else(|| "http://127.0.0.1:1".into(), |s| s.url()),
                ),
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
            let state = LibraryState::genesis(flat.clone()).unwrap();
            drop(initial_base_store(&e.sync, state, 0).unwrap());
            for name in [OUTBOX_FILE, HISTORY_FILE, INBOX_FILE] {
                write_atomic(&e.sync, name, b"").unwrap();
            }
            write_json(&e.sync, STATE_FILE, &epoch).unwrap();
            let epoch = if let Some(server) = server {
                server.handle.store.bootstrap(&raw).unwrap();
                let cfg = SyncConfigV1 {
                    v: 1,
                    server_base_url: server.url(),
                    token: server.token.clone(),
                    debug_drop_first_ack: false,
                    debug_crash_point: None,
                    server_id: None,
                };
                migrate_verified(&e.lib, &e.sync, &cfg).unwrap()
            } else {
                migrate_drained_epoch(&e.lib, &e.sync, &head).unwrap()
            };
            Self {
                root: e.lib,
                dir: e.sync,
                epoch,
                flat,
            }
        }

        fn device(&self) -> DeviceGeometry {
            DeviceGeometry {
                width: 200,
                height: 160,
                line_length: 208,
            }
        }

        fn stage(&self) -> SyncSnapshotV2 {
            let raw = self.flat.to_canonical_bytes().unwrap();
            let parent = self.flat.folders[0].folder_id;
            let mut remote = Author::new(replica(2));
            remote.library = self.epoch.library_id;
            let mut env = SyncEnvelopeV2::from_v1(remote.env(SyncOperationV1::CreateFolder {
                folder_id: fd(2),
                title: "Remote child".into(),
            }))
            .unwrap();
            env.operation = SyncOperationV2::CreateNestedFolder {
                folder_id: fd(2),
                title: "Remote child".into(),
                parent_folder_id: Some(parent),
            };
            let confirmed =
                LibraryStateV2::from_v1(LibraryState::genesis(self.flat.clone()).unwrap())
                    .unwrap()
                    .apply(&env)
                    .unwrap()
                    .0;
            let snapshot = confirmed.snapshot().unwrap();
            let head = ConfirmedHead {
                library_id: self.epoch.library_id,
                genesis_sha256: sha256_hex(&raw),
                through_server_seq: 1,
                snapshot_version: 2,
                snapshot_sha256: sha256_hex(&snapshot.to_canonical_bytes().unwrap()),
            };
            let checkpoint = ConfirmedReplay::new(head, &raw)
                .unwrap()
                .advance(1, &env.to_canonical_bytes().unwrap())
                .unwrap()
                .finish_resumable()
                .unwrap();
            let mut journal = VersionedJournal::open(&self.dir).unwrap();
            let mut local = Author::new(self.epoch.replica_id);
            local.library = self.epoch.library_id;
            let local = SyncEnvelopeV2::from_v1(local.env(SyncOperationV1::RenameFolder {
                folder_id: parent,
                title: "Local parent".into(),
            }))
            .unwrap();
            journal
                .append_operation(&local.to_canonical_bytes().unwrap(), false)
                .unwrap();
            let result = publish(
                &self.dir,
                &mut journal,
                Verified {
                    checkpoint,
                    receipts: Vec::new(),
                    accept_nested_folders: true,
                    accept_set_page_background: false,
                    accept_replace_stroke_lineages: false,
                },
            )
            .unwrap();
            let ProjectionState::V2(state) = result.projection.state else {
                panic!("expected nested projection");
            };
            state.snapshot().unwrap()
        }

        fn cfg(&self) -> SyncConfigV1 {
            SyncConfigV1 {
                v: 1,
                server_base_url: self.epoch.server_base_url.clone().unwrap(),
                token: "test".into(),
                debug_drop_first_ack: false,
                debug_crash_point: None,
                server_id: self.epoch.server_id,
            }
        }

        fn actual(&self) -> SyncSnapshotV2 {
            let identity = crate::sync_local::read_identity(&self.root)
                .unwrap()
                .unwrap();
            crate::sync_local::build_snapshot_v2_read_only(&self.root, &identity).unwrap()
        }
    }

    impl Drop for ApplyFixture {
        fn drop(&mut self) {
            crate::sync_verified::clear_registry_for(&self.root);
            let _ = fs::remove_dir_all(self.root.parent().unwrap());
        }
    }

    #[test]
    fn apply_resumes_exact_target_at_all_publication_boundaries() {
        for point in [
            "after_versioned_apply_intent",
            "after_folders",
            "before_versioned_apply_finish",
        ] {
            let f = ApplyFixture::new();
            let target = f.stage();
            let original_journal = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
            let fail = |at: &str| {
                if at == point {
                    Err("interrupted".into())
                } else {
                    Ok(())
                }
            };
            assert!(apply_with_hook(&f.root, &f.dir, f.device(), None, &fail).is_err());
            assert!(!read_apply(&f.dir).unwrap().unwrap().finished);
            assert!(catch_up(&f.root, &f.dir, &f.cfg())
                .err()
                .unwrap()
                .contains("resume versioned materialization"));
            assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
            apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
            assert_eq!(f.actual(), target);
            assert!(read_apply(&f.dir).unwrap().unwrap().finished);
            assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), original_journal);
            assert!(!apply_checkpoint(&f.root, &f.dir, f.device(), None)
                .unwrap()
                .changed());
            assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
        }
    }

    #[test]
    fn interrupted_apply_refuses_changed_checkpoint_bytes() {
        let f = ApplyFixture::new();
        let target = f.stage();
        let fail = |_: &str| Err("interrupted".into());
        assert!(apply_with_hook(&f.root, &f.dir, f.device(), None, &fail).is_err());
        let before = f.actual();
        let path = f.dir.join(CHECKPOINT_FILE);
        let original = fs::read(&path).unwrap();
        let mut changed = original.clone();
        changed.push(b' ');
        fs::write(&path, changed).unwrap();
        assert!(apply_checkpoint(&f.root, &f.dir, f.device(), None).is_err());
        assert_eq!(f.actual(), before);
        fs::write(&path, original).unwrap();
        apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
        assert_eq!(f.actual(), target);
    }

    #[test]
    fn new_apply_refuses_unjournaled_local_changes_before_intent() {
        let f = ApplyFixture::new();
        f.stage();
        let mut different = f.actual();
        different.folders[0].title = "Unjournaled title".into();
        let blobs = f.dir.join(BLOB_DIR);
        LocalMaterializer {
            library_root: &f.root,
            device: f.device(),
            blob_dir: &blobs,
            hook: &no_hook,
            scope: None,
        }
        .reconcile_v2(&different)
        .unwrap();
        assert!(apply_checkpoint(&f.root, &f.dir, f.device(), None).is_err());
        assert_eq!(f.actual(), different);
        assert!(read_apply(&f.dir).unwrap().is_none());
    }

    fn verified_with_local(
        f: &ApplyFixture,
        local: Option<&VersionedOp>,
        enabled: bool,
    ) -> Verified {
        let raw = f.flat.to_canonical_bytes().unwrap();
        let parent = f.flat.folders[0].folder_id;
        let mut remote = Author::new(replica(2));
        remote.library = f.epoch.library_id;
        let mut env = SyncEnvelopeV2::from_v1(remote.env(SyncOperationV1::CreateFolder {
            folder_id: fd(2),
            title: "Remote child".into(),
        }))
        .unwrap();
        env.operation = SyncOperationV2::CreateNestedFolder {
            folder_id: fd(2),
            title: "Remote child".into(),
            parent_folder_id: Some(parent),
        };
        let mut state = LibraryStateV2::from_v1(LibraryState::genesis(f.flat.clone()).unwrap())
            .unwrap()
            .apply(&env)
            .unwrap()
            .0;
        let mut receipts = Vec::new();
        if let Some(op) = local {
            state = state.apply(&op.envelope).unwrap().0;
            receipts.push(Receipt {
                client_seq: op.envelope.client_seq,
                server_seq: 2,
                operation_id: op.envelope.operation_id,
                envelope: String::from_utf8(op.bytes.clone()).unwrap(),
            });
        }
        let snapshot = state.snapshot().unwrap();
        let head = ConfirmedHead {
            library_id: f.epoch.library_id,
            genesis_sha256: sha256_hex(&raw),
            through_server_seq: if local.is_some() { 2 } else { 1 },
            snapshot_version: 2,
            snapshot_sha256: sha256_hex(&snapshot.to_canonical_bytes().unwrap()),
        };
        let mut replay = ConfirmedReplay::new(head, &raw)
            .unwrap()
            .advance(1, &env.to_canonical_bytes().unwrap())
            .unwrap();
        if let Some(op) = local {
            replay = replay.advance(2, &op.bytes).unwrap();
        }
        Verified {
            checkpoint: replay.finish_resumable().unwrap(),
            receipts,
            accept_nested_folders: enabled,
            accept_set_page_background: false,
            accept_replace_stroke_lineages: false,
        }
    }

    #[test]
    fn held_sync_recovers_lost_post_without_resending() {
        let f = ApplyFixture::new();
        let target = f.stage();
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let op = journal.pending()[0].clone();
        let result = synchronize_locked(
            &f.root,
            &f.dir,
            f.device(),
            None,
            &mut journal,
            |_| Ok(verified_with_local(&f, None, true)),
            |library, batch, body| {
                assert_eq!(library, f.epoch.library_id);
                assert_eq!(batch, std::slice::from_ref(&op));
                let mut exact = b"{\"envelopes\":[".to_vec();
                exact.extend_from_slice(&op.bytes);
                exact.extend_from_slice(b"]}");
                assert_eq!(body, exact);
                Err("lost POST response".into())
            },
        );
        assert!(result.is_err());
        assert_eq!(journal.pending()[0].bytes, op.bytes);
        assert_eq!(f.actual(), target);
        drop(journal);
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let report = synchronize_locked(
            &f.root,
            &f.dir,
            f.device(),
            None,
            &mut journal,
            |_| Ok(verified_with_local(&f, Some(&op), true)),
            |_, _, _| panic!("verified operation must not be resent"),
        )
        .unwrap();
        assert_eq!(report.through, 2);
        assert_eq!(report.pending, 0);
        assert_eq!(report.uploaded, 0);
        assert_eq!(journal.accepted()[0].op.bytes, op.bytes);
        assert_eq!(f.actual(), target);
    }

    #[test]
    fn held_sync_gate_and_missing_receipt_preserve_original_bytes() {
        let f = ApplyFixture::new();
        f.stage();
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let op = journal.pending()[0].clone();
        let report = synchronize_locked(
            &f.root,
            &f.dir,
            f.device(),
            None,
            &mut journal,
            |_| Ok(verified_with_local(&f, None, false)),
            |_, _, _| panic!("disabled gate must not upload"),
        )
        .unwrap();
        assert_eq!(report.pending, 1);
        assert!(!report.accept_nested_folders);
        assert!(synchronize_locked(
            &f.root,
            &f.dir,
            f.device(),
            None,
            &mut journal,
            |_| Ok(verified_with_local(&f, None, true)),
            |_, _, _| Ok(()),
        )
        .is_err());
        assert_eq!(journal.pending()[0].bytes, op.bytes);
        assert_eq!(journal.acked_client_seq(), 0);
        let sent = std::cell::Cell::new(false);
        let report = synchronize_locked(
            &f.root,
            &f.dir,
            f.device(),
            None,
            &mut journal,
            |_| {
                let local = sent.get().then_some(&op);
                Ok(verified_with_local(&f, local, true))
            },
            |_, _, _| {
                sent.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(report.uploaded, 1);
        assert_eq!(report.pending, 0);
    }

    #[test]
    fn held_folder_authoring_validates_before_allocating_and_materializes_after_journal() {
        let f = ApplyFixture::new();
        f.stage();
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let parent = f.flat.folders[0].folder_id;
        let operation = SyncOperationV2::CreateNestedFolder {
            folder_id: fd(3),
            title: "Local child".into(),
            parent_folder_id: Some(parent),
        };
        let id = Author::new(f.epoch.replica_id).op_id(2);
        assert!(author_folder_locked(
            &f.root,
            &f.dir,
            f.device(),
            None,
            &mut journal,
            verified_with_local(&f, None, false),
            id,
            operation.clone(),
        )
        .is_err());
        assert_eq!(journal.next_client_seq(), Some(2));
        assert_eq!(
            author_folder_locked(
                &f.root,
                &f.dir,
                f.device(),
                None,
                &mut journal,
                verified_with_local(&f, None, true),
                id,
                operation,
            )
            .unwrap(),
            FolderAuthorResult::Materialized
        );
        assert_eq!(journal.next_client_seq(), Some(3));
        assert_eq!(journal.pending()[1].envelope.operation_id, id);
        assert!(f.actual().folders.iter().any(|folder| {
            folder.folder_id == fd(3) && folder.parent_folder_id == Some(parent)
        }));
        assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
    }

    #[test]
    fn offline_ink_survives_interruption_and_exact_operation_retry() {
        use sync_engine::testkit::{line, sk};

        let f = ApplyFixture::new();
        let original = f.stage();
        let notebook = &original.notebooks[0];
        let page = &notebook.pages[0];
        let stroke = line(sk(99), sk(99), (1000.0, 2000.0), (3000.0, 2000.0), 5, true);
        let operation = SyncOperationV2::Legacy {
            operation: SyncOperationV1::AddStroke {
                notebook_id: notebook.notebook_id,
                page_id: page.page_id,
                stroke: stroke.clone(),
            },
        };
        let id = Author::new(f.epoch.replica_id).op_id(2);
        let fail = |point: &str| {
            if point == "after_offline_author_journal" {
                Err("interrupted".into())
            } else {
                Ok(())
            }
        };
        assert!(matches!(
            author_offline_with_hook(&f.root, &f.dir, f.device(), id, operation.clone(), &fail,)
                .unwrap(),
            OfflineAuthorResult::JournaledNeedsRecovery(_)
        ));
        assert_eq!(f.actual(), original);
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        assert_eq!(journal.next_client_seq(), Some(3));
        let bytes = journal.pending()[1].bytes.clone();
        drop(journal);
        assert_eq!(
            author_offline(&f.root, &f.dir, f.device(), id, operation).unwrap(),
            OfflineAuthorResult::AlreadyJournaled
        );
        let actual = f.actual();
        assert!(actual.notebooks[0].pages[0].strokes.contains(&stroke));
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        assert_eq!(journal.next_client_seq(), Some(3));
        assert_eq!(journal.pending()[1].bytes, bytes);
        drop(journal);
        let different = SyncOperationV2::Legacy {
            operation: SyncOperationV1::RenameNotebook {
                notebook_id: notebook.notebook_id,
                title: "Different".into(),
            },
        };
        assert!(author_offline(&f.root, &f.dir, f.device(), id, different).is_err());
        assert_eq!(f.actual(), actual);
        assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
    }

    #[test]
    fn offline_author_requires_matching_capabilities_and_refuses_gated_operations() {
        let f = ApplyFixture::new();
        let original = f.stage();
        let notebook = &original.notebooks[0];
        let operation = SyncOperationV2::Legacy {
            operation: SyncOperationV1::RenameNotebook {
                notebook_id: notebook.notebook_id,
                title: "Offline rename".into(),
            },
        };
        let id = Author::new(f.epoch.replica_id).op_id(2);
        let path = f.dir.join(AUTHORING_FILE);
        let saved = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(author_offline(&f.root, &f.dir, f.device(), id, operation.clone(),).is_err());
        let mut cached: CachedAuthoring = serde_json::from_slice(&saved).unwrap();
        cached.checkpoint_sha256 = sha256_hex(b"different checkpoint");
        write_json(&f.dir, AUTHORING_FILE, &cached).unwrap();
        assert!(author_offline(&f.root, &f.dir, f.device(), id, operation.clone(),).is_err());
        fs::write(&path, &saved).unwrap();
        let background = SyncOperationV2::Legacy {
            operation: SyncOperationV1::SetPageBackground {
                notebook_id: notebook.notebook_id,
                page_id: notebook.pages[0].page_id,
                background: BackgroundRef::Blank,
            },
        };
        assert!(author_offline(&f.root, &f.dir, f.device(), id, background).is_err());
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        publish(&f.dir, &mut journal, verified_with_local(&f, None, false)).unwrap();
        assert_eq!(journal.next_client_seq(), Some(2));
        drop(journal);
        assert!(author_offline(&f.root, &f.dir, f.device(), id, operation.clone(),).is_err());
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        publish(&f.dir, &mut journal, verified_with_local(&f, None, true)).unwrap();
        drop(journal);
        assert_eq!(
            author_offline(&f.root, &f.dir, f.device(), id, operation).unwrap(),
            OfflineAuthorResult::Materialized
        );
        assert_eq!(f.actual().notebooks[0].title, "Offline rename");
    }

    #[test]
    fn offline_author_cannot_activate_flat_server_history() {
        let f = ApplyFixture::new();
        let raw = f.flat.to_canonical_bytes().unwrap();
        let head = ConfirmedHead {
            library_id: f.epoch.library_id,
            genesis_sha256: sha256_hex(&raw),
            through_server_seq: 0,
            snapshot_version: 1,
            snapshot_sha256: sha256_hex(&raw),
        };
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        publish(
            &f.dir,
            &mut journal,
            Verified {
                checkpoint: ConfirmedReplay::new(head, &raw)
                    .unwrap()
                    .finish_resumable()
                    .unwrap(),
                receipts: Vec::new(),
                accept_nested_folders: true,
                accept_set_page_background: true,
                accept_replace_stroke_lineages: true,
            },
        )
        .unwrap();
        drop(journal);
        let operation = SyncOperationV2::CreateNestedFolder {
            folder_id: fd(99),
            title: "Must not activate".into(),
            parent_folder_id: None,
        };
        let id = Author::new(f.epoch.replica_id).op_id(1);
        assert!(author_offline(&f.root, &f.dir, f.device(), id, operation).is_err());
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        assert_eq!(journal.next_client_seq(), Some(1));
        assert_eq!(f.actual(), SyncSnapshotV2::from_v1(f.flat.clone()).unwrap());
    }

    fn captured_stroke(x: f32) -> Stroke {
        Stroke {
            id: notebook_core::new_stroke_id(),
            points: vec![
                notebook_core::Point::new(x, 1000.0).with_pressure(0.5),
                notebook_core::Point::new(x + 500.0, 1500.0).with_pressure(0.5),
            ],
            brush: Some(STYLE_PRESSURE_WIDTH_V1.to_owned()),
            finished: true,
        }
    }

    #[test]
    fn page_capture_multiple_strokes_without_checkpoint_rewrites() {
        let f = ApplyFixture::new();
        let original = f.stage();
        let mut capture =
            VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                .unwrap();
        let checkpoint = fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap();
        let apply = fs::read(f.dir.join(VERSIONED_APPLY_FILE)).unwrap();
        let intent = fs::read(f.dir.join(CAPTURE_FILE)).unwrap();
        let author = Author::new(f.epoch.replica_id);
        let first = captured_stroke(1000.0);
        let second = captured_stroke(2000.0);
        capture.append_stroke(author.op_id(2), &first).unwrap();
        PageStore::append_committed_stroke(&mut capture, &second).unwrap();
        assert!(capture.append_stroke(author.op_id(4), &first).is_err());
        assert!(capture
            .append_delete_stroke(&notebook_core::new_stroke_id())
            .is_err());
        assert!(capture.append_replace_strokes(&[]).is_err());
        assert!(capture.is_writable());
        assert!(VersionedJournal::open(&f.dir).is_err());
        assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
        assert_eq!(fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap(), checkpoint);
        assert_eq!(fs::read(f.dir.join(VERSIONED_APPLY_FILE)).unwrap(), apply);
        assert_eq!(fs::read(f.dir.join(CAPTURE_FILE)).unwrap(), intent);
        let actual = f.actual();
        assert_eq!(
            actual.notebooks[0].pages[0].strokes.len(),
            original.notebooks[0].pages[0].strokes.len() + 2
        );
        capture.finish().unwrap();
        assert!(read_capture(&f.dir).unwrap().is_none());
        assert_eq!(f.actual(), actual);
        assert!(!apply_checkpoint(&f.root, &f.dir, f.device(), None)
            .unwrap()
            .changed());
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        assert_eq!(journal.next_client_seq(), Some(4));
    }

    #[test]
    fn page_capture_recovers_journal_first_and_local_first_boundaries() {
        for point in ["after_capture_journal", "after_capture_local"] {
            let f = ApplyFixture::new();
            let original = f.stage();
            let mut capture =
                VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                    .unwrap();
            let stroke = captured_stroke(1000.0);
            let id = Author::new(f.epoch.replica_id).op_id(2);
            let fail = |at: &str| {
                if at == point {
                    Err("interrupted".into())
                } else {
                    Ok(())
                }
            };
            assert!(capture.append_with_hook(id, &stroke, &fail).is_err());
            assert!(capture.finish().is_err());
            assert!(read_capture(&f.dir).unwrap().is_some());
            assert!(catch_up(&f.root, &f.dir, &f.cfg()).is_err());
            let before = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
            apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
            assert!(read_capture(&f.dir).unwrap().is_none());
            assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), before);
            let actual = f.actual();
            let page = &actual.notebooks[0].pages[0];
            assert_eq!(
                page.strokes.len(),
                original.notebooks[0].pages[0].strokes.len() + 1
            );
            let gid = crate::sync_local::kindle_global_stroke_id(page.page_id, stroke.id.as_str())
                .unwrap();
            assert_eq!(page.strokes.last().unwrap().stroke_id, gid);
            assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
        }
    }

    #[test]
    fn page_capture_refuses_unjournaled_changes_and_preserves_intent() {
        let f = ApplyFixture::new();
        f.stage();
        let capture =
            VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                .unwrap();
        drop(capture);
        let nb = f.root.join("notebooks").join("notebook-1");
        crate::sync_verified::permit_sync_mutations(|| {
            let (mut store, _) = load_existing_page(&nb, "page-1").unwrap();
            store
                .append_committed_stroke(&captured_stroke(1000.0))
                .unwrap();
        });
        let actual = f.actual();
        let before = fs::read(f.dir.join(CAPTURE_FILE)).unwrap();
        assert!(apply_checkpoint(&f.root, &f.dir, f.device(), None).is_err());
        assert_eq!(fs::read(f.dir.join(CAPTURE_FILE)).unwrap(), before);
        assert_eq!(f.actual(), actual);
    }

    fn enable_replacements(f: &ApplyFixture) {
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let mut verified = verified_with_local(f, None, true);
        verified.accept_replace_stroke_lineages = true;
        publish(&f.dir, &mut journal, verified).unwrap();
    }

    fn replacement_fragment(
        stroke: &Stroke,
        id: String,
        dx: f32,
    ) -> crate::store::PersistedFragmentV2 {
        crate::store::PersistedFragmentV2 {
            id,
            style: stroke.brush.clone(),
            points: stroke
                .points
                .iter()
                .map(|point| crate::store::PersistedPointV1 {
                    x: point.x + dx,
                    y: point.y,
                    pressure: point.pressure,
                })
                .collect(),
        }
    }

    #[test]
    fn native_undo_and_replacement_obey_gate_and_preserve_exact_order() {
        let f = ApplyFixture::new();
        let original = f.stage();
        let mut capture =
            VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                .unwrap();
        let stroke = captured_stroke(1000.0);
        capture.append_committed_stroke(&stroke).unwrap();
        let fragment = replacement_fragment(
            &stroke,
            notebook_core::new_stroke_id().as_str().to_owned(),
            100.0,
        );
        let edit = PersistedReplacementV2 {
            target_stroke_id: stroke.id.as_str().to_owned(),
            fragments: vec![fragment.clone()],
        };
        let before = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
        assert!(capture.append_replace_strokes(&[edit.clone()]).is_err());
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), before);
        capture.append_delete_stroke(&stroke.id).unwrap();
        capture.finish().unwrap();
        assert_eq!(f.actual(), original);
        enable_replacements(&f);
        let mut capture =
            VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                .unwrap();
        let stroke = captured_stroke(2000.0);
        capture.append_committed_stroke(&stroke).unwrap();
        let fragment = replacement_fragment(&stroke, fragment.id, 100.0);
        capture
            .append_replace_strokes(&[PersistedReplacementV2 {
                target_stroke_id: stroke.id.as_str().to_owned(),
                fragments: vec![fragment.clone()],
            }])
            .unwrap();
        let actual = f.actual();
        let page = &actual.notebooks[0].pages[0];
        let gid = crate::sync_local::kindle_global_stroke_id(page.page_id, &fragment.id).unwrap();
        let root =
            crate::sync_local::kindle_global_stroke_id(page.page_id, stroke.id.as_str()).unwrap();
        assert_eq!(page.strokes.last().unwrap().stroke_id, gid);
        assert_eq!(page.strokes.last().unwrap().root_id, root);
        let moved = PersistedReplacementV2 {
            target_stroke_id: fragment.id.clone(),
            fragments: vec![crate::store::PersistedFragmentV2 {
                points: fragment
                    .points
                    .iter()
                    .map(|point| crate::store::PersistedPointV1 {
                        x: point.x + 200.0,
                        y: point.y,
                        pressure: point.pressure,
                    })
                    .collect(),
                ..fragment
            }],
        };
        capture.append_replace_strokes(&[moved]).unwrap();
        let actual = f.actual();
        assert_eq!(
            actual.notebooks[0].pages[0]
                .strokes
                .last()
                .unwrap()
                .stroke_id,
            gid
        );
        capture.finish().unwrap();
        assert_eq!(f.actual(), actual);
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        assert!(matches!(
            &journal.pending()[2].envelope.operation,
            SyncOperationV2::Legacy {
                operation: SyncOperationV1::DeleteStrokeLineage { .. },
            }
        ));
        assert!(matches!(
            &journal.pending()[4].envelope.operation,
            SyncOperationV2::Legacy {
                operation: SyncOperationV1::ReplaceStrokeLineages { .. },
            }
        ));
    }

    #[test]
    fn native_replacement_recovers_after_either_durable_boundary() {
        for point in ["after_capture_journal", "after_capture_local"] {
            let f = ApplyFixture::new();
            let original = f.stage();
            enable_replacements(&f);
            let mut capture =
                VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                    .unwrap();
            let stroke = captured_stroke(1000.0);
            capture.append_committed_stroke(&stroke).unwrap();
            let fragment = replacement_fragment(
                &stroke,
                notebook_core::new_stroke_id().as_str().to_owned(),
                100.0,
            );
            let edit = PersistedReplacementV2 {
                target_stroke_id: stroke.id.as_str().to_owned(),
                fragments: vec![fragment.clone()],
            };
            let fail = |at: &str| {
                if at == point {
                    Err("interrupted".into())
                } else {
                    Ok(())
                }
            };
            assert!(capture.replace_with_hook(&[edit], &fail).is_err());
            assert!(capture.finish().is_err());
            let journal = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
            apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
            assert!(read_capture(&f.dir).unwrap().is_none());
            assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal);
            let actual = f.actual();
            let page = &actual.notebooks[0].pages[0];
            assert_eq!(
                page.strokes.len(),
                original.notebooks[0].pages[0].strokes.len() + 1
            );
            let gid =
                crate::sync_local::kindle_global_stroke_id(page.page_id, &fragment.id).unwrap();
            assert_eq!(page.strokes.last().unwrap().stroke_id, gid);
            assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
        }
    }

    #[test]
    fn runtime_store_transitions_pages_without_legacy_mutations() {
        use crate::notebook::MovePageDirection;
        use crate::store::RuntimeStore;

        let f = ApplyFixture::new();
        f.stage();
        let nb = f.root.join("notebooks").join("notebook-1");
        let (capture, loaded) =
            VersionedPageCapture::open_loaded(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                .unwrap();
        assert_eq!(
            loaded.strokes.len(),
            f.actual().notebooks[0].pages[0].strokes.len()
        );
        let mut store = RuntimeStore::Versioned(Box::new(capture));
        let mut manifest = crate::library::read_notebook_manifest_read_only(&nb).unwrap();
        let stroke = captured_stroke(1000.0);
        store.append_committed_stroke(&stroke).unwrap();
        let inserted = transition_page(
            &mut store,
            &mut manifest,
            "page-1",
            VersionedPageAction::Insert("page-1".into()),
        )
        .unwrap()
        .unwrap();
        assert!(inserted.created);
        assert!(!store.is_bound());
        assert_eq!(manifest.page_ids.len(), 2);
        let new_page = inserted.page_local;
        let reopen = |page: &str| {
            RuntimeStore::Versioned(Box::new(
                VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", page)
                    .unwrap(),
            ))
        };
        store = reopen(&new_page);
        store
            .append_committed_stroke(&captured_stroke(2000.0))
            .unwrap();
        let moved = transition_page(
            &mut store,
            &mut manifest,
            &new_page,
            VersionedPageAction::Move(MovePageDirection::Left),
        )
        .unwrap()
        .unwrap();
        assert_eq!(moved.page_local, new_page);
        assert_eq!(manifest.page_ids[0], new_page);
        store = reopen(&new_page);
        let existing = transition_page(
            &mut store,
            &mut manifest,
            &new_page,
            VersionedPageAction::Existing("page-1".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(existing.page_local, "page-1");
        store = reopen("page-1");
        let deleted = transition_page(
            &mut store,
            &mut manifest,
            "page-1",
            VersionedPageAction::Delete,
        )
        .unwrap()
        .unwrap();
        assert!(deleted.deleted);
        assert_eq!(deleted.page_local, new_page);
        assert_eq!(manifest.page_ids, vec![new_page.clone()]);
        store = reopen(&new_page);
        assert!(transition_page(
            &mut store,
            &mut manifest,
            &new_page,
            VersionedPageAction::Delete,
        )
        .unwrap()
        .is_none());
        assert!(store.is_versioned());
        store.finish_versioned().unwrap();
        assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
        assert!(read_capture(&f.dir).unwrap().is_none());
        let actual = f.actual();
        assert_eq!(actual.notebooks[0].pages.len(), 1);
        assert_eq!(actual.notebooks[0].pages[0].strokes.len(), 1);
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        assert_eq!(journal.pending().len(), 6);
    }

    #[test]
    fn nested_home_projection_tracks_journaled_move_and_promotion() {
        let f = ApplyFixture::new();
        let snapshot = f.stage();
        apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
        let parent = snapshot.folders[0].folder_id;
        let child = snapshot.folders[1].folder_id;
        let identity = crate::sync_local::read_identity(&f.root).unwrap().unwrap();
        let read =
            || crate::folders::FolderStore::open_versioned(&f.root, identity.library_id).unwrap();
        let live = vec!["notebook-1".to_owned()];
        let mut store = read();
        let view = store.view(&live);
        assert_eq!(view[1].parent_id.as_deref(), Some(view[0].id.as_str()));
        assert!(store.create("No direct writes", &live).is_err());
        let author = Author::new(f.epoch.replica_id);
        assert_eq!(
            author_offline(
                &f.root,
                &f.dir,
                f.device(),
                author.op_id(2),
                SyncOperationV2::MoveFolder {
                    folder_id: child,
                    parent_folder_id: None
                },
            )
            .unwrap(),
            OfflineAuthorResult::Materialized
        );
        let view = read().view(&live);
        assert!(view.iter().all(|folder| folder.parent_id.is_none()));
        assert_eq!(
            author_offline(
                &f.root,
                &f.dir,
                f.device(),
                author.op_id(3),
                SyncOperationV2::MoveFolder {
                    folder_id: child,
                    parent_folder_id: Some(parent)
                },
            )
            .unwrap(),
            OfflineAuthorResult::Materialized
        );
        assert_eq!(
            author_offline(
                &f.root,
                &f.dir,
                f.device(),
                author.op_id(4),
                SyncOperationV2::Legacy {
                    operation: SyncOperationV1::DeleteFolder { folder_id: parent }
                },
            )
            .unwrap(),
            OfflineAuthorResult::Materialized
        );
        let view = read().view(&live);
        assert_eq!(view.len(), 1);
        assert!(view[0].parent_id.is_none());
        assert!(view[0].notebook_ids.is_empty());
        assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
    }

    #[test]
    fn bound_page_edits_preserve_capture_gate_and_page_content() {
        use crate::store::RuntimeStore;
        use sync_protocol::{LinkId, SyncPageLink};

        let f = ApplyFixture::new();
        f.stage();
        let nb_dir = f.root.join("notebooks").join("notebook-1");
        let mut manifest = crate::library::read_notebook_manifest_read_only(&nb_dir).unwrap();
        let reopen = || {
            RuntimeStore::Versioned(Box::new(
                VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                    .unwrap(),
            ))
        };
        let mut store = reopen();
        let original = f.actual();
        let nb = &original.notebooks[0];
        let page = &nb.pages[0];
        let background_op = SyncOperationV1::SetPageBackground {
            notebook_id: nb.notebook_id,
            page_id: page.page_id,
            background: BackgroundRef::Blank,
        };
        let journal_before = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
        assert!(author_bound_page_edit(&mut store, background_op).is_err());
        assert!(store.is_versioned());
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal_before);
        store.finish_versioned().unwrap();

        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let mut verified = verified_with_local(&f, None, true);
        verified.accept_set_page_background = true;
        publish(&f.dir, &mut journal, verified).unwrap();
        drop(journal);

        store = reopen();
        store
            .append_committed_stroke(&captured_stroke(1000.0))
            .unwrap();
        let before = f.actual();
        let mut pixels = vec![255; (f.device().width * f.device().height) as usize];
        pixels[0] = 128;
        let background = cache_local_background(&f.dir, &pixels, f.device()).unwrap();
        assert_eq!(
            author_bound_page_edit(
                &mut store,
                SyncOperationV1::SetPageBackground {
                    notebook_id: nb.notebook_id,
                    page_id: page.page_id,
                    background: background.clone(),
                },
            )
            .unwrap(),
            OfflineAuthorResult::Materialized
        );
        let after = f.actual();
        let changed = &after.notebooks[0].pages[0];
        assert_eq!(changed.background, background);
        assert_eq!(changed.strokes, before.notebooks[0].pages[0].strokes);
        assert_eq!(changed.render, page.render);
        assert_eq!(changed.texts, page.texts);

        store = reopen();
        let inserted = transition_page(
            &mut store,
            &mut manifest,
            "page-1",
            VersionedPageAction::Insert("page-1".into()),
        )
        .unwrap()
        .unwrap();
        let identity = crate::sync_local::read_identity(&f.root).unwrap().unwrap();
        let target = identity
            .page_id("notebook-1", &inserted.page_local)
            .unwrap();
        store = reopen();
        let link = SyncPageLink {
            link_id: LinkId::from_uuid(uuid::Uuid::now_v7()).unwrap(),
            source_notebook_id: nb.notebook_id,
            source_page_id: page.page_id,
            source_x: 1000.0,
            source_y: 2000.0,
            target_notebook_id: nb.notebook_id,
            target_page_id: target,
        };
        let add = SyncOperationV1::AddPageLink {
            notebook_id: nb.notebook_id,
            page_id: page.page_id,
            link: link.clone(),
        };
        assert_eq!(
            author_bound_page_edit(&mut store, add).unwrap(),
            OfflineAuthorResult::Materialized
        );
        assert_eq!(f.actual().notebooks[0].pages[0].links, vec![link.clone()]);
        store = reopen();
        let wrong = SyncOperationV1::DeletePageLink {
            notebook_id: nb.notebook_id,
            page_id: target,
            link_id: link.link_id,
        };
        assert!(author_bound_page_edit(&mut store, wrong).is_err());
        assert!(store.is_versioned());
        assert_eq!(
            author_bound_page_edit(
                &mut store,
                SyncOperationV1::DeletePageLink {
                    notebook_id: nb.notebook_id,
                    page_id: page.page_id,
                    link_id: link.link_id,
                },
            )
            .unwrap(),
            OfflineAuthorResult::Materialized
        );
        let final_state = f.actual();
        assert!(final_state.notebooks[0].pages[0].links.is_empty());
        assert_eq!(final_state.notebooks[0].pages[0].background, background);
        assert_eq!(final_state.notebooks[0].pages[0].strokes, changed.strokes);
        assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
    }
    #[test]
    fn home_probe_is_advisory_read_only_and_detects_pending_work_and_gate_changes() {
        let f = ApplyFixture::new();
        f.stage();
        apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
        let checkpoint: DurableCheckpoint = read_json(&f.dir.join(CHECKPOINT_FILE)).unwrap();
        let mut head = Head {
            library_id: f.epoch.library_id,
            genesis_sha256: f.epoch.genesis_sha256.clone(),
            head_server_seq: checkpoint.through,
            snapshot_sha256: checkpoint.snapshot_sha256.clone(),
            protocol_version: 2,
            snapshot_version: 2,
            nested_folders_active: true,
            accept_nested_folders: true,
            accept_set_page_background: false,
            accept_replace_stroke_lineages: false,
        };
        let journal_before = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
        let apply_before = fs::read(f.dir.join(VERSIONED_APPLY_FILE)).unwrap();
        let checkpoint_before = fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap();
        assert!(head_needs_sync(&f.dir, &f.epoch, &head).unwrap());
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal_before);
        assert_eq!(
            fs::read(f.dir.join(VERSIONED_APPLY_FILE)).unwrap(),
            apply_before
        );
        assert_eq!(
            fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap(),
            checkpoint_before
        );

        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let op = journal.pending()[0].clone();
        let report = synchronize_locked(
            &f.root,
            &f.dir,
            f.device(),
            None,
            &mut journal,
            |_| Ok(verified_with_local(&f, Some(&op), true)),
            |_, _, _| panic!("already accepted operation must not be uploaded"),
        )
        .unwrap();
        drop(journal);
        assert_eq!(report.pending, 0);
        let checkpoint: DurableCheckpoint = read_json(&f.dir.join(CHECKPOINT_FILE)).unwrap();
        head.head_server_seq = checkpoint.through;
        head.snapshot_sha256 = checkpoint.snapshot_sha256;
        assert!(!head_needs_sync(&f.dir, &f.epoch, &head).unwrap());
        head.accept_set_page_background = true;
        assert!(head_needs_sync(&f.dir, &f.epoch, &head).unwrap());
        head.accept_set_page_background = false;
        head.accept_nested_folders = false;
        assert!(head_needs_sync(&f.dir, &f.epoch, &head).unwrap());
        head.accept_nested_folders = true;
        head.head_server_seq += 1;
        assert!(head_needs_sync(&f.dir, &f.epoch, &head).unwrap());
        head.protocol_version = 1;
        assert!(head_needs_sync(&f.dir, &f.epoch, &head).is_err());
    }

    #[test]
    fn cancelled_sync_does_not_change_local_journal_or_checkpoint() {
        let f = ApplyFixture::new();
        f.stage();
        apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
        let before = f.actual();
        let bytes = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
        let checkpoint = fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap();
        assert!(synchronize_cancellable(&f.root, &f.dir, f.device(), &f.cfg(), || true).is_err());
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), bytes);
        assert_eq!(fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap(), checkpoint);
        assert_eq!(f.actual(), before);
    }

    #[test]
    fn authenticated_native_sync_converges_after_remote_delete_and_lost_upload_response() {
        use std::sync::atomic::Ordering;
        use sync_engine::testkit::{line, sk};

        let server = crate::sync_outbound::tests::server("nested-convergence");
        let store = &server.handle.store;
        store.accept_nested_folders.store(true, Ordering::SeqCst);
        let f = ApplyFixture::with_server(Some(&server));
        let cfg = SyncConfigV1 {
            token: server.token.clone(),
            ..f.cfg()
        };
        let library = f.epoch.library_id;
        let lib = library.to_string();
        let parent = f.flat.folders[0].folder_id;
        let notebook = &f.flat.notebooks[0];
        let page = &notebook.pages[0];
        let mut remote = Author::new(replica(2));
        remote.library = library;
        let mut submit_remote = |operation: SyncOperationV2| {
            let mut envelope = SyncEnvelopeV2::from_v1(remote.env(SyncOperationV1::RenameFolder {
                folder_id: parent,
                title: "Placeholder".into(),
            }))
            .unwrap();
            envelope.operation = operation;
            let bytes = envelope.to_canonical_bytes().unwrap();
            let body = format!(
                "{{\"envelopes\":[{}]}}",
                std::str::from_utf8(&bytes).unwrap()
            );
            let response = bounded_agent()
                .post(&format!(
                    "{}/v1/libraries/{lib}/operations?protocol=2",
                    cfg.server_base_url
                ))
                .set("Authorization", &format!("Bearer {}", cfg.token))
                .set("Content-Type", "application/json")
                .send_bytes(body.as_bytes())
                .unwrap();
            assert_eq!(response.status(), 200);
            bytes
        };
        let child = fd(20);
        let destination = fd(21);
        let mut expected = vec![
            submit_remote(SyncOperationV2::CreateNestedFolder {
                folder_id: child,
                title: "Child".into(),
                parent_folder_id: Some(parent),
            }),
            submit_remote(SyncOperationV2::CreateNestedFolder {
                folder_id: destination,
                title: "Destination".into(),
                parent_folder_id: None,
            }),
        ];
        let initial = synchronize_once(&f.root, &f.dir, f.device(), &cfg).unwrap();
        assert_eq!(initial.through, 2);
        assert_eq!(initial.pending, 0);
        assert_eq!(
            f.actual().to_canonical_bytes().unwrap(),
            store.snapshot_v2(&lib).unwrap().snapshot_bytes
        );

        let local = Author::new(f.epoch.replica_id);
        assert_eq!(
            author_offline(
                &f.root,
                &f.dir,
                f.device(),
                local.op_id(1),
                SyncOperationV2::MoveFolder {
                    folder_id: child,
                    parent_folder_id: Some(destination),
                },
            )
            .unwrap(),
            OfflineAuthorResult::Materialized
        );
        let stroke = captured_stroke(1000.0);
        let mut capture =
            VersionedPageCapture::open(&f.root, &f.dir, f.device(), "notebook-1", "page-1")
                .unwrap();
        capture.append_stroke(local.op_id(2), &stroke).unwrap();
        capture.finish().unwrap();
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        let queued: Vec<_> = journal.pending().iter().cloned().collect();
        assert_eq!(queued.len(), 2);
        drop(journal);

        expected.push(submit_remote(SyncOperationV2::Legacy {
            operation: SyncOperationV1::DeleteFolder {
                folder_id: destination,
            },
        }));
        let remote_stroke = line(sk(80), sk(80), (2000.0, 3000.0), (3000.0, 4000.0), 5, true);
        expected.push(submit_remote(SyncOperationV2::Legacy {
            operation: SyncOperationV1::AddStroke {
                notebook_id: notebook.notebook_id,
                page_id: page.page_id,
                stroke: remote_stroke.clone(),
            },
        }));
        store.accept_nested_folders.store(false, Ordering::SeqCst);
        let paused = synchronize_once(&f.root, &f.dir, f.device(), &cfg).unwrap();
        assert_eq!(paused.through, 4);
        assert_eq!(paused.pending, 2);
        assert_eq!(paused.uploaded, 0);
        assert!(!paused.accept_nested_folders);
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        assert_eq!(
            journal.pending().iter().cloned().collect::<Vec<_>>(),
            queued
        );
        store.accept_nested_folders.store(true, Ordering::SeqCst);

        let agent = bounded_agent();
        let lost = synchronize_locked(
            &f.root,
            &f.dir,
            f.device(),
            Some(&cfg),
            &mut journal,
            |epoch| fetch(epoch, |path, limit| bounded_get(&agent, &cfg, path, limit)),
            |library, batch, body| {
                assert_eq!(batch, queued.as_slice());
                upload_batch(&agent, &cfg, &f.dir, library, batch, body, || false)?;
                Err("simulated loss of successful POST response".into())
            },
        );
        assert!(lost.is_err());
        assert_eq!(
            journal.pending().iter().cloned().collect::<Vec<_>>(),
            queued
        );
        drop(journal);
        let accepted = store.snapshot_v2(&lib).unwrap();
        assert_eq!(accepted.through_server_seq, 6);
        let recovered = synchronize_once(&f.root, &f.dir, f.device(), &cfg).unwrap();
        assert_eq!(recovered.through, 6);
        assert_eq!(recovered.uploaded, 0);
        assert_eq!(recovered.pending, 0);
        assert_eq!(store.snapshot_v2(&lib).unwrap(), accepted);

        let actual = f.actual();
        assert_eq!(
            actual.to_canonical_bytes().unwrap(),
            accepted.snapshot_bytes
        );
        assert_eq!(
            sha256_hex(&actual.to_canonical_bytes().unwrap()).as_str(),
            accepted.snapshot_sha256
        );
        assert_eq!(actual.notebooks[0].folder_id, Some(parent));
        assert_eq!(
            actual
                .folders
                .iter()
                .find(|f| f.folder_id == child)
                .unwrap()
                .parent_folder_id,
            Some(parent)
        );
        assert!(actual.folders.iter().all(|f| f.folder_id != destination));
        assert_eq!(
            actual.notebooks[0].pages[0].strokes.len(),
            page.strokes.len() + 2
        );
        assert!(actual.notebooks[0].pages[0]
            .strokes
            .contains(&remote_stroke));
        expected.extend(queued.iter().map(|op| op.bytes.clone()));
        let (head, tail) = store.tail_v2(&lib, 0, 20).unwrap();
        assert_eq!(head, 6);
        assert_eq!(
            tail.into_iter()
                .map(|row| row.envelope_bytes)
                .collect::<Vec<_>>(),
            expected
        );
        let journal = open_migrated(&f.root, &f.dir).unwrap();
        assert_eq!(journal.acked_client_seq(), 2);
        assert_eq!(
            journal
                .accepted()
                .iter()
                .map(|a| a.op.clone())
                .collect::<Vec<_>>(),
            queued
        );
        assert!(store.verify_replay(&lib).unwrap());
        assert!(store.snapshot(&lib).is_err());
        assert!(crate::sync_verified::note_library_mutation(&f.root).is_err());
    }

    #[test]
    fn published_replay_cache_resumes_without_refetching_genesis() {
        let f = ApplyFixture::new();
        f.stage();
        let record: DurableCheckpoint = read_json(&f.dir.join(CHECKPOINT_FILE)).unwrap();
        let (checkpoint, receipts) = restore_replay_cache(&f.dir, &f.epoch).unwrap().unwrap();
        assert_eq!(
            checkpoint.verified().head().through_server_seq,
            record.through
        );
        assert_eq!(receipts, record.receipts);
        let head = serde_json::json!({
            "library_id": record.library_id,
            "genesis_sha256": record.genesis_sha256,
            "head_server_seq": record.through,
            "snapshot_sha256": record.snapshot_sha256,
            "protocol_version": 2,
            "snapshot_version": record.snapshot_version,
            "nested_folders_active": true,
            "accept_nested_folders": true,
            "accept_set_page_background": false,
            "accept_replace_stroke_lineages": false
        });
        let mut requests = Vec::new();
        let verified = fetch_with_cache(&f.epoch, Some(&f.dir), |path, _| {
            requests.push(path.to_owned());
            if path == format!("/v1/libraries/{}?protocol=2", f.epoch.library_id) {
                Ok(serde_json::to_vec(&head).unwrap())
            } else {
                Err("unchanged head must not fetch genesis or tail".into())
            }
        })
        .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            verified.checkpoint.verified().snapshot_bytes().unwrap(),
            checkpoint.verified().snapshot_bytes().unwrap()
        );
        assert_eq!(verified.receipts, record.receipts);

        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let op = journal.pending()[0].clone();
        let expected = verified_with_local(&f, Some(&op), true);
        let mut next_head = head;
        next_head["head_server_seq"] = serde_json::json!(2);
        next_head["snapshot_sha256"] =
            serde_json::json!(expected.checkpoint.verified().head().snapshot_sha256);
        let tail = format!(
            "{{\"library_id\":\"{}\",\"head_server_seq\":2,\"operations\":[{{\"server_seq\":2,\"envelope\":{}}}],\"next_after\":2}}",
            f.epoch.library_id,
            std::str::from_utf8(&op.bytes).unwrap()
        );
        let old_cache: CachedAuthoring = read_json(&f.dir.join(AUTHORING_FILE)).unwrap();
        let old_manifest = old_cache.generation_sha256.unwrap();
        let mut requests = Vec::new();
        let resumed = fetch_with_cache(&f.epoch, Some(&f.dir), |path, _| {
            requests.push(path.to_owned());
            if path.ends_with("?protocol=2") {
                Ok(serde_json::to_vec(&next_head).unwrap())
            } else if path.ends_with("/operations?protocol=2&after=1&limit=1") {
                Ok(tail.as_bytes().to_vec())
            } else {
                Err("unexpected replay request".into())
            }
        })
        .unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(resumed.receipts, expected.receipts);
        assert_eq!(
            resumed.checkpoint.verified().snapshot_bytes().unwrap(),
            expected.checkpoint.verified().snapshot_bytes().unwrap()
        );
        publish(&f.dir, &mut journal, resumed).unwrap();
        assert_eq!(journal.acked_client_seq(), 1);
        assert!(!f
            .dir
            .join(GENERATION_DIR)
            .join(old_manifest.as_str())
            .exists());
        drop(journal);

        let cached: CachedAuthoring = read_json(&f.dir.join(AUTHORING_FILE)).unwrap();
        let hash = cached.generation_sha256.unwrap();
        let path = f.dir.join(GENERATION_DIR).join(hash.as_str());
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"corrupt manifest").unwrap();
        assert!(restore_replay_cache(&f.dir, &f.epoch).is_err());
        fs::write(&path, original).unwrap();
        assert!(restore_replay_cache(&f.dir, &f.epoch).unwrap().is_some());
        fs::remove_file(f.dir.join(AUTHORING_FILE)).unwrap();
        assert!(restore_replay_cache(&f.dir, &f.epoch).unwrap().is_some());
    }

    #[test]
    fn legacy_checkpoint_upgrades_at_the_same_verified_cursor() {
        let f = ApplyFixture::new();
        let target = f.stage();
        let mut journal = open_migrated(&f.root, &f.dir).unwrap();
        let path = f.dir.join(CHECKPOINT_FILE);
        let record: DurableCheckpoint = read_json(&path).unwrap();
        assert_eq!(record.v, 2);
        assert!(record.snapshot.is_none() && record.history.is_none());
        let expected = verified_with_local(&f, None, true);
        let mut legacy = record;
        legacy.v = 1;
        legacy.snapshot = Some(
            String::from_utf8(expected.checkpoint.verified().snapshot_bytes().unwrap()).unwrap(),
        );
        legacy.history = Some(
            String::from_utf8(expected.checkpoint.verified().history_bytes().unwrap()).unwrap(),
        );
        legacy.generation_sha256 = None;
        write_json(&f.dir, CHECKPOINT_FILE, &legacy).unwrap();
        let mut cached: CachedAuthoring = read_json(&f.dir.join(AUTHORING_FILE)).unwrap();
        cached.checkpoint_sha256 = sha256_hex(&fs::read(&path).unwrap());
        write_json(&f.dir, AUTHORING_FILE, &cached).unwrap();
        assert_eq!(projected_target(&f.dir, &journal, &legacy).unwrap(), target);
        assert!(restore_replay_cache(&f.dir, &f.epoch).unwrap().is_some());
        let journal_before = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
        publish(&f.dir, &mut journal, expected).unwrap();
        let upgraded: DurableCheckpoint = read_json(&path).unwrap();
        assert_eq!(upgraded.v, 2);
        assert!(upgraded.snapshot.is_none() && upgraded.history.is_none());
        assert!(upgraded.generation_sha256.is_some());
        assert_eq!(
            projected_target(&f.dir, &journal, &upgraded).unwrap(),
            target
        );
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal_before);
        drop(journal);
        apply_checkpoint(&f.root, &f.dir, f.device(), None).unwrap();
        assert_eq!(f.actual(), target);
    }

    #[test]
    fn interrupted_generation_publication_retains_authority_and_exact_receipts() {
        for point in [
            "after_checkpoint_chunks",
            "after_checkpoint_acks",
            "after_checkpoint_publish",
            "after_checkpoint_capabilities",
        ] {
            let f = Fixture::new();
            let mut journal = VersionedJournal::initialize(&f.dir).unwrap();
            publish(&f.dir, &mut journal, f.replay(0, false).unwrap()).unwrap();
            let bytes = f.env.to_canonical_bytes().unwrap();
            journal.append_operation(&bytes, false).unwrap();
            let old: DurableCheckpoint = read_json(&f.dir.join(CHECKPOINT_FILE)).unwrap();
            let old_hash = old.generation_sha256.unwrap();
            let fail = |at: &str| {
                if at == point {
                    Err("interrupted".into())
                } else {
                    Ok(())
                }
            };
            assert!(
                publish_with_hook(&f.dir, &mut journal, f.replay(1, false).unwrap(), &fail,)
                    .is_err()
            );
            assert!(f.dir.join(GENERATION_DIR).join(old_hash.as_str()).exists());
            drop(journal);
            let mut journal = VersionedJournal::open(&f.dir).unwrap();
            let raw = fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap();
            let record: DurableCheckpoint = serde_json::from_slice(&raw).unwrap();
            let published = matches!(
                point,
                "after_checkpoint_publish" | "after_checkpoint_capabilities"
            );
            assert_eq!(record.through, u64::from(published));
            let (checkpoint, receipts) = restore_replay_cache(&f.dir, &f.epoch).unwrap().unwrap();
            assert_eq!(
                checkpoint.verified().head().through_server_seq,
                record.through
            );
            assert_eq!(receipts, record.receipts);
            assert!(confirmed_from_checkpoint(&f.dir, &journal, &record).is_ok());
            let can_author = cached_authoring(&f.dir, &record, &raw, &f.env.operation).is_ok();
            assert_eq!(
                can_author,
                matches!(
                    point,
                    "after_checkpoint_chunks" | "after_checkpoint_capabilities"
                )
            );
            publish(&f.dir, &mut journal, f.replay(1, false).unwrap()).unwrap();
            assert_eq!(journal.acked_client_seq(), 1);
            assert!(journal.pending().is_empty());
            assert_eq!(journal.accepted()[0].op.bytes, bytes);
            assert!(!f.dir.join(GENERATION_DIR).join(old_hash.as_str()).exists());
            let (checkpoint, receipts) = restore_replay_cache(&f.dir, &f.epoch).unwrap().unwrap();
            assert_eq!(checkpoint.verified().head().through_server_seq, 1);
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].envelope.as_bytes(), bytes);
        }
    }

    #[test]
    fn corrupt_authoritative_generation_refuses_before_local_materialization() {
        let f = ApplyFixture::new();
        f.stage();
        let record: DurableCheckpoint = read_json(&f.dir.join(CHECKPOINT_FILE)).unwrap();
        let manifest = record.generation_sha256.unwrap();
        let path = f.dir.join(GENERATION_DIR).join(manifest.as_str());
        let original = fs::read(&path).unwrap();
        let before = f.actual();
        let journal = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
        fs::write(&path, b"damaged manifest").unwrap();
        assert!(apply_checkpoint(&f.root, &f.dir, f.device(), None).is_err());
        assert_eq!(f.actual(), before);
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal);
        assert!(!f.dir.join(VERSIONED_APPLY_FILE).exists());
        fs::write(&path, original).unwrap();
        assert!(apply_checkpoint(&f.root, &f.dir, f.device(), None).is_ok());
    }

    #[test]
    fn interrupted_bootstrap_resumes_or_rebuilds_without_publishing_provisional_state() {
        for corrupt in [false, true] {
            let f = Fixture::new();
            let mut journal = VersionedJournal::initialize(&f.dir).unwrap();
            let first = f.env.to_canonical_bytes().unwrap();
            journal.append_operation(&first, false).unwrap();
            let journal_before = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
            let mut remote = Author::new(replica(2));
            let second = SyncEnvelopeV2::from_v1(remote.env(SyncOperationV1::RenameFolder {
                folder_id: fd(1),
                title: "Remote rename".into(),
            }))
            .unwrap();
            let flat = SyncSnapshotV1::parse(&f.genesis).unwrap();
            let final_state = LibraryStateV2::from_v1(LibraryState::genesis(flat).unwrap())
                .unwrap()
                .apply(&f.env)
                .unwrap()
                .0
                .apply(&second)
                .unwrap()
                .0;
            let snapshot = final_state.snapshot().unwrap();
            let id = f.epoch.library_id;
            let root = format!("/v1/libraries/{id}");
            let genesis_hash = &f.epoch.genesis_sha256;
            let head = serde_json::to_vec(&serde_json::json!({
                "library_id": id,
                "genesis_sha256": genesis_hash,
                "head_server_seq": 2,
                "snapshot_sha256": snapshot_hash(&snapshot).unwrap(),
                "protocol_version": 2,
                "snapshot_version": 2,
                "nested_folders_active": true,
                "accept_nested_folders": true,
                "accept_set_page_background": false,
                "accept_replace_stroke_lineages": false
            }))
            .unwrap();
            let genesis = format!(
                r#"{{"library_id":"{id}","genesis_sha256":"{genesis_hash}","snapshot":{}}}"#,
                std::str::from_utf8(&f.genesis).unwrap()
            )
            .into_bytes();
            let tail = |seq: u64, envelope: &[u8]| {
                format!(
                    r#"{{"library_id":"{id}","head_server_seq":2,"operations":[{{"server_seq":{seq},"envelope":{}}}],"next_after":{seq}}}"#,
                    std::str::from_utf8(envelope).unwrap()
                )
                .into_bytes()
            };
            let mut page_one = tail(1, &first);
            let mut page_two = tail(2, &second.to_canonical_bytes().unwrap());
            page_one.resize(BOOTSTRAP_BYTES + 1, b' ');
            page_two.resize(BOOTSTRAP_BYTES + 1, b' ');
            let first_path = format!("{root}/operations?protocol=2&after=0&limit=2");
            let second_path = format!("{root}/operations?protocol=2&after=1&limit=1");
            let head_path = format!("{root}?protocol=2");
            let genesis_path = format!("{root}/genesis?protocol=2");
            let interrupted = fetch_with_bootstrap(&f.epoch, Some(&f.dir), 1, |path, _| {
                if path == head_path {
                    Ok(head.clone())
                } else if path == genesis_path {
                    Ok(genesis.clone())
                } else if path == first_path {
                    Ok(page_one.clone())
                } else {
                    Err("interrupted".into())
                }
            });
            assert!(interrupted.is_err());
            assert!(!f.dir.join(CHECKPOINT_FILE).exists());
            assert!(!f.dir.join(AUTHORING_FILE).exists());
            assert!(restore_replay_cache(&f.dir, &f.epoch).unwrap().is_none());
            assert_eq!(journal.acked_client_seq(), 0);
            assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal_before);

            let stage = f.dir.join(BOOTSTRAP_DIR);
            let progress: BootstrapProgress = read_json(&stage.join(BOOTSTRAP_FILE)).unwrap();
            assert_eq!(progress.through, 1);
            assert_eq!(progress.receipts.len(), 1);
            assert_eq!(progress.receipts[0].envelope.as_bytes(), first);
            assert!(progress.remaining.is_none());
            assert!(progress.base_checkpoint_sha256.is_none());
            let mut old_record: serde_json::Value = read_json(&stage.join(BOOTSTRAP_FILE)).unwrap();
            old_record["remaining"] = serde_json::json!(0);
            write_json(&stage, BOOTSTRAP_FILE, &old_record).unwrap();
            if corrupt {
                fs::write(
                    stage
                        .join(GENERATION_DIR)
                        .join(progress.generation_sha256.as_str()),
                    b"corrupted staging manifest",
                )
                .unwrap();
            }
            drop(journal);
            let mut journal = VersionedJournal::open(&f.dir).unwrap();
            let mut requests = Vec::new();
            let verified = fetch_with_bootstrap(&f.epoch, Some(&f.dir), 1, |path, limit| {
                requests.push(path.to_owned());
                if path == head_path {
                    Ok(head.clone())
                } else if path == genesis_path && corrupt {
                    Ok(genesis.clone())
                } else if path == first_path && corrupt {
                    Ok(page_one.clone())
                } else if path == second_path {
                    if !corrupt {
                        assert_eq!(limit, MAX_REPLAY_BYTES);
                    }
                    Ok(page_two.clone())
                } else {
                    Err("unexpected replay request".into())
                }
            })
            .unwrap();
            assert_eq!(requests.len(), if corrupt { 4 } else { 2 });
            assert_eq!(verified.receipts, progress.receipts);
            assert_eq!(
                verified.checkpoint.verified().snapshot_bytes().unwrap(),
                snapshot.to_canonical_bytes().unwrap()
            );
            assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal_before);
            assert!(!f.dir.join(CHECKPOINT_FILE).exists());
            publish(&f.dir, &mut journal, verified).unwrap();
            assert_eq!(journal.acked_client_seq(), 1);
            assert!(journal.pending().is_empty());
            assert_eq!(journal.accepted()[0].op.bytes, first);
            assert!(!stage.exists());
            let (checkpoint, _) = restore_replay_cache(&f.dir, &f.epoch).unwrap().unwrap();
            assert_eq!(checkpoint.verified().head().through_server_seq, 2);
        }
    }

    #[test]
    fn interrupted_suffix_preserves_authority_and_resumes_at_newer_head() {
        let f = Fixture::new();
        let mut journal = VersionedJournal::initialize(&f.dir).unwrap();
        publish(&f.dir, &mut journal, f.replay(0, false).unwrap()).unwrap();
        let first = f.env.to_canonical_bytes().unwrap();
        journal.append_operation(&first, false).unwrap();
        let mut remote = Author::new(replica(2));
        let second = SyncEnvelopeV2::from_v1(remote.env(SyncOperationV1::RenameFolder {
            folder_id: fd(1),
            title: "Second".into(),
        }))
        .unwrap();
        let third = SyncEnvelopeV2::from_v1(remote.env(SyncOperationV1::RenameFolder {
            folder_id: fd(1),
            title: "Third".into(),
        }))
        .unwrap();
        let flat = SyncSnapshotV1::parse(&f.genesis).unwrap();
        let state = LibraryStateV2::from_v1(LibraryState::genesis(flat).unwrap())
            .unwrap()
            .apply(&f.env)
            .unwrap()
            .0
            .apply(&second)
            .unwrap()
            .0;
        let old_snapshot = state.snapshot().unwrap();
        let snapshot = state.apply(&third).unwrap().0.snapshot().unwrap();
        let head = |seq, digest: Sha256Hex| {
            serde_json::to_vec(&serde_json::json!({
                "library_id": f.epoch.library_id,
                "genesis_sha256": f.epoch.genesis_sha256,
                "head_server_seq": seq,
                "snapshot_sha256": digest,
                "protocol_version": 2,
                "snapshot_version": 2,
                "nested_folders_active": true,
                "accept_nested_folders": true,
                "accept_set_page_background": false,
                "accept_replace_stroke_lineages": false
            }))
            .unwrap()
        };
        let old_head = head(2, snapshot_hash(&old_snapshot).unwrap());
        let new_head = head(3, snapshot_hash(&snapshot).unwrap());
        let tail = |target, seq, envelope: &[u8]| {
            format!(
                r#"{{"library_id":"{}","head_server_seq":{target},"operations":[{{"server_seq":{seq},"envelope":{}}}],"next_after":{seq}}}"#,
                f.epoch.library_id,
                std::str::from_utf8(envelope).unwrap()
            )
            .into_bytes()
        };
        let checkpoint_before = fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap();
        let authoring_before = fs::read(f.dir.join(AUTHORING_FILE)).unwrap();
        let journal_before = fs::read(f.dir.join(OUTBOX_FILE)).unwrap();
        let interrupted = fetch_with_bootstrap(&f.epoch, Some(&f.dir), 1, |path, _| {
            if path.ends_with("/operations?protocol=2&after=0&limit=2") {
                Err("versioned response byte limit exceeded".into())
            } else if path.ends_with("/operations?protocol=2&after=0&limit=1") {
                Ok(tail(2, 1, &first))
            } else if path.ends_with("/operations?protocol=2&after=1&limit=1") {
                Err("interrupted".into())
            } else if path.ends_with("?protocol=2") {
                Ok(old_head.clone())
            } else {
                Err("unexpected replay request".into())
            }
        });
        assert!(interrupted.is_err());
        let stage = f.dir.join(BOOTSTRAP_DIR);
        let progress: BootstrapProgress = read_json(&stage.join(BOOTSTRAP_FILE)).unwrap();
        assert_eq!(progress.through, 1);
        assert_eq!(
            progress.base_checkpoint_sha256,
            Some(sha256_hex(&checkpoint_before))
        );
        assert_eq!(progress.receipts[0].envelope.as_bytes(), first);
        assert_eq!(
            fs::read(f.dir.join(CHECKPOINT_FILE)).unwrap(),
            checkpoint_before
        );
        assert_eq!(
            fs::read(f.dir.join(AUTHORING_FILE)).unwrap(),
            authoring_before
        );
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal_before);
        drop(journal);
        let mut journal = VersionedJournal::open(&f.dir).unwrap();
        let mut requests = Vec::new();
        let verified = fetch_with_bootstrap(&f.epoch, Some(&f.dir), 1, |path, limit| {
            requests.push(path.to_owned());
            if path.ends_with("/operations?protocol=2&after=1&limit=2") {
                Err("versioned response byte limit exceeded".into())
            } else if path.ends_with("/operations?protocol=2&after=1&limit=1") {
                assert_eq!(limit, MAX_REPLAY_BYTES);
                Ok(tail(3, 2, &second.to_canonical_bytes().unwrap()))
            } else if path.ends_with("/operations?protocol=2&after=2&limit=1") {
                Ok(tail(3, 3, &third.to_canonical_bytes().unwrap()))
            } else if path.ends_with("?protocol=2") {
                Ok(new_head.clone())
            } else {
                Err("unexpected replay request".into())
            }
        })
        .unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(verified.receipts, progress.receipts);
        assert_eq!(
            verified.checkpoint.verified().snapshot_bytes().unwrap(),
            snapshot.to_canonical_bytes().unwrap()
        );
        assert_eq!(fs::read(f.dir.join(OUTBOX_FILE)).unwrap(), journal_before);
        publish(&f.dir, &mut journal, verified).unwrap();
        assert_eq!(journal.acked_client_seq(), 1);
        assert!(journal.pending().is_empty());
        assert!(!stage.exists());
    }

    #[test]
    fn short_bootstrap_never_persists_provisional_generation() {
        let f = Fixture::new();
        let mut requests = Vec::new();
        let head = serde_json::to_vec(&serde_json::json!({
            "library_id": f.epoch.library_id,
            "genesis_sha256": f.epoch.genesis_sha256,
            "head_server_seq": 0,
            "snapshot_sha256": f.epoch.genesis_sha256,
            "protocol_version": 2,
            "snapshot_version": 1,
            "nested_folders_active": false,
            "accept_nested_folders": true,
            "accept_set_page_background": false,
            "accept_replace_stroke_lineages": false
        }))
        .unwrap();
        let verified = fetch_with_cache(&f.epoch, Some(&f.dir), |path, _| {
            requests.push(path.to_owned());
            if path.ends_with("/genesis?protocol=2") {
                Ok(format!(
                    r#"{{"library_id":"{}","genesis_sha256":"{}","snapshot":{}}}"#,
                    f.epoch.library_id,
                    f.epoch.genesis_sha256,
                    std::str::from_utf8(&f.genesis).unwrap()
                )
                .into_bytes())
            } else {
                Ok(head.clone())
            }
        })
        .unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(verified.checkpoint.verified().head().through_server_seq, 0);
        assert!(!f.dir.join(BOOTSTRAP_DIR).exists());
    }

    #[test]
    fn server_identity_preflight_never_authenticates_a_known_mismatch() {
        let expected = control_protocol::ServerId::from_parts(1, &[1; 10]);
        let other = control_protocol::ServerId::from_parts(1, &[2; 10]);
        let mut requests = Vec::new();
        assert!(verify_server_identity(expected, |authenticated| {
            requests.push(authenticated);
            Ok((other, false))
        })
        .is_err());
        assert_eq!(requests, vec![false]);
        for (server, session) in [(other, true), (expected, false), (expected, true)] {
            let mut requests = Vec::new();
            let result = verify_server_identity(expected, |authenticated| {
                requests.push(authenticated);
                if authenticated {
                    Ok((server, session))
                } else {
                    Ok((expected, false))
                }
            });
            assert_eq!(result.is_ok(), server == expected && session);
            assert_eq!(requests, vec![false, true]);
        }
    }

    #[test]
    fn legacy_binding_requires_complete_exact_history_not_just_matching_state() {
        let f = Fixture::new();
        let mut epoch = f.epoch.clone();
        epoch.server_cursor = 1;
        epoch.acked_client_seq = 1;
        epoch.next_client_seq = 2;
        let mut author = Author::new(epoch.replica_id);
        let env = author.env(SyncOperationV1::CreateFolder {
            folder_id: fd(1),
            title: "Parent".into(),
        });
        let bytes = env.to_canonical_bytes().unwrap();
        let path = f.dir.join(super::super::CONFIRMED_LOG_FILE);
        fs::write(&path, super::super::confirmed::frame(1, &bytes)).unwrap();
        let response = |envelope: &[u8]| {
            format!(
                r#"{{"library_id":"{}","head_server_seq":1,"operations":[{{"server_seq":1,"envelope":{}}}],"next_after":1}}"#,
                epoch.library_id,
                std::str::from_utf8(envelope).unwrap()
            )
            .into_bytes()
        };
        verify_legacy_binding(&f.dir, &epoch, |path, _| {
            assert!(path.ends_with("/operations?protocol=2&after=0&limit=1"));
            Ok(response(&bytes))
        })
        .unwrap();
        let mut different = env;
        different.operation_id = Author::new(replica(2)).op_id(1);
        assert!(verify_legacy_binding(&f.dir, &epoch, |_, _| {
            Ok(response(&different.to_canonical_bytes().unwrap()))
        })
        .is_err());
        fs::write(&path, b"").unwrap();
        assert!(verify_legacy_binding(&f.dir, &epoch, |_, _| {
            panic!("compacted history must refuse before requesting ledger")
        })
        .is_err());
    }

    #[test]
    fn versioned_head_is_independent_of_legacy_binding_ceiling() {
        let f = Fixture::new();
        let mut epoch = f.epoch.clone();
        epoch.server_cursor = MAX_LEGACY_BINDING_OPERATIONS + 1;
        epoch.server_id = Some(control_protocol::ServerId::from_parts(1, &[1; 10]));
        let mut cfg = SyncConfigV1 {
            v: 1,
            server_base_url: "http://127.0.0.1:2".into(),
            token: "test".into(),
            debug_drop_first_ack: false,
            debug_crash_point: None,
            server_id: epoch.server_id,
        };
        assert!(check_link(&epoch, &cfg).is_ok());
        cfg.server_id = None;
        assert!(check_link(&epoch, &cfg).is_err());
        cfg.server_id = epoch.server_id;
        let head = Head {
            library_id: epoch.library_id,
            genesis_sha256: epoch.genesis_sha256.clone(),
            head_server_seq: epoch.server_cursor,
            snapshot_sha256: f.snapshot_hash.clone(),
            protocol_version: 2,
            snapshot_version: 1,
            nested_folders_active: false,
            accept_nested_folders: true,
            accept_set_page_background: false,
            accept_replace_stroke_lineages: false,
        };
        assert!(validate_head_identity(&epoch, &head).is_ok());
        assert_eq!(
            migration_flat_head(&epoch, &cfg, head)
                .unwrap()
                .through_server_seq,
            epoch.server_cursor
        );
    }

    #[test]
    fn retained_genesis_is_verified_locally_without_a_download() {
        let f = Fixture::new();
        let path = f.dir.join(GENESIS_FILE);
        fs::write(&path, &f.genesis).unwrap();
        let head = serde_json::to_vec(&serde_json::json!({
            "library_id": f.epoch.library_id,
            "genesis_sha256": f.epoch.genesis_sha256,
            "head_server_seq": 0,
            "snapshot_sha256": f.epoch.genesis_sha256,
            "protocol_version": 2,
            "snapshot_version": 1,
            "nested_folders_active": false,
            "accept_nested_folders": true,
            "accept_set_page_background": false,
            "accept_replace_stroke_lineages": false
        }))
        .unwrap();
        let mut requests = Vec::new();
        let verified = fetch_with_cache(&f.epoch, Some(&f.dir), |path, _| {
            requests.push(path.to_owned());
            assert_eq!(
                path,
                format!("/v1/libraries/{}?protocol=2", f.epoch.library_id)
            );
            Ok(head.clone())
        })
        .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            verified.checkpoint.verified().snapshot_bytes().unwrap(),
            f.genesis
        );
        fs::write(&path, b"damaged genesis").unwrap();
        assert!(fetch_with_cache(&f.epoch, Some(&f.dir), |path, _| {
            assert_eq!(
                path,
                format!("/v1/libraries/{}?protocol=2", f.epoch.library_id)
            );
            Ok(head.clone())
        })
        .is_err());
        assert!(!f.dir.join(CHECKPOINT_FILE).exists());
        assert!(!f.dir.join(AUTHORING_FILE).exists());
    }
}
