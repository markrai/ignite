use std::collections::BTreeSet;

use sync_protocol::{
    LibraryId, OperationId, ReplicaId, SyncEnvelopeV1, SyncEnvelopeV2, SyncOperationV2,
    ENVELOPE_VERSION, NESTED_ENVELOPE_VERSION, NESTED_SNAPSHOT_VERSION, SNAPSHOT_VERSION,
};

use crate::{LibraryState, LibraryStateV2, Outcome, SemanticError, SemanticErrorCode};

#[derive(Clone, Debug, PartialEq)]
pub enum ProjectionState {
    V1(LibraryState),
    V2(LibraryStateV2),
}

impl ProjectionState {
    pub fn version(&self) -> u32 {
        match self {
            Self::V1(_) => SNAPSHOT_VERSION,
            Self::V2(_) => NESTED_SNAPSHOT_VERSION,
        }
    }

    pub fn library_id(&self) -> LibraryId {
        match self {
            Self::V1(state) => state.snapshot.library_id,
            Self::V2(state) => state.library_id(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthoringHead {
    pub protocol_version: u32,
    pub snapshot_version: u32,
    pub nested_folders_active: bool,
    pub accept_nested_folders: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthoringVersion {
    V1,
    V2,
}

fn invalid(message: impl std::fmt::Display) -> SemanticError {
    SemanticError::new(SemanticErrorCode::InvalidOperation, message)
}

impl AuthoringVersion {
    pub fn select(
        confirmed: &ProjectionState,
        head: AuthoringHead,
        pending_v1: bool,
        request_activation: bool,
    ) -> Result<Self, SemanticError> {
        if head.snapshot_version != confirmed.version()
            || head.nested_folders_active != (head.snapshot_version == NESTED_SNAPSHOT_VERSION)
            || !matches!(head.protocol_version, 1 | 2)
        {
            return Err(invalid(
                "refresh confirmed state and negotiated capabilities",
            ));
        }
        if head.nested_folders_active || request_activation {
            if head.protocol_version != 2 || !head.accept_nested_folders || pending_v1 {
                return Err(invalid(
                    "V2 authoring requires negotiation, gate and drained V1 outbox",
                ));
            }
            Ok(Self::V2)
        } else {
            Ok(Self::V1)
        }
    }

    pub fn encode(
        self,
        identity: EnvelopeIdentity,
        operation: SyncOperationV2,
    ) -> Result<Vec<u8>, SemanticError> {
        match self {
            Self::V1 => {
                let SyncOperationV2::Legacy { operation } = operation else {
                    return Err(invalid("nested operation requires V2"));
                };
                SyncEnvelopeV1 {
                    v: ENVELOPE_VERSION,
                    operation_id: identity.operation_id,
                    library_id: identity.library_id,
                    replica_id: identity.replica_id,
                    client_seq: identity.client_seq,
                    operation,
                }
                .to_canonical_bytes()
                .map_err(invalid)
            }
            Self::V2 => SyncEnvelopeV2 {
                v: NESTED_ENVELOPE_VERSION,
                operation_id: identity.operation_id,
                library_id: identity.library_id,
                replica_id: identity.replica_id,
                client_seq: identity.client_seq,
                operation,
            }
            .to_canonical_bytes()
            .map_err(invalid),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnvelopeIdentity {
    pub operation_id: OperationId,
    pub library_id: LibraryId,
    pub replica_id: ReplicaId,
    pub client_seq: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct PendingEnvelope<'a> {
    pub bytes: &'a [u8],
    pub accepted_server_seq: Option<u64>,
}

enum Parsed {
    V1(SyncEnvelopeV1),
    V2(SyncEnvelopeV2),
}

impl Parsed {
    fn parse(bytes: &[u8]) -> Result<Self, SemanticError> {
        if let Ok(env) = SyncEnvelopeV1::parse(bytes) {
            if env.to_canonical_bytes().map_err(invalid)? != bytes {
                return Err(invalid("noncanonical V1 outbox bytes"));
            }
            return Ok(Self::V1(env));
        }
        let env = SyncEnvelopeV2::parse(bytes).map_err(invalid)?;
        if env.to_canonical_bytes().map_err(invalid)? != bytes {
            return Err(invalid("noncanonical V2 outbox bytes"));
        }
        Ok(Self::V2(env))
    }

    fn identity(&self) -> EnvelopeIdentity {
        match self {
            Self::V1(e) => EnvelopeIdentity {
                operation_id: e.operation_id,
                library_id: e.library_id,
                replica_id: e.replica_id,
                client_seq: e.client_seq,
            },
            Self::V2(e) => EnvelopeIdentity {
                operation_id: e.operation_id,
                library_id: e.library_id,
                replica_id: e.replica_id,
                client_seq: e.client_seq,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingProjection {
    pub state: ProjectionState,
    pub outcomes: Vec<Option<Outcome>>,
}

pub fn project_pending(
    confirmed: &ProjectionState,
    confirmed_through: u64,
    replica: ReplicaId,
    rows: &[PendingEnvelope<'_>],
) -> Result<PendingProjection, SemanticError> {
    let library = confirmed.library_id();
    let mut state = confirmed.clone();
    let mut outcomes = Vec::with_capacity(rows.len());
    let mut seen = BTreeSet::new();
    let mut previous_client = 0;
    let mut previous_server = 0;
    let mut unaccepted = false;
    let mut outstanding_v1 = false;
    for (index, row) in rows.iter().enumerate() {
        let parsed = Parsed::parse(row.bytes)?;
        let id = parsed.identity();
        if id.library_id != library
            || id.replica_id != replica
            || id.client_seq <= previous_client
            || !seen.insert(id.operation_id)
        {
            return Err(invalid(format!(
                "invalid pending identity/order at row {index}"
            )));
        }
        previous_client = id.client_seq;
        if let Some(seq) = row.accepted_server_seq {
            if unaccepted || seq <= previous_server {
                return Err(invalid(format!(
                    "invalid acknowledgement order at row {index}"
                )));
            }
            previous_server = seq;
            if seq <= confirmed_through {
                outcomes.push(None);
                continue;
            }
        } else {
            unaccepted = true;
        }
        let (next, outcome) = match (state, parsed) {
            (ProjectionState::V1(current), Parsed::V1(env)) => {
                outstanding_v1 = true;
                let (next, outcome) = current.apply(&env)?;
                (ProjectionState::V1(next), outcome)
            }
            (ProjectionState::V1(current), Parsed::V2(env)) if !outstanding_v1 => {
                let (next, outcome) = LibraryStateV2::from_v1(current)?.apply(&env)?;
                (ProjectionState::V2(next), outcome)
            }
            (ProjectionState::V2(current), Parsed::V2(env)) => {
                let (next, outcome) = current.apply(&env)?;
                (ProjectionState::V2(next), outcome)
            }
            _ => {
                return Err(invalid(format!(
                    "mixed outstanding envelope versions at row {index}"
                )))
            }
        };
        state = next;
        outcomes.push(Some(outcome));
    }
    Ok(PendingProjection { state, outcomes })
}
