use serde::{Deserialize, Serialize};

use crate::{LibraryId, Sha256Hex};

pub const GENESIS_CHUNK_BYTES: usize = 1024 * 1024;
pub const GENESIS_TRANSFER_MAX_BYTES: usize = 256 * 1024 * 1024;
pub const GENESIS_ADMISSION_MAX_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisTransferCapability {
    pub v: u32,
    pub chunk_bytes: usize,
    pub max_bytes: usize,
}

impl Default for GenesisTransferCapability {
    fn default() -> Self {
        Self {
            v: 1,
            chunk_bytes: GENESIS_CHUNK_BYTES,
            max_bytes: GENESIS_ADMISSION_MAX_BYTES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisTransferInfo {
    pub v: u32,
    pub library_id: LibraryId,
    pub genesis_sha256: Sha256Hex,
    pub byte_len: usize,
}

impl GenesisTransferInfo {
    pub fn chunk_count(&self) -> Result<usize, String> {
        if self.v != 1 || self.byte_len == 0 || self.byte_len > GENESIS_TRANSFER_MAX_BYTES {
            return Err("unsupported genesis transfer size or version".into());
        }
        Ok(self.byte_len.div_ceil(GENESIS_CHUNK_BYTES))
    }

    pub fn chunk_len(&self, index: usize) -> Result<usize, String> {
        if index >= self.chunk_count()? {
            return Err("genesis chunk index out of range".into());
        }
        Ok((self.byte_len - index * GENESIS_CHUNK_BYTES).min(GENESIS_CHUNK_BYTES))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisTransferManifest {
    pub info: GenesisTransferInfo,
    pub chunks: Vec<Sha256Hex>,
}

impl GenesisTransferManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.chunks.len() != self.info.chunk_count()? {
            return Err("genesis transfer chunk count mismatch".into());
        }
        Ok(())
    }
}
