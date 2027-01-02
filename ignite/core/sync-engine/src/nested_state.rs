use std::collections::BTreeSet;

use serde::Serialize;
use sync_protocol::{
    canonical_sha256, to_canonical_json, FolderHierarchy, FolderHierarchyError, FolderId,
    LibraryId, PageSpace, Sha256Hex, SnapshotFolder, SnapshotFolderV2, SnapshotNotebook,
    SyncEnvelopeV1, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2, SyncSnapshotV1,
    SyncSnapshotV2, ENVELOPE_VERSION, NESTED_SNAPSHOT_VERSION, SNAPSHOT_VERSION,
};

use crate::{HistoryV1, LibraryState, Outcome, SemanticError, SemanticErrorCode as C};

#[derive(Clone, Debug, PartialEq)]
pub struct LibraryStateV2 {
    base: LibraryState,
    hierarchy: FolderHierarchy,
}

#[derive(Serialize)]
pub(crate) struct SnapshotView<'a> {
    v: u32,
    library_id: LibraryId,
    pub(crate) page_space: &'a PageSpace,
    pub(crate) notebooks: &'a [SnapshotNotebook],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) folders: Vec<SnapshotFolderV2>,
}

fn hierarchy_error(error: FolderHierarchyError) -> SemanticError {
    let code = match error {
        FolderHierarchyError::DuplicateFolder(_) => C::DuplicateFolder,
        FolderHierarchyError::UnknownFolder(_) => C::UnknownFolder,
        FolderHierarchyError::Cycle(_) | FolderHierarchyError::DepthExceeded(_) => {
            C::InvalidOperation
        }
    };
    SemanticError::new(code, error)
}

impl LibraryStateV2 {
    fn split(snapshot: SyncSnapshotV2) -> Result<(SyncSnapshotV1, FolderHierarchy), SemanticError> {
        snapshot
            .validate()
            .map_err(|e| SemanticError::new(C::InvalidState, e))?;
        let hierarchy = snapshot
            .hierarchy()
            .map_err(|e| SemanticError::new(C::InvalidState, e))?;
        let base = SyncSnapshotV1 {
            v: SNAPSHOT_VERSION,
            library_id: snapshot.library_id,
            page_space: snapshot.page_space,
            notebooks: snapshot.notebooks,
            folders: snapshot
                .folders
                .into_iter()
                .map(|f| SnapshotFolder {
                    folder_id: f.folder_id,
                    title: f.title,
                })
                .collect(),
        };
        Ok((base, hierarchy))
    }

    pub fn genesis(snapshot: SyncSnapshotV2) -> Result<Self, SemanticError> {
        let (base, hierarchy) = Self::split(snapshot)?;
        Ok(Self {
            base: LibraryState::genesis(base)?,
            hierarchy,
        })
    }

    pub fn from_parts(snapshot: SyncSnapshotV2, history: HistoryV1) -> Result<Self, SemanticError> {
        let (snapshot, hierarchy) = Self::split(snapshot)?;
        let base = LibraryState { snapshot, history };
        base.validate()?;
        Ok(Self { base, hierarchy })
    }

    pub fn from_v1(state: LibraryState) -> Result<Self, SemanticError> {
        state.validate()?;
        let entries = state.snapshot.folders.iter().map(|f| (f.folder_id, None));
        let hierarchy = FolderHierarchy::from_parents(entries).map_err(hierarchy_error)?;
        Ok(Self {
            base: state,
            hierarchy,
        })
    }

    pub fn snapshot(&self) -> Result<SyncSnapshotV2, SemanticError> {
        let mut snapshot = SyncSnapshotV2::from_v1(self.base.snapshot.clone())
            .map_err(|e| SemanticError::new(C::InvalidState, e))?;
        for folder in &mut snapshot.folders {
            folder.parent_folder_id = self
                .hierarchy
                .parent(folder.folder_id)
                .map_err(hierarchy_error)?;
        }
        snapshot
            .validate()
            .map_err(|e| SemanticError::new(C::InvalidState, e))?;
        Ok(snapshot)
    }

    pub fn into_snapshot(self) -> Result<SyncSnapshotV2, SemanticError> {
        let Self { base, hierarchy } = self;
        let mut snapshot = SyncSnapshotV2::from_v1(base.snapshot)
            .map_err(|e| SemanticError::new(C::InvalidState, e))?;
        for folder in &mut snapshot.folders {
            folder.parent_folder_id = hierarchy
                .parent(folder.folder_id)
                .map_err(hierarchy_error)?;
        }
        snapshot
            .validate()
            .map_err(|e| SemanticError::new(C::InvalidState, e))?;
        Ok(snapshot)
    }

