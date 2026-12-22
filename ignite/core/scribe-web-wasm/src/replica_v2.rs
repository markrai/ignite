use serde::{Deserialize, Serialize};
use sync_engine::{
    project_pending, AuthoringHead, AuthoringVersion, EnvelopeIdentity, HistoryV1, LibraryState,
    LibraryStateV2, PendingEnvelope, PendingProjection, ProjectionState,
};
use sync_protocol::{
    OperationId, ReplicaId, SyncOperationV2, SyncSnapshotV1, SyncSnapshotV2,
    NESTED_SNAPSHOT_VERSION, SNAPSHOT_VERSION,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    envelope: String,
    accepted_server_seq: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectionRequest {
    snapshot_version: u32,
    snapshot: String,
    history: String,
    confirmed_through: String,
    replica_id: ReplicaId,
    rows: Vec<Row>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    protocol_version: u32,
    snapshot_version: u32,
    nested_folders_active: bool,
    accept_nested_folders: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrepareRequest {
    projection: ProjectionRequest,
    head: Head,
    request_activation: bool,
    operation_id: OperationId,
    client_seq: String,
    operation: SyncOperationV2,
}

#[derive(Serialize)]
struct ProjectionResponse {
    snapshot_version: u32,
    snapshot: String,
    history: String,
    outcomes: Vec<Option<&'static str>>,
}

#[derive(Serialize)]
struct Prepared {
    envelope: String,
    projection: ProjectionResponse,
}

fn decimal(text: &str) -> Result<u64, String> {
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err("sequence must be decimal u64 text".into());
    }
    text.parse::<u64>().map_err(|e| e.to_string())
}

impl ProjectionRequest {
    fn confirmed(&self) -> Result<ProjectionState, String> {
        let history = HistoryV1::parse(self.history.as_bytes()).map_err(|e| e.to_string())?;
        match self.snapshot_version {
            SNAPSHOT_VERSION => {
                let state = LibraryState {
                    snapshot: SyncSnapshotV1::parse(self.snapshot.as_bytes())
                        .map_err(|e| e.to_string())?,
                    history,
                };
                state.validate().map_err(|e| e.to_string())?;
                Ok(ProjectionState::V1(state))
            }
            NESTED_SNAPSHOT_VERSION => {
                let snapshot =
                    SyncSnapshotV2::parse(self.snapshot.as_bytes()).map_err(|e| e.to_string())?;
                LibraryStateV2::from_parts(snapshot, history)
                    .map(ProjectionState::V2)
                    .map_err(|e| e.to_string())
            }
            _ => Err("unsupported confirmed snapshot version".into()),
        }
    }

    fn pending(&self) -> Result<Vec<PendingEnvelope<'_>>, String> {
        self.rows
            .iter()
            .map(|row| {
                Ok(PendingEnvelope {
                    bytes: row.envelope.as_bytes(),
                    accepted_server_seq: row
                        .accepted_server_seq
                        .as_deref()
                        .map(decimal)
                        .transpose()?,
                })
            })
            .collect()
    }
}

fn response(projected: PendingProjection) -> Result<ProjectionResponse, String> {
    let snapshot_version = projected.state.version();
    let (snapshot, history) = match projected.state {
        ProjectionState::V1(state) => (
            state.snapshot.to_canonical_bytes(),
            state.history.to_canonical_bytes(),
        ),
        ProjectionState::V2(state) => (
            state
                .snapshot()
                .map_err(|e| e.to_string())?
                .to_canonical_bytes(),
            state.history().to_canonical_bytes(),
        ),
    };
    Ok(ProjectionResponse {
        snapshot_version,
        snapshot: String::from_utf8(snapshot.map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?,
        history: String::from_utf8(history.map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?,
        outcomes: projected
            .outcomes
            .into_iter()
            .map(|outcome| outcome.map(|value| value.as_str()))
            .collect(),
    })
}

pub(crate) fn project(request: ProjectionRequest) -> Result<String, String> {
    let confirmed = request.confirmed()?;
    let projected = project_pending(
        &confirmed,
        decimal(&request.confirmed_through)?,
        request.replica_id,
        &request.pending()?,
    )
    .map_err(|e| e.to_string())?;
    serde_json::to_string(&response(projected)?).map_err(|e| e.to_string())
}

pub(crate) fn prepare(request: PrepareRequest) -> Result<String, String> {
    let confirmed = request.projection.confirmed()?;
    let through = decimal(&request.projection.confirmed_through)?;
    let replica = request.projection.replica_id;
    let mut rows = request.projection.pending()?;
    let previous =
        project_pending(&confirmed, through, replica, &rows).map_err(|e| e.to_string())?;
    let pending_v1 = previous.state.version() == SNAPSHOT_VERSION
        && previous.outcomes.iter().any(Option::is_some);
    let pending_v2 = previous.state.version() == NESTED_SNAPSHOT_VERSION;
    let head = AuthoringHead {
        protocol_version: request.head.protocol_version,
        snapshot_version: request.head.snapshot_version,
        nested_folders_active: request.head.nested_folders_active,
        accept_nested_folders: request.head.accept_nested_folders,
    };
    let version = AuthoringVersion::select(
        &confirmed,
        head,
        pending_v1,
        request.request_activation || pending_v2,
    )
    .map_err(|e| e.to_string())?;
    let identity = EnvelopeIdentity {
        operation_id: request.operation_id,
        library_id: confirmed.library_id(),
        replica_id: replica,
        client_seq: crate::parse_client_seq(&request.client_seq)?,
    };
    let envelope = version
        .encode(identity, request.operation)
        .map_err(|e| e.to_string())?;
    rows.push(PendingEnvelope {
        bytes: &envelope,
        accepted_server_seq: None,
    });
    let projected =
        project_pending(&confirmed, through, replica, &rows).map_err(|e| e.to_string())?;
    serde_json::to_string(&Prepared {
        envelope: String::from_utf8(envelope).map_err(|e| e.to_string())?,
        projection: response(projected)?,
    })
    .map_err(|e| e.to_string())
}
