use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sync_protocol::{FolderHierarchy, FolderId, LibraryId, SnapshotFolderV2};

use super::{
    persist_folders, validate, FolderV1, FoldersFileV1, FOLDERS_DIR, FOLDERS_FILE,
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
        self.sync_id.unwrap_or_else(|| {
            let name = format!("scribe-kindle-folder/{}", self.id);
            FolderId::from_uuid(uuid::Uuid::new_v5(&library.as_uuid(), name.as_bytes()))
                .expect("UUIDv5 is a valid folder identity")
        })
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
            next.folders[index]
                .notebook_ids
                .extend(removed.notebook_ids);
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

pub fn materialized(
    current: &FoldersFileV2,
    library: LibraryId,
    expected: &[SnapshotFolderV2],
    members: &[(String, FolderId)],
) -> Result<FoldersFileV2, String> {
    current.validate(library)?;
    FolderHierarchy::from_parents(expected.iter().map(|f| (f.folder_id, f.parent_folder_id)))
        .map_err(|e| e.to_string())?;
    let old: HashMap<_, _> = current
        .folders
        .iter()
        .map(|f| (f.global_id(library), f))
        .collect();
    let mut next = FoldersFileV2 {
        v: 2,
        next_folder_ordinal: current.next_folder_ordinal,
        folders: Vec::with_capacity(expected.len()),
    };
    let mut ids = HashMap::new();
    for f in expected {
        let (id, sync_id) = if let Some(previous) = old.get(&f.folder_id) {
            (previous.id.clone(), previous.sync_id)
        } else {
            let id = format!("folder-{}", next.next_folder_ordinal);
            next.next_folder_ordinal = next
                .next_folder_ordinal
                .checked_add(1)
                .ok_or("folder ordinal exhausted")?;
            (id, Some(f.folder_id))
        };
        ids.insert(f.folder_id, id.clone());
        next.folders.push(FolderV2 {
            id,
            title: f.title.clone(),
            notebook_ids: Vec::new(),
            sync_id,
            parent_id: None,
        });
    }
    let indexes: HashMap<_, _> = expected
        .iter()
        .enumerate()
        .map(|(index, f)| (f.folder_id, index))
        .collect();
    for (folder, target) in next.folders.iter_mut().zip(expected) {
        folder.parent_id = target
            .parent_folder_id
            .map(|id| ids.get(&id).cloned().ok_or("unknown folder parent"))
            .transpose()?;
    }
    for (notebook, folder) in members {
        let index = indexes.get(folder).ok_or("unknown membership folder")?;
        next.folders[*index].notebook_ids.push(notebook.clone());
    }
    next.validate(library)?;
    Ok(next)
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
    let next = FoldersFileV2::from_v1(expected, library)?;
    let dir = root.join(FOLDERS_DIR);
    let _admit = crate::sync_verified::note_mutation_from_folders_dir(&dir)?;
    let _guard = FOLDER_WRITE_LOCK
        .lock()
        .map_err(|_| "folder write lock poisoned")?;
    match read_local(root, library)? {
        LocalFolders::V1(current) if &current == expected => {
            persist_folders(&dir, &next)?;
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
    expected.validate(library)?;
    next.validate(library)?;
    let dir = root.join(FOLDERS_DIR);
    let _admit = crate::sync_verified::note_mutation_from_folders_dir(&dir)?;
    let _guard = FOLDER_WRITE_LOCK
        .lock()
        .map_err(|_| "folder write lock poisoned")?;
    if next.next_folder_ordinal < expected.next_folder_ordinal {
        return Err("folder ordinal cannot regress".into());
    }
    match read_local(root, library)? {
        LocalFolders::V2(current) if &current == expected => {
            if expected != next {
                persist_folders(&dir, next)?;
            }
            Ok(())
        }
        _ => Err("folder state changed or is not versioned".into()),
    }
}

#[cfg(test)]
mod tests {
    use sync_engine::testkit::{fd, library};

    use super::*;
    use crate::folders::{read_folders, write_materialized, FolderStore};

    struct Fixture(std::path::PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("scribe-folders-v2-{}", uuid::Uuid::now_v7()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn bytes(&self) -> Vec<u8> {
            fs::read(self.0.join(FOLDERS_DIR).join(FOLDERS_FILE)).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn legacy() -> FoldersFileV1 {
        FoldersFileV1 {
            v: 1,
            next_folder_ordinal: 8,
            folders: vec![
                FolderV1 {
                    id: "folder-2".into(),
                    title: "Work".into(),
                    notebook_ids: vec!["notebook-2".into(), "notebook-1".into()],
                    sync_id: None,
                },
                FolderV1 {
                    id: "folder-7".into(),
                    title: "Home".into(),
                    notebook_ids: vec!["notebook-3".into()],
                    sync_id: Some(fd(7)),
                },
            ],
        }
    }

    #[test]
    fn migration_preserves_ordinals_membership_order_and_implicit_ids() {
        let f = Fixture::new();
        let old = legacy();
        write_materialized(&f.0, &old).unwrap();
        let mut stale = FolderStore::open(&f.0);
        let next = migrate_offline(&f.0, library(), &old).unwrap();
        assert_eq!(next.clone().into_flat(library()).unwrap(), old);
        assert_eq!(
            next.folders[0].global_id(library()),
            crate::folders::global_folder_id(library(), &old.folders[0])
        );
        assert_eq!(next.folders[1].global_id(library()), fd(7));
        assert_eq!(next.next_folder_ordinal, 8);
        assert_eq!(
            read_local(&f.0, library()).unwrap(),
            LocalFolders::V2(next.clone())
        );
        let bytes = f.bytes();
        assert_eq!(migrate_offline(&f.0, library(), &old).unwrap(), next);
        assert!(read_folders(&f.0).is_err());
        assert!(write_materialized(&f.0, &old).is_err());
        assert!(stale.create("Stale", &[]).is_err());
        assert_eq!(f.bytes(), bytes);
    }

    #[test]
    fn compare_before_replace_refuses_stale_and_corrupt_files() {
        let f = Fixture::new();
        let old = legacy();
        write_materialized(&f.0, &old).unwrap();
        let mut changed = old.clone();
        changed.folders[0].title = "Changed".into();
        assert!(migrate_offline(&f.0, library(), &changed).is_err());
        assert_eq!(read_folders(&f.0).unwrap(), old);
        let path = f.0.join(FOLDERS_DIR).join(FOLDERS_FILE);
        fs::write(&path, b"{bad json").unwrap();
        assert!(migrate_offline(&f.0, library(), &old).is_err());
        assert!(write_materialized(&f.0, &old).is_err());
        assert_eq!(f.bytes(), b"{bad json");
    }

    #[test]
    fn moves_and_depth_refusals_leave_candidate_unchanged() {
        let mut data = FoldersFileV2::from_v1(&legacy(), library()).unwrap();
        let child = data
            .create(library(), "Child", Some("folder-2"), fd(8))
            .unwrap();
        let leaf = data.create(library(), "Leaf", Some(&child), fd(9)).unwrap();
        let before = data.clone();
        assert!(data
            .create(library(), "Too deep", Some(&leaf), fd(10))
            .is_err());
        assert!(data
            .move_folder(library(), "folder-2", Some(&leaf))
            .is_err());
        assert!(data
            .move_folder(library(), &child, Some("missing"))
            .is_err());
        assert_eq!(data, before);
        data.move_folder(library(), &child, Some("folder-7"))
            .unwrap();
        assert_eq!(data.folders[3].parent_id.as_deref(), Some(child.as_str()));
        assert!(data.into_flat(library()).is_err());
    }

    #[test]
    fn deleting_nested_parent_promotes_children_and_notebooks() {
        let mut data = FoldersFileV2::from_v1(&legacy(), library()).unwrap();
        let child = data
            .create(library(), "Child", Some("folder-2"), fd(8))
            .unwrap();
        let leaf = data.create(library(), "Leaf", Some(&child), fd(9)).unwrap();
        let live = vec![
            "notebook-1".into(),
            "notebook-2".into(),
            "notebook-3".into(),
        ];
        data.set_folder(library(), "notebook-3", Some(&child), &live)
            .unwrap();
        data.delete(library(), &child).unwrap();
        assert_eq!(
            data.folders[0].notebook_ids,
            ["notebook-2", "notebook-1", "notebook-3"]
        );
        assert_eq!(data.folders[2].id, leaf);
        assert_eq!(data.folders[2].parent_id.as_deref(), Some("folder-2"));
        data.delete(library(), "folder-2").unwrap();
        assert!(data.folders.iter().all(|f| f.parent_id.is_none()));
        assert!(data.folders.iter().all(|f| f.notebook_ids.is_empty()));
        assert_eq!(data.next_folder_ordinal, 10);
    }

    #[test]
    fn projection_preserves_global_parents_and_filters_only_stale_members() {
        let mut data = FoldersFileV2::from_v1(&legacy(), library()).unwrap();
        data.move_folder(library(), "folder-7", Some("folder-2"))
            .unwrap();
        let (folders, members) = data
            .snapshot_folders(library(), &["notebook-3".into()])
            .unwrap();
        assert_eq!(folders[1].parent_folder_id, Some(folders[0].folder_id));
        assert_eq!(members.len(), 1);
        assert_eq!(members["notebook-3"], fd(7));
        assert_eq!(data.folders[0].notebook_ids.len(), 2);
    }

    #[test]
    fn versioned_write_validates_before_replacement_and_rejects_stale_candidate() {
        let f = Fixture::new();
        let old = legacy();
        write_materialized(&f.0, &old).unwrap();
        let initial = migrate_offline(&f.0, library(), &old).unwrap();
        let mut changed = initial.clone();
        changed
            .move_folder(library(), "folder-7", Some("folder-2"))
            .unwrap();
        write_versioned(&f.0, library(), &initial, &changed).unwrap();
        let bytes = f.bytes();
        let mut invalid = changed.clone();
        invalid.folders[0].parent_id = Some("folder-7".into());
        assert!(write_versioned(&f.0, library(), &changed, &invalid).is_err());
        assert!(write_versioned(&f.0, library(), &initial, &initial).is_err());
        assert_eq!(f.bytes(), bytes);
        assert_eq!(
            read_local(&f.0, library()).unwrap(),
            LocalFolders::V2(changed)
        );
    }

    #[test]
    fn duplicate_derived_identity_and_exhausted_ordinal_are_refused() {
        let mut old = legacy();
        old.folders[1].sync_id = Some(crate::folders::global_folder_id(library(), &old.folders[0]));
        assert!(FoldersFileV2::from_v1(&old, library()).is_err());
        old = legacy();
        old.next_folder_ordinal = u64::MAX;
        let mut data = FoldersFileV2::from_v1(&old, library()).unwrap();
        let before = data.clone();
        assert!(data.create(library(), "No reuse", None, fd(8)).is_err());
        assert_eq!(data, before);
    }
}