    pub(crate) fn snapshot_view(&self) -> Result<SnapshotView<'_>, SemanticError> {
        self.base.validate()?;
        self.hierarchy.validate().map_err(hierarchy_error)?;
        let folders = self
            .base
            .snapshot
            .folders
            .iter()
            .map(|folder| {
                Ok(SnapshotFolderV2 {
                    folder_id: folder.folder_id,
                    title: folder.title.clone(),
                    parent_folder_id: self
                        .hierarchy
                        .parent(folder.folder_id)
                        .map_err(hierarchy_error)?,
                })
            })
            .collect::<Result<Vec<_>, SemanticError>>()?;
        let hierarchy = FolderHierarchy::from_parents(
            folders.iter().map(|f| (f.folder_id, f.parent_folder_id)),
        )
        .map_err(hierarchy_error)?;
        if hierarchy != self.hierarchy {
            return Err(SemanticError::new(
                C::InvalidState,
                "folder hierarchy mismatch",
            ));
        }
        Ok(SnapshotView {
            v: NESTED_SNAPSHOT_VERSION,
            library_id: self.base.snapshot.library_id,
            page_space: &self.base.snapshot.page_space,
            notebooks: &self.base.snapshot.notebooks,
            folders,
        })
    }

    pub fn snapshot_bytes(&self) -> Result<Vec<u8>, SemanticError> {
        to_canonical_json(&self.snapshot_view()?)
            .map_err(|e| SemanticError::new(C::InvalidState, e))
    }

    pub fn snapshot_sha256(&self) -> Result<Sha256Hex, SemanticError> {
        canonical_sha256(&self.snapshot_view()?).map_err(|e| SemanticError::new(C::InvalidState, e))
    }

    pub fn library_id(&self) -> sync_protocol::LibraryId {
        self.base.snapshot.library_id
    }

    pub fn notebooks(&self) -> &[SnapshotNotebook] {
        &self.base.snapshot.notebooks
    }

    pub fn history(&self) -> &HistoryV1 {
        &self.base.history
    }

    pub fn apply(&self, env: &SyncEnvelopeV2) -> Result<(Self, Outcome), SemanticError> {
        self.clone().apply_owned(env)
    }

    pub fn apply_owned(mut self, env: &SyncEnvelopeV2) -> Result<(Self, Outcome), SemanticError> {
        let outcome = self.advance(env)?;
        Ok((self, outcome))
    }

    pub(crate) fn advance(&mut self, env: &SyncEnvelopeV2) -> Result<Outcome, SemanticError> {
        env.validate()
            .map_err(|e| SemanticError::new(C::InvalidOperation, e))?;
        if env.library_id != self.base.snapshot.library_id {
            return Err(SemanticError::new(C::WrongLibrary, "wrong library"));
        }

        match &env.operation {
            SyncOperationV2::Legacy { operation } => self.apply_legacy(env, operation.clone()),
            SyncOperationV2::CreateNestedFolder {
                folder_id,
                title,
                parent_folder_id,
            } => self.create(env, *folder_id, title.clone(), *parent_folder_id),
            SyncOperationV2::MoveFolder {
                folder_id,
                parent_folder_id,
            } => self.move_folder(*folder_id, *parent_folder_id),
        }
    }

    fn base_apply(
        &mut self,
        env: &SyncEnvelopeV2,
        operation: SyncOperationV1,
    ) -> Result<Outcome, SemanticError> {
        self.base.apply_in_place(&SyncEnvelopeV1 {
            v: ENVELOPE_VERSION,
            operation_id: env.operation_id,
            library_id: env.library_id,
            replica_id: env.replica_id,
            client_seq: env.client_seq,
            operation,
        })
    }

    fn create(
        &mut self,
        env: &SyncEnvelopeV2,
        folder_id: FolderId,
        title: String,
        parent: Option<FolderId>,
    ) -> Result<Outcome, SemanticError> {
        if self.base.history.deleted_folders.contains(&folder_id) {
            return Err(SemanticError::new(
                C::DuplicateFolder,
                format!("folder {folder_id} already used"),
            ));
        }
        self.hierarchy
            .insert(folder_id, parent)
            .map_err(hierarchy_error)?;
        self.base_apply(env, SyncOperationV1::CreateFolder { folder_id, title })
    }

    fn move_folder(
        &mut self,
        folder_id: FolderId,
        parent: Option<FolderId>,
    ) -> Result<Outcome, SemanticError> {
        if self.base.history.deleted_folders.contains(&folder_id) {
            return Ok(Outcome::NoOp("folder deleted"));
        }
        self.hierarchy.parent(folder_id).map_err(hierarchy_error)?;
        if parent.is_some_and(|id| self.base.history.deleted_folders.contains(&id)) {
            return Ok(Outcome::NoOp("destination folder deleted"));
        }
        self.hierarchy
            .move_folder(folder_id, parent)
            .map_err(hierarchy_error)?;
        Ok(Outcome::Applied)
    }

    fn apply_legacy(
        &mut self,
        env: &SyncEnvelopeV2,
        operation: SyncOperationV1,
    ) -> Result<Outcome, SemanticError> {
        match operation {
            SyncOperationV1::CreateFolder { folder_id, title } => {
                self.create(env, folder_id, title, None)
            }
            SyncOperationV1::DeleteFolder { folder_id } => self.delete(env, folder_id),
            other => self.base_apply(env, other),
        }
    }

    fn delete(
        &mut self,
        env: &SyncEnvelopeV2,
        folder_id: FolderId,
    ) -> Result<Outcome, SemanticError> {
        let operation = SyncOperationV1::DeleteFolder { folder_id };
        if self.base.history.deleted_folders.contains(&folder_id) {
            return self.base_apply(env, operation);
        }
        let parent = self.hierarchy.parent(folder_id).map_err(hierarchy_error)?;
        let members: BTreeSet<_> = self
            .base
            .snapshot
            .notebooks
            .iter()
            .filter(|n| n.folder_id == Some(folder_id))
            .map(|n| n.notebook_id)
            .collect();
        let outcome = self.base_apply(env, operation)?;
        self.hierarchy
            .remove_and_promote(folder_id)
            .map_err(hierarchy_error)?;
        for notebook in &mut self.base.snapshot.notebooks {
            if members.contains(&notebook.notebook_id) {
                notebook.folder_id = parent;
            }
        }
        Ok(outcome)
    }
}

pub fn replay_v2<'a>(
    genesis: SyncSnapshotV2,
    ordered: impl IntoIterator<Item = &'a SyncEnvelopeV2>,
) -> Result<LibraryStateV2, SemanticError> {
    let mut state = LibraryStateV2::genesis(genesis)?;
    for envelope in ordered {
        state.advance(envelope)?;
    }
    Ok(state)
}
