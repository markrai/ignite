use serde::{Deserialize, Serialize};

use crate::canonical::{from_json, to_canonical_json};
use crate::content::validate_title;
use crate::error::{refuse, Result};
use crate::ids::{FolderId, LibraryId, OperationId, ReplicaId};
use crate::ops::{SyncEnvelopeV1, SyncOperationV1};

pub const NESTED_ENVELOPE_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SyncOperationV2 {
    Legacy {
        operation: SyncOperationV1,
    },
    CreateNestedFolder {
        folder_id: FolderId,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_folder_id: Option<FolderId>,
    },
    MoveFolder {
        folder_id: FolderId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_folder_id: Option<FolderId>,
    },
}

impl SyncOperationV2 {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Legacy { operation } => operation.validate(),
            Self::CreateNestedFolder {
                folder_id,
                title,
                parent_folder_id,
            } => {
                if *parent_folder_id == Some(*folder_id) {
                    refuse!("folder cannot be its own parent");
                }
                validate_title(title)
            }
            Self::MoveFolder {
                folder_id,
                parent_folder_id,
            } => {
                if *parent_folder_id == Some(*folder_id) {
                    refuse!("folder cannot be its own parent");
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncEnvelopeV2 {
    pub v: u32,
    pub operation_id: OperationId,
    pub library_id: LibraryId,
    pub replica_id: ReplicaId,
    pub client_seq: u64,
    pub operation: SyncOperationV2,
}

impl SyncEnvelopeV2 {
    pub fn validate(&self) -> Result<()> {
        if self.v != NESTED_ENVELOPE_VERSION {
            refuse!("unsupported nested envelope version {}", self.v);
        }
        if self.client_seq == 0 {
            refuse!("client_seq starts at 1");
        }
        self.operation.validate()
    }

    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        to_canonical_json(self)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let envelope: Self = from_json(bytes)?;
        envelope.validate()?;
        Ok(envelope)
    }

    pub fn from_v1(envelope: SyncEnvelopeV1) -> Result<Self> {
        envelope.validate()?;
        Ok(Self {
            v: NESTED_ENVELOPE_VERSION,
            operation_id: envelope.operation_id,
            library_id: envelope.library_id,
            replica_id: envelope.replica_id,
            client_seq: envelope.client_seq,
            operation: SyncOperationV2::Legacy {
                operation: envelope.operation,
            },
        })
    }
}
