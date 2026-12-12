use std::collections::BTreeMap;

use sync_protocol::FolderId;

pub const MAX_FOLDER_DEPTH: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderHierarchyError {
    DuplicateFolder(FolderId),
    UnknownFolder(FolderId),
    Cycle(FolderId),
    DepthExceeded(FolderId),
}

impl std::fmt::Display for FolderHierarchyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateFolder(id) => write!(f, "duplicate folder {id}"),
            Self::UnknownFolder(id) => write!(f, "unknown folder {id}"),
            Self::Cycle(id) => write!(f, "folder cycle at {id}"),
            Self::DepthExceeded(id) => {
                write!(f, "folder {id} exceeds maximum depth {MAX_FOLDER_DEPTH}")
            }
        }
    }
}

impl std::error::Error for FolderHierarchyError {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderHierarchy {
    parents: BTreeMap<FolderId, Option<FolderId>>,
}

impl FolderHierarchy {
    pub fn from_parents(
        entries: impl IntoIterator<Item = (FolderId, Option<FolderId>)>,
    ) -> Result<Self, FolderHierarchyError> {
        let mut parents = BTreeMap::new();
        for (id, parent) in entries {
            if parents.insert(id, parent).is_some() {
                return Err(FolderHierarchyError::DuplicateFolder(id));
            }
        }
        let hierarchy = Self { parents };
        hierarchy.validate()?;
        Ok(hierarchy)
    }

    pub fn parent(&self, id: FolderId) -> Result<Option<FolderId>, FolderHierarchyError> {
        self.parents
            .get(&id)
            .copied()
            .ok_or(FolderHierarchyError::UnknownFolder(id))
    }

    pub fn path(&self, id: FolderId) -> Result<Vec<FolderId>, FolderHierarchyError> {
        let mut path = Vec::with_capacity(MAX_FOLDER_DEPTH);
        let mut current = Some(id);
        while let Some(folder) = current {
            let parent = self.parent(folder)?;
            if path.contains(&folder) {
                return Err(FolderHierarchyError::Cycle(folder));
            }
            if path.len() == MAX_FOLDER_DEPTH {
                return Err(FolderHierarchyError::DepthExceeded(id));
            }
            path.push(folder);
            current = parent;
        }
        path.reverse();
        Ok(path)
    }

    pub fn depth(&self, id: FolderId) -> Result<usize, FolderHierarchyError> {
        self.path(id).map(|path| path.len())
    }

    pub fn validate(&self) -> Result<(), FolderHierarchyError> {
        for &id in self.parents.keys() {
            self.path(id)?;
        }
        Ok(())
    }

    pub fn insert(
        &mut self,
        id: FolderId,
        parent: Option<FolderId>,
    ) -> Result<(), FolderHierarchyError> {
        if self.parents.contains_key(&id) {
            return Err(FolderHierarchyError::DuplicateFolder(id));
        }
        self.parents.insert(id, parent);
        if let Err(error) = self.path(id) {
            self.parents.remove(&id);
            return Err(error);
        }
        Ok(())
    }

    pub fn move_folder(
        &mut self,
        id: FolderId,
        parent: Option<FolderId>,
    ) -> Result<(), FolderHierarchyError> {
        let previous = self.parent(id)?;
        self.parents.insert(id, parent);
        if let Err(error) = self.validate() {
            self.parents.insert(id, previous);
            return Err(error);
        }
        Ok(())
    }

