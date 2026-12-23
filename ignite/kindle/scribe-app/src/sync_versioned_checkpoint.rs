use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sync_engine::{ConfirmedHead, ConfirmedReplay, PendingProjection, VerifiedCheckpoint};
use sync_protocol::{sha256_hex, LibraryId, OperationId, ReplicaId, Sha256Hex, SyncEnvelopeV1, SyncEnvelopeV2};

use super::versioned_journal::VersionedJournal;
use super::{
    is_within, read_json, redact, write_json, SyncConfigV1, SyncStateV1, GENESIS_FILE,
    HTTP_CONNECT_TIMEOUT, HTTP_IO_TIMEOUT, HTTP_REQUEST_DEADLINE,
};

pub const CHECKPOINT_FILE: &str = "confirmed-versioned-v1.json";
const MAX_REPLAY_BYTES: usize = 32 * 1024 * 1024;
const MAX_REPLAY_OPERATIONS: u64 = 50_000;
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
    #[serde(rename = "accept_set_page_background")]
    _accept_set_page_background: bool,
    #[serde(rename = "accept_replace_stroke_lineages")]
    _accept_replace_stroke_lineages: bool,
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
    snapshot: String,
    history: String,
    receipts: Vec<Receipt>,
}

struct Verified {
    checkpoint: VerifiedCheckpoint,
    receipts: Vec<Receipt>,
    accept_nested_folders: bool,
}

pub struct VersionedCatchUp {
    pub through: u64,
    pub accept_nested_folders: bool,
    pub projection: PendingProjection,
}

