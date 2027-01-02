use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sync_engine::{ConfirmedHead, ConfirmedReplay, ResumableCheckpoint};
use sync_protocol::{
    sha256_hex, LibraryId, OperationId, ReplicaId, Sha256Hex, SyncEnvelopeV1, SyncEnvelopeV2,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReplayRequest {
    library_id: LibraryId,
    genesis_sha256: Sha256Hex,
    through_server_seq: String,
    snapshot_version: u32,
    snapshot_sha256: Sha256Hex,
    genesis_response: String,
    tail_responses: Vec<String>,
    replica_id: Option<ReplicaId>,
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    client_seq: String,
    server_seq: String,
    operation_id: OperationId,
    envelope: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReplicaProof {
    replica_id: ReplicaId,
    operations: Vec<Receipt>,
}

#[derive(Serialize)]
struct Checkpoint {
    library_id: LibraryId,
    genesis_sha256: Sha256Hex,
    confirmed_through: String,
    snapshot_version: u32,
    snapshot_sha256: Sha256Hex,
    snapshot: String,
    history: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    replica: Option<ReplicaProof>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GenerationChunk {
    sha256: Sha256Hex,
    bytes: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Generation {
    manifest_sha256: Sha256Hex,
    manifest: String,
    chunks: Vec<GenerationChunk>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Previous {
    library_id: LibraryId,
    genesis_sha256: Sha256Hex,
    confirmed_through: String,
    snapshot_version: u32,
    snapshot_sha256: Sha256Hex,
    replica: Option<ReplicaProof>,
    generation: Generation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GenerationRequest {
    replay: ReplayRequest,
    previous: Option<Previous>,
}

#[derive(Serialize)]
struct GenerationResult {
    checkpoint: Checkpoint,
    generation: Generation,
}

fn sequence(seq: &str) -> Result<u64, String> {
    if seq.is_empty() || seq.len() > 20 || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid target sequence".into());
    }
    seq.parse::<u64>().map_err(|e| e.to_string())
}

fn restore_previous(
    previous: Previous,
    replica: Option<ReplicaId>,
    target: ConfirmedHead,
) -> Result<(ConfirmedReplay, Vec<Receipt>), String> {
    let mut chunks = BTreeMap::new();
    for chunk in previous.generation.chunks {
        if chunks.insert(chunk.sha256, chunk.bytes).is_some() {
            return Err("duplicate replay generation chunk".into());
        }
    }
    let mut used = BTreeSet::new();
    let checkpoint = ResumableCheckpoint::restore_generation(
        previous.generation.manifest.as_bytes(),
        &previous.generation.manifest_sha256,
        |hash, limit| {
            let bytes = chunks.get(hash).ok_or("missing replay generation chunk")?;
            if bytes.len() > limit {
                return Err("replay generation chunk exceeds limit".into());
            }
            used.insert(hash.clone());
            Ok(bytes.as_bytes().to_vec())
        },
    )
    .map_err(|e| e.to_string())?;
    if used.len() != chunks.len() {
        return Err("unreferenced replay generation chunk".into());
    }
    let head = checkpoint.verified().head();
    if head.library_id != previous.library_id
        || head.genesis_sha256 != previous.genesis_sha256
        || head.through_server_seq != sequence(&previous.confirmed_through)?
        || head.snapshot_version != previous.snapshot_version
        || head.snapshot_sha256 != previous.snapshot_sha256
    {
        return Err("replay generation does not match published checkpoint".into());
    }
    let receipts = match (replica, previous.replica) {
        (Some(id), Some(proof)) if proof.replica_id == id => {
            if checkpoint
                .replica_sequences()
                .get(&id)
                .copied()
                .unwrap_or(0)
                != proof.operations.len() as u64
            {
                return Err("replay generation receipt count mismatch".into());
            }
            let mut server = 0;
            for (i, receipt) in proof.operations.iter().enumerate() {
                let at = sequence(&receipt.server_seq)?;
                let client = sequence(&receipt.client_seq)?;
                let (library, actual_replica, op, actual_client) =
                    receipt_identity(&receipt.envelope)?;
                if client != i as u64 + 1
                    || at <= server
                    || at > head.through_server_seq
                    || library != head.library_id
                    || actual_replica != id
                    || actual_client != client
                    || op != receipt.operation_id
                    || !checkpoint.operation_ids().contains(&op)
                {
                    return Err("replay generation receipt identity mismatch".into());
                }
                server = at;
            }
            proof.operations
        }
        (None, None) => Vec::new(),
        _ => return Err("replay generation replica mismatch".into()),
    };
    let replay = ConfirmedReplay::resume(checkpoint, target).map_err(|e| e.to_string())?;
    Ok((replay, receipts))
}

fn receipt_identity(bytes: &str) -> Result<(LibraryId, ReplicaId, OperationId, u64), String> {
    let bytes = bytes.as_bytes();
    if let Ok(env) = SyncEnvelopeV1::parse(bytes) {
        if env.to_canonical_bytes().map_err(|e| e.to_string())? != bytes {
            return Err("noncanonical receipt".into());
        }
        Ok((
            env.library_id,
            env.replica_id,
            env.operation_id,
            env.client_seq,
        ))
    } else {
        let env = SyncEnvelopeV2::parse(bytes).map_err(|e| e.to_string())?;
        if env.to_canonical_bytes().map_err(|e| e.to_string())? != bytes {
            return Err("noncanonical receipt".into());
        }
        Ok((
            env.library_id,
            env.replica_id,
            env.operation_id,
            env.client_seq,
        ))
    }
}

fn start_replay(
    request: &ReplayRequest,
    previous: Option<Previous>,
) -> Result<(ConfirmedReplay, Vec<Receipt>), String> {
    let through = sequence(&request.through_server_seq)?;
    let head = ConfirmedHead {
        library_id: request.library_id,
        genesis_sha256: request.genesis_sha256.clone(),
        through_server_seq: through,
        snapshot_version: request.snapshot_version,
        snapshot_sha256: request.snapshot_sha256.clone(),
    };
    if let Some(previous) = previous {
        if !request.genesis_response.is_empty() {
            return Err("resumed replay must not include genesis".into());
        }
        restore_previous(previous, request.replica_id, head)
    } else {
        let genesis: Genesis<'_> =
            serde_json::from_str(&request.genesis_response).map_err(|e| e.to_string())?;
        if genesis.library_id != head.library_id || genesis.genesis_sha256 != head.genesis_sha256 {
            return Err("genesis response identity or hash mismatch".into());
        }
        Ok((
            ConfirmedReplay::new(head, genesis.snapshot.get().as_bytes())
                .map_err(|e| e.to_string())?,
            Vec::new(),
        ))
    }
}

fn advance_tail(
    mut replay: ConfirmedReplay,
    receipts: &mut Vec<Receipt>,
    library_id: LibraryId,
    replica_id: Option<ReplicaId>,
    through: u64,
    raw: &str,
) -> Result<ConfirmedReplay, String> {
    let tail: Tail<'_> = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    if tail.library_id != library_id
        || tail.head_server_seq < through
        || tail.operations.is_empty()
        || tail.operations.len() > 100
    {
        return Err("invalid confirmed tail page".into());
    }
    for entry in tail.operations {
        replay = replay
            .advance(entry.server_seq, entry.envelope.get().as_bytes())
            .map_err(|e| e.to_string())?;
        if let Some(replica) = replica_id {
            let (_, replica_id, operation_id, client_seq) = receipt_identity(entry.envelope.get())?;
            if replica_id == replica {
                receipts.push(Receipt {
                    client_seq: client_seq.to_string(),
                    server_seq: entry.server_seq.to_string(),
                    operation_id,
                    envelope: entry.envelope.get().to_owned(),
                });
            }
        }
    }
    if tail.next_after != replay.through() {
        return Err("confirmed tail cursor mismatch".into());
    }
    Ok(replay)
}

fn replay(
    request: ReplayRequest,
    previous: Option<Previous>,
) -> Result<(ResumableCheckpoint, Option<ReplicaProof>), String> {
    let through = sequence(&request.through_server_seq)?;
    let (mut replay, mut receipts) = start_replay(&request, previous)?;
    for raw in &request.tail_responses {
        replay = advance_tail(
            replay,
            &mut receipts,
            request.library_id,
            request.replica_id,
            through,
            raw,
        )?;
    }
    let checkpoint = replay.finish_resumable().map_err(|e| e.to_string())?;
    let proof = request.replica_id.map(|replica_id| ReplicaProof {
        replica_id,
        operations: receipts,
    });
    Ok((checkpoint, proof))
}

fn display_checkpoint(
    checkpoint: &ResumableCheckpoint,
    proof: Option<ReplicaProof>,
) -> Result<Checkpoint, String> {
    let checkpoint = checkpoint.verified();
    let snapshot = checkpoint.snapshot_bytes().map_err(|e| e.to_string())?;
    let history = checkpoint.history_bytes().map_err(|e| e.to_string())?;
    let head = checkpoint.head();
    Ok(Checkpoint {
        library_id: head.library_id,
        genesis_sha256: head.genesis_sha256.clone(),
        confirmed_through: head.through_server_seq.to_string(),
        snapshot_version: head.snapshot_version,
        snapshot_sha256: head.snapshot_sha256.clone(),
        snapshot: String::from_utf8(snapshot).map_err(|e| e.to_string())?,
        history: String::from_utf8(history).map_err(|e| e.to_string())?,
        replica: proof,
    })
}

pub(crate) fn verify(request: ReplayRequest) -> Result<String, String> {
    let (checkpoint, proof) = replay(request, None)?;
    serde_json::to_string(&display_checkpoint(&checkpoint, proof)?).map_err(|e| e.to_string())
}

pub(crate) fn verify_generation(request: GenerationRequest) -> Result<String, String> {
    let (checkpoint, proof) = replay(request.replay, request.previous)?;
    generation_result(checkpoint, proof)
}

fn generation_result(
    checkpoint: ResumableCheckpoint,
    proof: Option<ReplicaProof>,
) -> Result<String, String> {
    let mut chunks = BTreeMap::new();
    let manifest = checkpoint
        .write_generation(|hash, bytes| {
            let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
            chunks
                .entry(hash.clone())
                .or_insert_with(|| text.to_owned());
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    let generation = Generation {
        manifest_sha256: sha256_hex(&manifest),
        manifest: String::from_utf8(manifest).map_err(|e| e.to_string())?,
        chunks: chunks
            .into_iter()
            .map(|(sha256, bytes)| GenerationChunk { sha256, bytes })
            .collect(),
    };
    serde_json::to_string(&GenerationResult {
        checkpoint: display_checkpoint(&checkpoint, proof)?,
        generation,
    })
    .map_err(|e| e.to_string())
}

pub(crate) fn restore_generation(previous: Previous) -> Result<String, String> {
    let replica = previous.replica.as_ref().map(|proof| proof.replica_id);
    let target = ConfirmedHead {
        library_id: previous.library_id,
        genesis_sha256: previous.genesis_sha256.clone(),
        through_server_seq: sequence(&previous.confirmed_through)?,
        snapshot_version: previous.snapshot_version,
        snapshot_sha256: previous.snapshot_sha256.clone(),
    };
    let (replay, operations) = restore_previous(previous, replica, target)?;
    let checkpoint = replay.finish_resumable().map_err(|e| e.to_string())?;
    let proof = replica.map(|replica_id| ReplicaProof {
        replica_id,
        operations,
    });
    serde_json::to_string(&display_checkpoint(&checkpoint, proof)?).map_err(|e| e.to_string())
}

const STREAM_STATE_BYTES: usize = 32 * 1024 * 1024;
const STREAM_TAIL_BYTES: usize = 8 * 1024 * 1024;
const STREAM_CHECK_OPERATIONS: u64 = 1024;

struct ReplayStream {
    id: u64,
    replay: ConfirmedReplay,
    receipts: Vec<Receipt>,
    library_id: LibraryId,
    replica_id: Option<ReplicaId>,
    target: u64,
    checked_through: u64,
    unchecked_bytes: usize,
}

thread_local! {
    static ACTIVE_STREAM: RefCell<Option<ReplayStream>> = const { RefCell::new(None) };
    static STREAM_ID: Cell<u64> = const { Cell::new(0) };
}

fn charge(remaining: &mut usize, size: usize) -> Result<(), String> {
    *remaining = remaining
        .checked_sub(size)
        .ok_or("Browser replay state exceeds admission limit")?;
    Ok(())
}

fn charge_receipts(remaining: &mut usize, receipts: &[Receipt]) -> Result<(), String> {
    for receipt in receipts {
        charge(remaining, receipt.envelope.len())?;
        charge(remaining, 128)?;
    }
    Ok(())
}

fn check_stream_state(stream: &ReplayStream) -> Result<(), String> {
    let mut remaining = STREAM_STATE_BYTES;
    charge_receipts(&mut remaining, &stream.receipts)?;
    let manifest = stream
        .replay
        .write_staging_generation(|_, bytes| charge(&mut remaining, bytes.len()))
        .map_err(|e| e.to_string())?;
    charge(&mut remaining, manifest.len())
}

pub(crate) fn begin_stream(request: GenerationRequest) -> Result<String, String> {
    ACTIVE_STREAM.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_some() {
            return Err("Browser replay already in progress".into());
        }
        if !request.replay.tail_responses.is_empty() {
            return Err("Streaming replay must start without tail pages".into());
        }
        let mut remaining = STREAM_STATE_BYTES;
        charge(&mut remaining, request.replay.genesis_response.len())?;
        if let Some(previous) = &request.previous {
            charge(&mut remaining, previous.generation.manifest.len())?;
            for chunk in &previous.generation.chunks {
                charge(&mut remaining, chunk.bytes.len())?;
            }
            if let Some(proof) = &previous.replica {
                charge_receipts(&mut remaining, &proof.operations)?;
            }
        }
        let target = sequence(&request.replay.through_server_seq)?;
        let (replay, receipts) = start_replay(&request.replay, request.previous)?;
        let id = STREAM_ID.with(|id| {
            let next = id
                .get()
                .checked_add(1)
                .ok_or("Replay stream ID exhausted")?;
            id.set(next);
            Ok::<_, String>(next)
        })?;
        let stream = ReplayStream {
            id,
            checked_through: replay.through(),
            replay,
            receipts,
            library_id: request.replay.library_id,
            replica_id: request.replay.replica_id,
            target,
            unchecked_bytes: 0,
        };
        check_stream_state(&stream)?;
        *slot = Some(stream);
        Ok(id.to_string())
    })
}

fn take_stream(id: &str) -> Result<ReplayStream, String> {
    let id = sequence(id)?;
    ACTIVE_STREAM.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().map(|stream| stream.id) != Some(id) {
            return Err("Unknown browser replay stream".into());
        }
        slot.take()
            .ok_or_else(|| "Missing browser replay stream".into())
    })
}

pub(crate) fn advance_stream(id: &str, raw: &str) -> Result<String, String> {
    let mut stream = take_stream(id)?;
    if raw.len() > STREAM_TAIL_BYTES {
        return Err("Browser replay page exceeds admission limit".into());
    }
    stream.replay = advance_tail(
        stream.replay,
        &mut stream.receipts,
        stream.library_id,
        stream.replica_id,
        stream.target,
        raw,
    )?;
    stream.unchecked_bytes += raw.len();
    let through = stream.replay.through();
    if stream.unchecked_bytes >= STREAM_TAIL_BYTES
        || through - stream.checked_through >= STREAM_CHECK_OPERATIONS
    {
        check_stream_state(&stream)?;
        stream.unchecked_bytes = 0;
        stream.checked_through = through;
    }
    ACTIVE_STREAM.with(|slot| *slot.borrow_mut() = Some(stream));
    Ok(through.to_string())
}

pub(crate) fn finish_stream(id: &str) -> Result<String, String> {
    let stream = take_stream(id)?;
    check_stream_state(&stream)?;
    let checkpoint = stream
        .replay
        .finish_resumable()
        .map_err(|e| e.to_string())?;
    let proof = stream.replica_id.map(|replica_id| ReplicaProof {
        replica_id,
        operations: stream.receipts,
    });
    generation_result(checkpoint, proof)
}

pub(crate) fn abort_stream(id: &str) -> Result<String, String> {
    let id = sequence(id)?;
    ACTIVE_STREAM.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().map(|stream| stream.id) == Some(id) {
            *slot = None;
        }
    });
    Ok(String::new())
}
