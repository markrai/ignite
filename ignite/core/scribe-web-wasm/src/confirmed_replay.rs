use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sync_engine::{ConfirmedHead, ConfirmedReplay};
use sync_protocol::{LibraryId, ReplicaId, Sha256Hex, SyncEnvelopeV1, SyncEnvelopeV2};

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

#[derive(Serialize)]
struct Receipt<'a> {
    client_seq: String,
    server_seq: String,
    operation_id: sync_protocol::OperationId,
    envelope: &'a str,
}

#[derive(Serialize)]
struct ReplicaProof<'a> {
    replica_id: ReplicaId,
    operations: Vec<Receipt<'a>>,
}

#[derive(Serialize)]
struct Checkpoint<'a> {
    library_id: LibraryId,
    genesis_sha256: Sha256Hex,
    confirmed_through: String,
    snapshot_version: u32,
    snapshot_sha256: Sha256Hex,
    snapshot: String,
    history: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    replica: Option<ReplicaProof<'a>>,
}

pub(crate) fn verify(request: ReplayRequest) -> Result<String, String> {
    let seq = &request.through_server_seq;
    if seq.is_empty() || seq.len() > 20 || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid target sequence".into());
    }
    let through = seq.parse::<u64>().map_err(|e| e.to_string())?;
    let genesis: Genesis<'_> =
        serde_json::from_str(&request.genesis_response).map_err(|e| e.to_string())?;
    if genesis.library_id != request.library_id || genesis.genesis_sha256 != request.genesis_sha256
    {
        return Err("genesis response identity or hash mismatch".into());
    }
    let head = ConfirmedHead {
        library_id: request.library_id,
        genesis_sha256: request.genesis_sha256,
        through_server_seq: through,
        snapshot_version: request.snapshot_version,
        snapshot_sha256: request.snapshot_sha256,
    };
    let mut replay =
        ConfirmedReplay::new(head, genesis.snapshot.get().as_bytes()).map_err(|e| e.to_string())?;
    let mut receipts = Vec::new();
    for raw in &request.tail_responses {
        let tail: Tail<'_> = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        if tail.library_id != request.library_id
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
            if let Some(replica) = request.replica_id {
                let bytes = entry.envelope.get().as_bytes();
                let (replica_id, operation_id, client_seq) =
                    if let Ok(env) = SyncEnvelopeV1::parse(bytes) {
                        (env.replica_id, env.operation_id, env.client_seq)
                    } else {
                        let env = SyncEnvelopeV2::parse(bytes).map_err(|e| e.to_string())?;
                        (env.replica_id, env.operation_id, env.client_seq)
                    };
                if replica_id == replica {
                    receipts.push(Receipt {
                        client_seq: client_seq.to_string(),
                        server_seq: entry.server_seq.to_string(),
                        operation_id,
                        envelope: entry.envelope.get(),
                    });
                }
            }
        }
        if tail.next_after != replay.through() {
            return Err("confirmed tail cursor mismatch".into());
        }
    }
    let checkpoint = replay.finish().map_err(|e| e.to_string())?;
    let snapshot = checkpoint.snapshot_bytes().map_err(|e| e.to_string())?;
    let history = checkpoint.history_bytes().map_err(|e| e.to_string())?;
    let head = checkpoint.head();
    serde_json::to_string(&Checkpoint {
        library_id: head.library_id,
        genesis_sha256: head.genesis_sha256.clone(),
        confirmed_through: head.through_server_seq.to_string(),
        snapshot_version: head.snapshot_version,
        snapshot_sha256: head.snapshot_sha256.clone(),
        snapshot: String::from_utf8(snapshot).map_err(|e| e.to_string())?,
        history: String::from_utf8(history).map_err(|e| e.to_string())?,
        replica: request.replica_id.map(|replica_id| ReplicaProof {
            replica_id,
            operations: receipts,
        }),
    })
    .map_err(|e| e.to_string())
}