fn fetch(
    epoch: &SyncStateV1,
    mut get: impl FnMut(&str, usize) -> Result<Vec<u8>, String>,
) -> Result<Verified, String> {
    let root = format!("/v1/libraries/{}", epoch.library_id);
    let mut remaining = MAX_REPLAY_BYTES;
    let mut read = |path: &str| {
        let bytes = get(path, remaining)?;
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or("versioned replay byte limit exceeded")?;
        Ok::<_, String>(bytes)
    };
    let head: Head = serde_json::from_slice(&read(&format!("{root}?protocol=2"))?)
        .map_err(|e| e.to_string())?;
    if head.protocol_version != 2
        || head.library_id != epoch.library_id
        || head.genesis_sha256 != epoch.genesis_sha256
        || head.head_server_seq < epoch.server_cursor
        || head.head_server_seq > MAX_REPLAY_OPERATIONS
        || !matches!(head.snapshot_version, 1 | 2)
        || head.nested_folders_active != (head.snapshot_version == 2)
    {
        return Err("negotiated head does not match versioned epoch or replay limits".into());
    }
    let raw = read(&format!("{root}/genesis?protocol=2"))?;
    let genesis: Genesis<'_> = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if genesis.library_id != epoch.library_id || genesis.genesis_sha256 != epoch.genesis_sha256 {
        return Err("versioned genesis identity mismatch".into());
    }
    let target = ConfirmedHead {
        library_id: head.library_id,
        genesis_sha256: head.genesis_sha256,
        through_server_seq: head.head_server_seq,
        snapshot_version: head.snapshot_version,
        snapshot_sha256: head.snapshot_sha256,
    };
    let mut replay = ConfirmedReplay::new(target, genesis.snapshot.get().as_bytes())
        .map_err(|e| e.to_string())?;
    drop(raw);
    let mut receipts = Vec::new();
    let mut legacy_client = 0;
    while replay.through() < head.head_server_seq {
        let after = replay.through();
        let limit = PAGE_SIZE.min(head.head_server_seq - after);
        let raw = read(&format!(
            "{root}/operations?protocol=2&after={after}&limit={limit}"
        ))?;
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
            replay = replay.advance(entry.server_seq, bytes).map_err(|e| e.to_string())?;
            if let Ok(env) = SyncEnvelopeV1::parse(bytes) {
                if env.replica_id == epoch.replica_id {
                    if env.client_seq > epoch.acked_client_seq || entry.server_seq > epoch.server_cursor {
                        return Err("unexpected V1 operation after migrated baseline".into());
                    }
                    legacy_client = env.client_seq;
                }
            } else {
                let env = SyncEnvelopeV2::parse(bytes).map_err(|e| e.to_string())?;
                if env.replica_id == epoch.replica_id {
                    if env.client_seq <= epoch.acked_client_seq || entry.server_seq <= epoch.server_cursor {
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
    }
    if legacy_client != epoch.acked_client_seq {
        return Err("verified ledger does not contain migrated replica baseline".into());
    }
    Ok(Verified {
        checkpoint: replay.finish().map_err(|e| e.to_string())?,
        receipts,
        accept_nested_folders: head.accept_nested_folders,
    })
}

fn validate_receipts(
    journal: &VersionedJournal,
    verified: &Verified,
) -> Result<Vec<(u64, OperationId, u64)>, String> {
    if journal.unresolved_prep().is_some() {
        return Err("versioned PREP requires recovery before catch-up".into());
    }
    let through = verified.checkpoint.head().through_server_seq;
    let mut receipts = verified.receipts.iter().peekable();
    for accepted in journal.accepted() {
        if accepted.server_seq > through {
            if receipts.peek().is_some() {
                return Err("confirmed ledger conflicts with accepted suffix".into());
            }
            continue;
        }
        let receipt = receipts.next().ok_or("confirmed ACK has no ledger receipt")?;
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
    let head = verified.checkpoint.head();
    let epoch = journal.epoch();
    if head.library_id != epoch.library_id
        || head.genesis_sha256 != epoch.genesis_sha256
        || head.through_server_seq < epoch.server_cursor
    {
        return Err("checkpoint does not match migrated epoch".into());
    }
    let recovered = validate_receipts(journal, &verified)?;
    let record = DurableCheckpoint {
        v: 1,
        library_id: epoch.library_id,
        replica_id: epoch.replica_id,
        genesis_sha256: epoch.genesis_sha256.clone(),
        through: head.through_server_seq,
        snapshot_version: head.snapshot_version,
        snapshot_sha256: head.snapshot_sha256.clone(),
        snapshot: String::from_utf8(verified.checkpoint.snapshot_bytes().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?,
        history: String::from_utf8(verified.checkpoint.history_bytes().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?,
        receipts: verified.receipts,
    };
    let path = dir.join(CHECKPOINT_FILE);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let old: DurableCheckpoint = read_json(&path)?;
            if old.v != 1
                || old.library_id != record.library_id
                || old.replica_id != record.replica_id
                || old.genesis_sha256 != record.genesis_sha256
                || old.through > record.through
                || old.snapshot_version > record.snapshot_version
                || !record.receipts.starts_with(&old.receipts)
                || (old.through == record.through && old != record)
            {
                return Err("versioned checkpoint regressed or changed".into());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    for (client, op, server) in recovered {
        journal.acknowledge(client, op, server)?;
    }
    let projection = journal.project(verified.checkpoint.state(), record.through)?;
    write_json(dir, CHECKPOINT_FILE, &record)?;
    #[cfg(unix)]
    File::open(dir).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
    Ok(VersionedCatchUp {
        through: record.through,
        accept_nested_folders: verified.accept_nested_folders,
        projection,
    })
}

pub fn catch_up(
    root: &Path,
    dir: &Path,
    cfg: &SyncConfigV1,
) -> Result<VersionedCatchUp, String> {
    if !root.is_dir() || !dir.is_dir() || is_within(dir, root) || is_within(root, dir)
        || !super::nested_migration::migration_present(root)?
    {
        return Err("versioned catch-up requires the offline migrated library hold".into());
    }
    let mut journal = VersionedJournal::open(dir)?;
    let epoch = journal.epoch();
    let identity = crate::sync_local::read_identity(root)?.ok_or("missing library identity")?;
    if cfg.v != 1
        || cfg.server_base_url.trim_end_matches('/') != epoch.server_base_url.as_deref().unwrap_or("").trim_end_matches('/')
        || cfg.server_id != epoch.server_id
        || cfg.token.is_empty()
        || identity.library_id != epoch.library_id
        || sha256_hex(&fs::read(dir.join(GENESIS_FILE)).map_err(|e| e.to_string())?) != epoch.genesis_sha256
    {
        return Err("versioned catch-up endpoint or library identity mismatch".into());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(HTTP_CONNECT_TIMEOUT)
        .timeout_read(HTTP_IO_TIMEOUT)
        .timeout_write(HTTP_IO_TIMEOUT)
        .timeout(HTTP_REQUEST_DEADLINE)
        .redirects(0)
        .max_idle_connections(0)
        .build();
    let verified = fetch(epoch, |path, remaining| {
        let url = format!("{}{path}", cfg.server_base_url.trim_end_matches('/'));
        let response = agent.get(&url)
            .set("Authorization", &format!("Bearer {}", cfg.token))
            .call()
            .map_err(|e| redact(&e.to_string(), cfg))?;
        if response.status() != 200 {
            return Err(format!("versioned catch-up HTTP {}", response.status()));
        }
        let mut bytes = Vec::new();
        response.into_reader().take(remaining as u64 + 1)
            .read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        if bytes.len() > remaining {
            return Err("versioned replay byte limit exceeded".into());
        }
        Ok(bytes)
    })?;
    publish(dir, &mut journal, verified)
}
