use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sync_protocol::{
    to_canonical_json, FolderId, NotebookId, PageId, PageSpace, SnapshotFolder, SnapshotFolderV2,
    SnapshotNotebook, SnapshotPage,
};

use super::*;
use crate::HistoryV1;

pub const CHECKPOINT_COMPONENT_MAX_BYTES: usize = 16 * 1024 * 1024;
const CHUNK_LIMIT: usize = CHECKPOINT_COMPONENT_MAX_BYTES;
const INDEX_ENTRIES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Verified,
    Staging,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageRef {
    page_id: PageId,
    sha256: Sha256Hex,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotebookRef {
    notebook_id: NotebookId,
    title: String,
    pages: Vec<PageRef>,
    folder_id: Option<FolderId>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    v: u32,
    kind: Kind,
    target: ConfirmedHead,
    through: u64,
    snapshot_version: u32,
    snapshot_sha256: Sha256Hex,
    page_space: PageSpace,
    notebooks: Vec<NotebookRef>,
    folders: Vec<SnapshotFolderV2>,
    history: Sha256Hex,
    operations: Vec<Sha256Hex>,
    replicas: Vec<Sha256Hex>,
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, SemanticError> {
    let bytes = to_canonical_json(value).map_err(invalid)?;
    if bytes.len() > CHUNK_LIMIT {
        return Err(invalid("checkpoint component exceeds bounded chunk size"));
    }
    Ok(bytes)
}

fn decode<T: Serialize + DeserializeOwned>(bytes: &[u8]) -> Result<T, SemanticError> {
    if bytes.len() > CHUNK_LIMIT {
        return Err(invalid("checkpoint component exceeds bounded chunk size"));
    }
    let value: T = from_json(bytes).map_err(invalid)?;
    if encode(&value)? != bytes {
        return Err(invalid("noncanonical checkpoint component"));
    }
    Ok(value)
}

fn put<T: Serialize>(
    value: &T,
    write: &mut impl FnMut(&Sha256Hex, &[u8]) -> Result<(), String>,
) -> Result<Sha256Hex, SemanticError> {
    let bytes = encode(value)?;
    let hash = sha256_hex(&bytes);
    write(&hash, &bytes).map_err(invalid)?;
    Ok(hash)
}

fn get<T: Serialize + DeserializeOwned>(
    hash: &Sha256Hex,
    read: &mut impl FnMut(&Sha256Hex, usize) -> Result<Vec<u8>, String>,
) -> Result<T, SemanticError> {
    let bytes = read(hash, CHUNK_LIMIT).map_err(invalid)?;
    if bytes.len() > CHUNK_LIMIT || sha256_hex(&bytes) != *hash {
        return Err(invalid("checkpoint component digest or size mismatch"));
    }
    decode(&bytes)
}

fn digest(state: &ProjectionState) -> Result<Sha256Hex, SemanticError> {
    match state {
        ProjectionState::V1(state) => snapshot_sha256(&state.snapshot).map_err(invalid),
        ProjectionState::V2(state) => state.snapshot_sha256(),
    }
}

fn persist_index<T: Serialize>(
    values: impl Iterator<Item = T>,
    write: &mut impl FnMut(&Sha256Hex, &[u8]) -> Result<(), String>,
) -> Result<Vec<Sha256Hex>, SemanticError> {
    let mut hashes = Vec::new();
    let mut batch = Vec::with_capacity(INDEX_ENTRIES);
    for value in values {
        batch.push(value);
        if batch.len() == INDEX_ENTRIES {
            hashes.push(put(&batch, write)?);
            batch.clear();
        }
    }
    if !batch.is_empty() {
        hashes.push(put(&batch, write)?);
    }
    Ok(hashes)
}

fn load_index<T: Serialize + DeserializeOwned>(
    hashes: &[Sha256Hex],
    read: &mut impl FnMut(&Sha256Hex, usize) -> Result<Vec<u8>, String>,
    mut visit: impl FnMut(T) -> Result<(), SemanticError>,
) -> Result<(), SemanticError> {
    for (i, hash) in hashes.iter().enumerate() {
        let batch: Vec<T> = get(hash, read)?;
        if batch.is_empty()
            || batch.len() > INDEX_ENTRIES
            || (i + 1 < hashes.len() && batch.len() != INDEX_ENTRIES)
        {
            return Err(invalid("invalid checkpoint identity chunk length"));
        }
        for value in batch {
            visit(value)?;
        }
    }
    Ok(())
}

struct Parts<'a> {
    kind: Kind,
    target: &'a ConfirmedHead,
    through: u64,
    state: &'a ProjectionState,
    operations: &'a BTreeSet<OperationId>,
    replicas: &'a BTreeMap<ReplicaId, u64>,
}

fn persist(
    parts: Parts<'_>,
    mut write: impl FnMut(&Sha256Hex, &[u8]) -> Result<(), String>,
) -> Result<Vec<u8>, SemanticError> {
    let (space, notebooks, folders, history) = match parts.state {
        ProjectionState::V1(state) => {
            state.validate()?;
            (
                state.snapshot.page_space,
                state.snapshot.notebooks.as_slice(),
                state
                    .snapshot
                    .folders
                    .iter()
                    .map(|f| SnapshotFolderV2 {
                        folder_id: f.folder_id,
                        title: f.title.clone(),
                        parent_folder_id: None,
                    })
                    .collect(),
                &state.history,
            )
        }
        ProjectionState::V2(state) => {
            let view = state.snapshot_view()?;
            (
                *view.page_space,
                view.notebooks,
                view.folders,
                state.history(),
            )
        }
    };
    let mut refs = Vec::with_capacity(notebooks.len());
    for notebook in notebooks {
        let mut pages = Vec::with_capacity(notebook.pages.len());
        for page in &notebook.pages {
            pages.push(PageRef {
                page_id: page.page_id,
                sha256: put(page, &mut write)?,
            });
        }
        refs.push(NotebookRef {
            notebook_id: notebook.notebook_id,
            title: notebook.title.clone(),
            pages,
            folder_id: notebook.folder_id,
        });
    }
    encode(&Manifest {
        v: 1,
        kind: parts.kind,
        target: parts.target.clone(),
        through: parts.through,
        snapshot_version: parts.state.version(),
        snapshot_sha256: digest(parts.state)?,
        page_space: space,
        notebooks: refs,
        folders,
        history: put(history, &mut write)?,
        operations: persist_index(parts.operations.iter().copied(), &mut write)?,
        replicas: persist_index(
            parts.replicas.iter().map(|(id, seq)| (*id, *seq)),
            &mut write,
        )?,
    })
}

fn restore(
    bytes: &[u8],
    trusted_manifest: &Sha256Hex,
    kind: Kind,
    mut read: impl FnMut(&Sha256Hex, usize) -> Result<Vec<u8>, String>,
) -> Result<ConfirmedReplay, SemanticError> {
    if sha256_hex(bytes) != *trusted_manifest {
        return Err(invalid("checkpoint manifest digest mismatch"));
    }
    let manifest: Manifest = decode(bytes)?;
    if manifest.v != 1
        || manifest.kind != kind
        || !matches!(
            manifest.target.snapshot_version,
            SNAPSHOT_VERSION | NESTED_SNAPSHOT_VERSION
        )
        || !matches!(
            manifest.snapshot_version,
            SNAPSHOT_VERSION | NESTED_SNAPSHOT_VERSION
        )
        || manifest.snapshot_version > manifest.target.snapshot_version
        || manifest.through > manifest.target.through_server_seq
        || (kind == Kind::Verified
            && (manifest.through != manifest.target.through_server_seq
                || manifest.snapshot_version != manifest.target.snapshot_version
                || manifest.snapshot_sha256 != manifest.target.snapshot_sha256))
    {
        return Err(invalid("invalid checkpoint generation binding"));
    }
    let mut operations = BTreeSet::new();
    load_index(&manifest.operations, &mut read, |id: OperationId| {
        if operations.last().is_some_and(|last| *last >= id) || !operations.insert(id) {
            return Err(invalid("duplicate or unordered checkpoint operation ID"));
        }
        Ok(())
    })?;
    let mut replicas = BTreeMap::new();
    let mut total = 0_u64;
    load_index(
        &manifest.replicas,
        &mut read,
        |(id, seq): (ReplicaId, u64)| {
            if seq == 0
                || replicas
                    .last_key_value()
                    .is_some_and(|(last, _)| *last >= id)
            {
                return Err(invalid("invalid checkpoint replica sequence index"));
            }
            total = total
                .checked_add(seq)
                .ok_or_else(|| invalid("checkpoint sequence overflow"))?;
            replicas.insert(id, seq);
            Ok(())
        },
    )?;
    if total != manifest.through || operations.len() as u64 != manifest.through {
        return Err(invalid("checkpoint identity count does not match cursor"));
    }
    let history: HistoryV1 = get(&manifest.history, &mut read)?;
    let mut notebooks = Vec::with_capacity(manifest.notebooks.len());
    for notebook in manifest.notebooks {
        let mut pages = Vec::with_capacity(notebook.pages.len());
        for reference in notebook.pages {
            let page: SnapshotPage = get(&reference.sha256, &mut read)?;
            if page.page_id != reference.page_id {
                return Err(invalid("checkpoint page identity mismatch"));
            }
            pages.push(page);
        }
        notebooks.push(SnapshotNotebook {
            notebook_id: notebook.notebook_id,
            title: notebook.title,
            pages,
            folder_id: notebook.folder_id,
        });
    }
    let state = if manifest.snapshot_version == SNAPSHOT_VERSION {
        if manifest
            .folders
            .iter()
            .any(|folder| folder.parent_folder_id.is_some())
        {
            return Err(invalid("flat checkpoint contains nested folders"));
        }
        let state = LibraryState {
            snapshot: SyncSnapshotV1 {
                v: SNAPSHOT_VERSION,
                library_id: manifest.target.library_id,
                page_space: manifest.page_space,
                notebooks,
                folders: manifest
                    .folders
                    .into_iter()
                    .map(|folder| SnapshotFolder {
                        folder_id: folder.folder_id,
                        title: folder.title,
                    })
                    .collect(),
            },
            history,
        };
        state.validate()?;
        ProjectionState::V1(state)
    } else {
        ProjectionState::V2(LibraryStateV2::from_parts(
            SyncSnapshotV2 {
                v: NESTED_SNAPSHOT_VERSION,
                library_id: manifest.target.library_id,
                page_space: manifest.page_space,
                notebooks,
                folders: manifest.folders,
            },
            history,
        )?)
    };
    if digest(&state)? != manifest.snapshot_sha256 {
        return Err(invalid("checkpoint reconstructed snapshot digest mismatch"));
    }
    Ok(ConfirmedReplay {
        head: manifest.target,
        through: manifest.through,
        state,
        operations,
        replicas,
    })
}

impl ResumableCheckpoint {
    pub fn write_generation(
        &self,
        write: impl FnMut(&Sha256Hex, &[u8]) -> Result<(), String>,
    ) -> Result<Vec<u8>, SemanticError> {
        persist(
            Parts {
                kind: Kind::Verified,
                target: self.verified.head(),
                through: self.verified.head().through_server_seq,
                state: self.verified.state(),
                operations: &self.operations,
                replicas: &self.replicas,
            },
            write,
        )
    }

    pub fn restore_generation(
        bytes: &[u8],
        trusted_manifest: &Sha256Hex,
        read: impl FnMut(&Sha256Hex, usize) -> Result<Vec<u8>, String>,
    ) -> Result<Self, SemanticError> {
        restore(bytes, trusted_manifest, Kind::Verified, read)?.finish_resumable()
    }
}

impl ConfirmedReplay {
    pub fn write_staging_generation(
        &self,
        write: impl FnMut(&Sha256Hex, &[u8]) -> Result<(), String>,
    ) -> Result<Vec<u8>, SemanticError> {
        persist(
            Parts {
                kind: Kind::Staging,
                target: &self.head,
                through: self.through,
                state: &self.state,
                operations: &self.operations,
                replicas: &self.replicas,
            },
            write,
        )
    }

    pub fn restore_staging_generation(
        bytes: &[u8],
        trusted_manifest: &Sha256Hex,
        target: &ConfirmedHead,
        read: impl FnMut(&Sha256Hex, usize) -> Result<Vec<u8>, String>,
    ) -> Result<Self, SemanticError> {
        let replay = restore(bytes, trusted_manifest, Kind::Staging, read)?;
        if &replay.head != target {
            return Err(invalid("staging generation target changed"));
        }
        Ok(replay)
    }
}
