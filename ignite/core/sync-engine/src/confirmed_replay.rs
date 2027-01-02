mod generation;

pub use generation::CHECKPOINT_COMPONENT_MAX_BYTES;

use std::collections::{BTreeMap, BTreeSet};

use sync_protocol::{
    from_json, sha256_hex, snapshot_sha256, LibraryId, OperationId, ReplicaId, Sha256Hex,
    SyncEnvelopeV1, SyncEnvelopeV2, SyncSnapshotV1, SyncSnapshotV2, NESTED_SNAPSHOT_VERSION,
    SNAPSHOT_VERSION,
};

use crate::{LibraryState, LibraryStateV2, ProjectionState, SemanticError, SemanticErrorCode};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedHead {
    pub library_id: LibraryId,
    pub genesis_sha256: Sha256Hex,
    pub through_server_seq: u64,
    pub snapshot_version: u32,
    pub snapshot_sha256: Sha256Hex,
}

pub struct ConfirmedReplay {
    head: ConfirmedHead,
    through: u64,
    state: ProjectionState,
    operations: BTreeSet<OperationId>,
    replicas: BTreeMap<ReplicaId, u64>,
}

pub struct VerifiedCheckpoint {
    head: ConfirmedHead,
    state: ProjectionState,
}

pub struct ResumableCheckpoint {
    verified: VerifiedCheckpoint,
    operations: BTreeSet<OperationId>,
    replicas: BTreeMap<ReplicaId, u64>,
}

fn invalid(message: impl std::fmt::Display) -> SemanticError {
    SemanticError::new(SemanticErrorCode::InvalidState, message)
}

impl ConfirmedReplay {
    pub fn new(head: ConfirmedHead, genesis: &[u8]) -> Result<Self, SemanticError> {
        if !matches!(
            head.snapshot_version,
            SNAPSHOT_VERSION | NESTED_SNAPSHOT_VERSION
        ) || sha256_hex(genesis) != head.genesis_sha256
        {
            return Err(invalid(
                "unsupported target version or genesis hash mismatch",
            ));
        }
        #[derive(serde::Deserialize)]
        struct Header {
            v: u32,
        }
        let header: Header = from_json(genesis).map_err(invalid)?;
        let state = match header.v {
            SNAPSHOT_VERSION => {
                let snapshot = SyncSnapshotV1::parse(genesis).map_err(invalid)?;
                if snapshot.to_canonical_bytes().map_err(invalid)? != genesis {
                    return Err(invalid("noncanonical V1 genesis"));
                }
                ProjectionState::V1(LibraryState::genesis(snapshot)?)
            }
            NESTED_SNAPSHOT_VERSION => {
                let snapshot = SyncSnapshotV2::parse(genesis).map_err(invalid)?;
                if snapshot.to_canonical_bytes().map_err(invalid)? != genesis {
                    return Err(invalid("noncanonical V2 genesis"));
                }
                ProjectionState::V2(LibraryStateV2::genesis(snapshot)?)
            }
            _ => return Err(invalid("unsupported genesis version")),
        };
        if state.library_id() != head.library_id || state.version() > head.snapshot_version {
            return Err(invalid("genesis library or version mismatch"));
        }
        Ok(Self {
            head,
            through: 0,
            state,
            operations: BTreeSet::new(),
            replicas: BTreeMap::new(),
        })
    }

    pub fn resume(
        checkpoint: ResumableCheckpoint,
        head: ConfirmedHead,
    ) -> Result<Self, SemanticError> {
        let previous = &checkpoint.verified.head;
        if !matches!(
            head.snapshot_version,
            SNAPSHOT_VERSION | NESTED_SNAPSHOT_VERSION
        ) || head.library_id != previous.library_id
            || head.genesis_sha256 != previous.genesis_sha256
            || head.through_server_seq < previous.through_server_seq
            || head.snapshot_version < previous.snapshot_version
            || (head.through_server_seq == previous.through_server_seq && &head != previous)
        {
            return Err(invalid(
                "resumed replay target conflicts with verified checkpoint",
            ));
        }
        Ok(Self {
            through: previous.through_server_seq,
            head,
            state: checkpoint.verified.state,
            operations: checkpoint.operations,
            replicas: checkpoint.replicas,
        })
    }

    pub fn retarget_staging(mut self, head: ConfirmedHead) -> Result<Self, SemanticError> {
        if !matches!(
            head.snapshot_version,
            SNAPSHOT_VERSION | NESTED_SNAPSHOT_VERSION
        ) || head.library_id != self.head.library_id
            || head.genesis_sha256 != self.head.genesis_sha256
            || head.through_server_seq < self.head.through_server_seq
            || head.snapshot_version < self.head.snapshot_version
            || (head.through_server_seq == self.head.through_server_seq && head != self.head)
        {
            return Err(invalid(
                "staging replay target conflicts with captured head",
            ));
        }
        self.head = head;
        Ok(self)
    }