    pub fn remove_and_promote(
        &mut self,
        id: FolderId,
    ) -> Result<Option<FolderId>, FolderHierarchyError> {
        let parent = self.parent(id)?;
        self.parents.remove(&id);
        for candidate in self.parents.values_mut() {
            if *candidate == Some(id) {
                *candidate = parent;
            }
        }
        Ok(parent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> FolderId {
        FolderId::parse(&format!("00000000-0000-4000-8000-{n:012x}")).unwrap()
    }

    fn hierarchy() -> FolderHierarchy {
        FolderHierarchy::from_parents([
            (id(1), None),
            (id(2), Some(id(1))),
            (id(3), Some(id(2))),
            (id(4), None),
            (id(5), Some(id(4))),
        ])
        .unwrap()
    }

    #[test]
    fn root_and_three_levels_have_stable_paths() {
        let h = hierarchy();
        assert_eq!(h.path(id(1)).unwrap(), vec![id(1)]);
        assert_eq!(h.path(id(3)).unwrap(), vec![id(1), id(2), id(3)]);
        assert_eq!(h.depth(id(3)), Ok(MAX_FOLDER_DEPTH));
        assert_eq!(h.parent(id(1)), Ok(None));
    }

    #[test]
    fn flat_folders_are_valid_and_input_order_does_not_matter() {
        let a = FolderHierarchy::from_parents([(id(1), None), (id(2), None)]).unwrap();
        let b = FolderHierarchy::from_parents([(id(2), None), (id(1), None)]).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.depth(id(2)), Ok(1));
        assert_eq!(FolderHierarchy::default().validate(), Ok(()));
    }

    #[test]
    fn imported_child_can_precede_parent() {
        let h = FolderHierarchy::from_parents([
            (id(3), Some(id(2))),
            (id(2), Some(id(1))),
            (id(1), None),
        ])
        .unwrap();
        assert_eq!(h.depth(id(3)), Ok(3));
    }

    #[test]
    fn invalid_imports_are_refused() {
        assert_eq!(
            FolderHierarchy::from_parents([(id(1), None), (id(1), None)]),
            Err(FolderHierarchyError::DuplicateFolder(id(1)))
        );
        assert_eq!(
            FolderHierarchy::from_parents([(id(1), Some(id(2)))]),
            Err(FolderHierarchyError::UnknownFolder(id(2)))
        );
        assert_eq!(
            FolderHierarchy::from_parents([(id(1), Some(id(1)))]),
            Err(FolderHierarchyError::Cycle(id(1)))
        );
        assert_eq!(
            FolderHierarchy::from_parents([
                (id(1), Some(id(2))),
                (id(2), Some(id(1))),
            ]),
            Err(FolderHierarchyError::Cycle(id(1)))
        );
        assert_eq!(
            FolderHierarchy::from_parents([
                (id(1), None),
                (id(2), Some(id(1))),
                (id(3), Some(id(2))),
                (id(4), Some(id(3))),
            ]),
            Err(FolderHierarchyError::DepthExceeded(id(4)))
        );
    }

    #[test]
    fn rejected_insertions_leave_the_hierarchy_unchanged() {
        let mut h = hierarchy();
        let before = h.clone();
        assert_eq!(
            h.insert(id(6), Some(id(3))),
            Err(FolderHierarchyError::DepthExceeded(id(6)))
        );
        assert_eq!(
            h.insert(id(6), Some(id(99))),
            Err(FolderHierarchyError::UnknownFolder(id(99)))
        );
        assert_eq!(
            h.insert(id(1), None),
            Err(FolderHierarchyError::DuplicateFolder(id(1)))
        );
        assert_eq!(h, before);
    }

    #[test]
    fn moving_a_subtree_preserves_descendant_identities() {
        let mut h = hierarchy();
        h.move_folder(id(2), Some(id(4))).unwrap();
        assert_eq!(h.path(id(3)).unwrap(), vec![id(4), id(2), id(3)]);
        assert_eq!(h.parent(id(3)), Ok(Some(id(2))));
        h.move_folder(id(2), None).unwrap();
        assert_eq!(h.path(id(3)).unwrap(), vec![id(2), id(3)]);
    }

    #[test]
    fn rejected_moves_are_atomic_even_when_only_a_descendant_is_too_deep() {
        let mut h = hierarchy();
        let before = h.clone();
        assert_eq!(
            h.move_folder(id(2), Some(id(5))),
            Err(FolderHierarchyError::DepthExceeded(id(3)))
        );
        assert!(matches!(
            h.move_folder(id(1), Some(id(3))),
            Err(FolderHierarchyError::Cycle(_))
        ));
        assert!(matches!(
            h.move_folder(id(2), Some(id(2))),
            Err(FolderHierarchyError::Cycle(_))
        ));
        assert_eq!(
            h.move_folder(id(2), Some(id(99))),
            Err(FolderHierarchyError::UnknownFolder(id(99)))
        );
        assert_eq!(
            h.move_folder(id(99), None),
            Err(FolderHierarchyError::UnknownFolder(id(99)))
        );
        assert_eq!(h, before);
    }

    #[test]
    fn deleting_a_folder_promotes_only_direct_children() {
        let mut h = hierarchy();
        assert_eq!(h.remove_and_promote(id(1)), Ok(None));
        assert_eq!(h.parent(id(2)), Ok(None));
        assert_eq!(h.parent(id(3)), Ok(Some(id(2))));
        assert_eq!(h.path(id(3)).unwrap(), vec![id(2), id(3)]);
        assert_eq!(h.remove_and_promote(id(5)), Ok(Some(id(4))));
        assert_eq!(h.validate(), Ok(()));
    }

    #[test]
    fn deleting_a_nested_folder_returns_its_parent_for_notebook_promotion() {
        let mut h = hierarchy();
        assert_eq!(h.remove_and_promote(id(2)), Ok(Some(id(1))));
        assert_eq!(h.parent(id(3)), Ok(Some(id(1))));
        let before = h.clone();
        assert_eq!(
            h.remove_and_promote(id(2)),
            Err(FolderHierarchyError::UnknownFolder(id(2)))
        );
        assert_eq!(h, before);
    }

    #[test]
    fn insertion_under_a_valid_parent_succeeds() {
        let mut h = hierarchy();
        h.insert(id(6), Some(id(5))).unwrap();
        assert_eq!(h.path(id(6)).unwrap(), vec![id(4), id(5), id(6)]);
    }
}
