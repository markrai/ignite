use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sync_protocol::{FolderHierarchy, FolderId, LibraryId, SnapshotFolderV2};

use super::{
    global_folder_id, persist_folders, validate, FolderV1, FoldersFileV1, FOLDERS_DIR, FOLDERS_FILE,
    FOLDER_WRITE_LOCK,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderV2 {
    pub id: String,
    pub title: String,
    pub notebook_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_id: Option<FolderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

impl FolderV2 {
    fn flat(&self) -> FolderV1 {
        FolderV1 {
            id: self.id.clone(),
            title: self.title.clone(),
            notebook_ids: self.notebook_ids.clone(),
            sync_id: self.sync_id,
        }
    }

    pub fn global_id(&self, library: LibraryId) -> FolderId {
        global_folder_id(library, &self.flat())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoldersFileV2 {
    pub v: u32,
    pub next_folder_ordinal: u64,
    pub folders: Vec<FolderV2>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalFolders {
    V1(FoldersFileV1),
    V2(FoldersFileV2),
}

impl FoldersFileV2 {
    fn flat_memberships(&self) -> FoldersFileV1 {
        FoldersFileV1 {
            v: 1,
            next_folder_ordinal: self.next_folder_ordinal,
            folders: self.folders.iter().map(FolderV2::flat).collect(),
        }
    }

    pub fn from_v1(data: &FoldersFileV1, library: LibraryId) -> Result<Self, String> {
        validate(data)?;
        let next = Self {
            v: 2,
            next_folder_ordinal: data.next_folder_ordinal,
            folders: data
                .folders
                .iter()
                .map(|f| FolderV2 {
                    id: f.id.clone(),
                    title: f.title.clone(),
                    notebook_ids: f.notebook_ids.clone(),
                    sync_id: f.sync_id,
                    parent_id: None,
                })
                .collect(),
        };
        next.validate(library)?;
        Ok(next)
    }

    pub fn hierarchy(&self, library: LibraryId) -> Result<FolderHierarchy, String> {
        let ids: HashMap<_, _> = self
            .folders
            .iter()
            .map(|f| (f.id.as_str(), f.global_id(library)))
            .collect();
        if ids.len() != self.folders.len() {
            return Err("duplicate local folder identity".into());
        }
        let parents = self
            .folders
            .iter()
            .map(|f| {
                let parent = f
                    .parent_id
                    .as_deref()
                    .map(|id| {
                        ids.get(id)
                            .copied()
                            .ok_or_else(|| format!("unknown folder parent {id}"))
                    })
                    .transpose()?;
                Ok((ids[f.id.as_str()], parent))
            })
            .collect::<Result<Vec<_>, String>>()?;
        FolderHierarchy::from_parents(parents).map_err(|e| e.to_string())
    }

    pub fn validate(&self, library: LibraryId) -> Result<(), String> {
        if self.v != 2 || self.next_folder_ordinal == 0 {
            return Err("invalid versioned folders header".into());
        }
        validate(&self.flat_memberships())?;
        self.hierarchy(library)?;
        Ok(())
    }

    pub fn into_flat(self, library: LibraryId) -> Result<FoldersFileV1, String> {
        self.validate(library)?;
        if self.folders.iter().any(|f| f.parent_id.is_some()) {
            return Err("cannot flatten nested folders".into());
        }
        Ok(self.flat_memberships())
    }

    pub fn snapshot_folders(
        &self,
        library: LibraryId,
        live: &[String],
    ) -> Result<(Vec<SnapshotFolderV2>, HashMap<String, FolderId>), String> {
        self.validate(library)?;
        let hierarchy = self.hierarchy(library)?;
        let live: HashSet<_> = live.iter().map(String::as_str).collect();
        let mut folders = Vec::with_capacity(self.folders.len());
        let mut members = HashMap::new();
        for f in &self.folders {
            let folder_id = f.global_id(library);
            folders.push(SnapshotFolderV2 {
                folder_id,
                title: f.title.clone(),
                parent_folder_id: hierarchy.parent(folder_id).map_err(|e| e.to_string())?,
            });
            for n in &f.notebook_ids {
                if live.contains(n.as_str()) {
                    members.insert(n.clone(), folder_id);
                }
            }
        }
        Ok((folders, members))
    }

    pub fn create(
        &mut self,
        library: LibraryId,
        title: &str,
        parent: Option<&str>,
        sync_id: FolderId,
    ) -> Result<String, String> {
        self.validate(library)?;
        let mut next = self.clone();
        let id = format!("folder-{}", next.next_folder_ordinal);
        next.next_folder_ordinal = next
            .next_folder_ordinal
            .checked_add(1)
            .ok_or("folder ordinal exhausted")?;
        next.folders.push(FolderV2 {
            id: id.clone(),
            title: title.to_owned(),
            notebook_ids: Vec::new(),
            sync_id: Some(sync_id),
            parent_id: parent.map(str::to_owned),
        });
        next.validate(library)?;
        *self = next;
        Ok(id)
    }

    fn index(&self, id: &str) -> Result<usize, String> {
        self.folders
            .iter()
            .position(|f| f.id == id)
            .ok_or_else(|| format!("unknown folder {id}"))
    }

    pub fn move_folder(
        &mut self,
        library: LibraryId,
        id: &str,
        parent: Option<&str>,
    ) -> Result<(), String> {
        self.validate(library)?;
        let mut next = self.clone();
        let i = next.index(id)?;
        next.folders[i].parent_id = parent.map(str::to_owned);
        next.validate(library)?;
        *self = next;
        Ok(())
    }

    pub fn rename(&mut self, library: LibraryId, id: &str, title: &str) -> Result<(), String> {
        self.validate(library)?;
        let mut next = self.clone();
        let i = next.index(id)?;
        next.folders[i].title = title.to_owned();
        next.validate(library)?;
        *self = next;
        Ok(())
    }

    pub fn delete(&mut self, library: LibraryId, id: &str) -> Result<(), String> {
        self.validate(library)?;
        let mut next = self.clone();
        let i = next.index(id)?;
        let removed = next.folders.remove(i);
        for folder in &mut next.folders {
            if folder.parent_id.as_deref() == Some(id) {
                folder.parent_id = removed.parent_id.clone();
            }
        }
        if let Some(parent) = removed.parent_id {
            let index = next.index(&parent)?;
            next.folders[index].notebook_ids.extend(removed.notebook_ids);
        }
        next.validate(library)?;
        *self = next;
        Ok(())
    }

    pub fn set_folder(
        &mut self,
        library: LibraryId,
        notebook: &str,
        folder: Option<&str>,
        live: &[String],
    ) -> Result<(), String> {
        self.validate(library)?;
        if !live.iter().any(|id| id == notebook) {
            return Err(format!("notebook {notebook} not in library"));
        }
        let mut next = self.clone();
        for f in &mut next.folders {
            f.notebook_ids.retain(|n| n != notebook);
        }
        if let Some(id) = folder {
            let i = next.index(id)?;
            next.folders[i].notebook_ids.push(notebook.to_owned());
        }
        next.validate(library)?;
        *self = next;
        Ok(())
    }
}

pub fn read_local(library_root: &Path, library: LibraryId) -> Result<LocalFolders, String> {
    let path = library_root.join(FOLDERS_DIR).join(FOLDERS_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LocalFolders::V1(FoldersFileV1::default()));
        }
        Err(e) => return Err(format!("read folders: {e}")),
    };
    #[derive(Deserialize)]
    struct Header {
        v: u32,
    }
    let header: Header = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    match header.v {
        1 => {
            let data: FoldersFileV1 = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            validate(&data)?;
            Ok(LocalFolders::V1(data))
        }
        2 => {
            let data: FoldersFileV2 = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            data.validate(library)?;
            Ok(LocalFolders::V2(data))
        }
        v => Err(format!("unsupported folders version {v}")),
    }
}

pub fn migrate_offline(
    root: &Path,
    library: LibraryId,
    expected: &FoldersFileV1,
) -> Result<FoldersFileV2, String> {
    let _guard = FOLDER_WRITE_LOCK
        .lock()
        .map_err(|_| "folder write lock poisoned")?;
    let next = FoldersFileV2::from_v1(expected, library)?;
    match read_local(root, library)? {
        LocalFolders::V1(current) if &current == expected => {
            persist_folders(&root.join(FOLDERS_DIR), &next)?;
            Ok(next)
        }
        LocalFolders::V2(current) if current == next => Ok(current),
        _ => Err("folder state changed; migration refused".into()),
    }
}

pub fn write_versioned(
    root: &Path,
    library: LibraryId,
    expected: &FoldersFileV2,
    next: &FoldersFileV2,
) -> Result<(), String> {
    let _guard = FOLDER_WRITE_LOCK
        .lock()
        .map_err(|_| "folder write lock poisoned")?;
    expected.validate(library)?;
    next.validate(library)?;
    if next.next_folder_ordinal < expected.next_folder_ordinal {
        return Err("folder ordinal cannot regress".into());
    }
    match read_local(root, library)? {
        LocalFolders::V2(current) if &current == expected => {
            if expected != next {
                persist_folders(&root.join(FOLDERS_DIR), next)?;
            }
            Ok(())
        }
        _ => Err("folder state changed or is not versioned".into()),
    }
}