    pub fn through(&self) -> u64 {
        self.through
    }

    fn record(
        &mut self,
        library: LibraryId,
        replica: ReplicaId,
        operation: OperationId,
        sequence: u64,
    ) -> Result<(), SemanticError> {
        if library != self.head.library_id || !self.operations.insert(operation) {
            return Err(invalid("wrong library or duplicate confirmed operation"));
        }
        let last = self.replicas.entry(replica).or_insert(0);
        if last.checked_add(1) != Some(sequence) {
            return Err(invalid("confirmed replica sequence gap or duplicate"));
        }
        *last = sequence;
        Ok(())
    }

    pub fn advance(mut self, server_seq: u64, bytes: &[u8]) -> Result<Self, SemanticError> {
        if self.through.checked_add(1) != Some(server_seq)
            || server_seq > self.head.through_server_seq
        {
            return Err(invalid("confirmed server sequence gap or past target"));
        }
        if let Ok(env) = SyncEnvelopeV1::parse(bytes) {
            if env.to_canonical_bytes().map_err(invalid)? != bytes {
                return Err(invalid("noncanonical V1 confirmed envelope"));
            }
            self.record(
                env.library_id,
                env.replica_id,
                env.operation_id,
                env.client_seq,
            )?;
            let ProjectionState::V1(state) = &mut self.state else {
                return Err(invalid("V1 envelope after nested activation"));
            };
            state.apply_in_place(&env)?;
        } else {
            let env = SyncEnvelopeV2::parse(bytes).map_err(invalid)?;
            if env.to_canonical_bytes().map_err(invalid)? != bytes {
                return Err(invalid("noncanonical V2 confirmed envelope"));
            }
            if self.head.snapshot_version != NESTED_SNAPSHOT_VERSION {
                return Err(invalid("V2 envelope before flat target head"));
            }
            self.record(
                env.library_id,
                env.replica_id,
                env.operation_id,
                env.client_seq,
            )?;
            self.state = match self.state {
                ProjectionState::V1(state) => {
                    let mut state = LibraryStateV2::from_v1(state)?;
                    state.advance(&env)?;
                    ProjectionState::V2(state)
                }
                ProjectionState::V2(mut state) => {
                    state.advance(&env)?;
                    ProjectionState::V2(state)
                }
            };
        }
        self.through = server_seq;
        Ok(self)
    }

    pub fn finish(self) -> Result<VerifiedCheckpoint, SemanticError> {
        Ok(self.finish_resumable()?.verified)
    }

    pub fn finish_resumable(self) -> Result<ResumableCheckpoint, SemanticError> {
        if self.through != self.head.through_server_seq
            || self.state.version() != self.head.snapshot_version
        {
            return Err(invalid(
                "confirmed replay did not reach target sequence and version",
            ));
        }
        let digest = match &self.state {
            ProjectionState::V1(state) => snapshot_sha256(&state.snapshot).map_err(invalid)?,
            ProjectionState::V2(state) => state.snapshot_sha256()?,
        };
        if digest != self.head.snapshot_sha256 {
            return Err(invalid("confirmed replay snapshot hash mismatch"));
        }
        Ok(ResumableCheckpoint {
            verified: VerifiedCheckpoint {
                head: self.head,
                state: self.state,
            },
            operations: self.operations,
            replicas: self.replicas,
        })
    }
}

fn snapshot_bytes(state: &ProjectionState) -> Result<Vec<u8>, SemanticError> {
    match state {
        ProjectionState::V1(state) => state.snapshot.to_canonical_bytes().map_err(invalid),
        ProjectionState::V2(state) => state.snapshot_bytes(),
    }
}

impl ResumableCheckpoint {
    pub fn into_verified(self) -> VerifiedCheckpoint {
        self.verified
    }

    pub fn verified(&self) -> &VerifiedCheckpoint {
        &self.verified
    }

    pub fn operation_ids(&self) -> &BTreeSet<OperationId> {
        &self.operations
    }

    pub fn replica_sequences(&self) -> &BTreeMap<ReplicaId, u64> {
        &self.replicas
    }
}

impl VerifiedCheckpoint {
    pub fn head(&self) -> &ConfirmedHead {
        &self.head
    }

    pub fn state(&self) -> &ProjectionState {
        &self.state
    }

    pub fn snapshot_bytes(&self) -> Result<Vec<u8>, SemanticError> {
        snapshot_bytes(&self.state)
    }

    pub fn history_bytes(&self) -> Result<Vec<u8>, SemanticError> {
        match &self.state {
            ProjectionState::V1(state) => state.history.to_canonical_bytes(),
            ProjectionState::V2(state) => state.history().to_canonical_bytes(),
        }
    }

    pub fn into_state(self) -> ProjectionState {
        self.state
    }
}
