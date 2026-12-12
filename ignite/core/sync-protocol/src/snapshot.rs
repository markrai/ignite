//! `SyncSnapshotV1`: the semantic current state of one library.
//!
//! A snapshot is reconstructed meaning, not a copy of local files: notebooks in library order,
//! pages in notebook order, visible strokes in render order with their lineage roots, plus the library's folders. It
//! deliberately carries **no replica-local state** — no active notebook/page, Home viewport or
//! selection, chrome/modal/tool/touch/sleep state, local directory names, filesystem paths,
//! host names, timestamps, or `ReplicaId`. Opening page 8 on one replica therefore can never
//! move another replica to page 8.
//!
//! Deleted history is not listed as visible strokes; lineage needed to interpret visible
//! fragments (`root_id`) is preserved on every stroke.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::canonical::{from_json, to_canonical_json};
use crate::content::{
    validate_title, BackgroundRef, RenderProfileRef, Sha256Hex, StrokeStyle, SyncPageLink,
    SyncStroke, SyncText,
};
use crate::error::{refuse, ProtocolError, Result};
use crate::folder_hierarchy::FolderHierarchy;
use crate::geometry::PageSpace;
use crate::ids::{FolderId, LibraryId, NotebookId, PageId};

pub const SNAPSHOT_VERSION: u32 = 1;
pub const NESTED_SNAPSHOT_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncSnapshotV1 {
    pub v: u32,
    pub library_id: LibraryId,
    pub page_space: PageSpace,
    /// Library display order.
    pub notebooks: Vec<SnapshotNotebook>,
    /// Folders in creation (canonical) order. Omitted when empty, so a library without folders
    /// keeps its pre-folder canonical bytes and hash.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<SnapshotFolder>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFolder {
    pub folder_id: FolderId,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncSnapshotV2 {
    pub v: u32,
    pub library_id: LibraryId,
    pub page_space: PageSpace,
    pub notebooks: Vec<SnapshotNotebook>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<SnapshotFolderV2>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFolderV2 {
    pub folder_id: FolderId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_folder_id: Option<FolderId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotNotebook {
    pub notebook_id: NotebookId,
    pub title: String,
    /// Notebook page order (never derived from local page names).
    pub pages: Vec<SnapshotPage>,
    /// The folder holding this notebook (absent = top level). Must name a live folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<FolderId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotPage {
    pub page_id: PageId,
    pub background: BackgroundRef,
    pub render: RenderProfileRef,
    /// Visible strokes/fragments in render (bottom-to-top) order.
    pub strokes: Vec<SyncStroke>,
    /// Positioned text objects in creation (canonical) order. Omitted when empty so
    /// libraries without text keep their pre-text canonical bytes and hash.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub texts: Vec<SyncText>,
    /// Explicit spatial page-to-page links on this source page. Omitted when empty so
    /// libraries without links keep their pre-link canonical bytes and hash.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<SyncPageLink>,
}

impl SyncSnapshotV1 {
    pub fn validate(&self) -> Result<()> {
        if self.v != SNAPSHOT_VERSION {
            refuse!(
                "unsupported snapshot version {} (need {SNAPSHOT_VERSION})",
                self.v
            );
        }
        self.page_space.validate()?;
        let mut folders = HashSet::new();
        for f in &self.folders {
            if !folders.insert(f.folder_id) {
                refuse!("duplicate folder {}", f.folder_id);
            }
            validate_title(&f.title)
                .map_err(|e| ProtocolError::new(format!("folder {}: {e}", f.folder_id)))?;
        }
        validate_notebooks(&self.notebooks, &folders)
    }

    /// Validated canonical bytes (see [`crate::canonical`]).
    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        to_canonical_json(self)
    }

    /// Strict parse + validation. Whitespace is tolerated; compare with
    /// [`Self::to_canonical_bytes`] to test canonical form.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let s: Self = from_json(bytes)?;
        s.validate()?;
        Ok(s)
    }
}

/// SHA-256 over the canonical snapshot bytes. Same semantic snapshot ⇒ same hash. Refuses an
/// invalid snapshot, exactly like [`SyncSnapshotV1::to_canonical_bytes`].
///
/// Hashed while serializing (the same `serde_json` encoder as
/// [`SyncSnapshotV1::to_canonical_bytes`]), so a large library never needs its canonical bytes
/// in memory just to be hashed.
pub fn snapshot_sha256(snapshot: &SyncSnapshotV1) -> Result<Sha256Hex> {
    snapshot.validate()?;
    crate::canonical::canonical_sha256(snapshot)
}

impl SyncSnapshotV2 {
    pub fn hierarchy(&self) -> Result<FolderHierarchy> {
        let entries = self
            .folders
            .iter()
            .map(|f| (f.folder_id, f.parent_folder_id));
        FolderHierarchy::from_parents(entries).map_err(|e| ProtocolError::new(e.to_string()))
    }

    pub fn validate(&self) -> Result<()> {
        if self.v != NESTED_SNAPSHOT_VERSION {
            refuse!(
                "unsupported nested snapshot version {} (need {NESTED_SNAPSHOT_VERSION})",
                self.v
            );
        }
        self.page_space.validate()?;
        self.hierarchy()?;
        let mut folders = HashSet::new();
        for f in &self.folders {
            folders.insert(f.folder_id);
            validate_title(&f.title)
                .map_err(|e| ProtocolError::new(format!("folder {}: {e}", f.folder_id)))?;
        }
        validate_notebooks(&self.notebooks, &folders)
    }

    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        to_canonical_json(self)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let snapshot: Self = from_json(bytes)?;
        snapshot.validate()?;
        Ok(snapshot)
    }

    pub fn from_v1(snapshot: SyncSnapshotV1) -> Result<Self> {
        snapshot.validate()?;
        Ok(Self {
            v: NESTED_SNAPSHOT_VERSION,
            library_id: snapshot.library_id,
            page_space: snapshot.page_space,
            notebooks: snapshot.notebooks,
            folders: snapshot
                .folders
                .into_iter()
                .map(|f| SnapshotFolderV2 {
                    folder_id: f.folder_id,
                    title: f.title,
                    parent_folder_id: None,
                })
                .collect(),
        })
    }

    pub fn into_v1(self) -> Result<SyncSnapshotV1> {
        self.validate()?;
        if self.folders.iter().any(|f| f.parent_folder_id.is_some()) {
            refuse!("nested folders cannot be represented in a V1 snapshot");
        }
        Ok(SyncSnapshotV1 {
            v: SNAPSHOT_VERSION,
            library_id: self.library_id,
            page_space: self.page_space,
            notebooks: self.notebooks,
            folders: self
                .folders
                .into_iter()
                .map(|f| SnapshotFolder {
                    folder_id: f.folder_id,
                    title: f.title,
                })
                .collect(),
        })
    }
}

pub fn snapshot_v2_sha256(snapshot: &SyncSnapshotV2) -> Result<Sha256Hex> {
    snapshot.validate()?;
    crate::canonical::canonical_sha256(snapshot)
}

fn validate_notebooks(items: &[SnapshotNotebook], folders: &HashSet<FolderId>) -> Result<()> {
    let mut notebooks = HashSet::new();
    let mut pages = HashSet::new();
    let mut strokes = HashSet::new();
    let mut texts = HashSet::new();
    let mut links = HashSet::new();
    for nb in items {
        if !notebooks.insert(nb.notebook_id) {
            refuse!("duplicate notebook {}", nb.notebook_id);
        }
        validate_title(&nb.title)
            .map_err(|e| ProtocolError::new(format!("notebook {}: {e}", nb.notebook_id)))?;
        if let Some(f) = nb.folder_id {
            if !folders.contains(&f) {
                refuse!("notebook {} is in unknown folder {f}", nb.notebook_id);
            }
        }
        if nb.pages.is_empty() {
            refuse!("notebook {} has no pages", nb.notebook_id);
        }
        for page in &nb.pages {
            if !pages.insert(page.page_id) {
                refuse!("duplicate page {}", page.page_id);
            }
            page.background.validate()?;
            page.render.validate()?;
            for s in &page.strokes {
                if !strokes.insert(s.stroke_id) {
                    refuse!("duplicate stroke {} (page {})", s.stroke_id, page.page_id);
                }
                s.validate()?;
                if s.style == StrokeStyle::PressureWidthV1 && page.render.pressure.is_none() {
                    refuse!(
                        "pressure stroke {} on page {} whose profile has no pressure curve",
                        s.stroke_id,
                        page.page_id
                    );
                }
            }
            for t in &page.texts {
                if !texts.insert(t.text_id) {
                    refuse!("duplicate text {} (page {})", t.text_id, page.page_id);
                }
                t.validate()?;
            }
            for l in &page.links {
                if !links.insert(l.link_id) {
                    refuse!("duplicate link {} (page {})", l.link_id, page.page_id);
                }
                l.validate()?;
                if l.source_notebook_id != nb.notebook_id || l.source_page_id != page.page_id {
                    refuse!(
                        "link {} source {}/{} does not match page {}/{}",
                        l.link_id,
                        l.source_notebook_id,
                        l.source_page_id,
                        nb.notebook_id,
                        page.page_id
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod nested_tests {
    use super::*;
    use crate::canonical::sha256_hex;

    fn id(n: u64) -> FolderId {
        FolderId::parse(&format!("00000000-0000-4000-8000-{n:012x}")).unwrap()
    }

    fn flat() -> SyncSnapshotV1 {
        SyncSnapshotV1 {
            v: SNAPSHOT_VERSION,
            library_id: LibraryId::parse("10000000-0000-4000-8000-000000000001").unwrap(),
            page_space: PageSpace::CANONICAL,
            notebooks: vec![SnapshotNotebook {
                notebook_id: NotebookId::parse("20000000-0000-4000-8000-000000000001").unwrap(),
                title: "Notes".into(),
                pages: vec![SnapshotPage {
                    page_id: PageId::parse("30000000-0000-4000-8000-000000000001").unwrap(),
                    background: BackgroundRef::Blank,
                    render: RenderProfileRef {
                        profile_version: 1,
                        ink_byte: 0,
                        legacy_fixed_radius: 2,
                        transform_id: "scribe-portrait-8.4-v1".into(),
                        rasterizer_id: "disc-stamp-v1".into(),
                        pressure: None,
                    },
                    strokes: Vec::new(),
                    texts: Vec::new(),
                    links: Vec::new(),
                }],
                folder_id: Some(id(3)),
            }],
            folders: (1..=4)
                .map(|n| SnapshotFolder {
                    folder_id: id(n),
                    title: format!("Folder {n}"),
                })
                .collect(),
        }
    }

    fn nested() -> SyncSnapshotV2 {
        let mut snapshot = SyncSnapshotV2::from_v1(flat()).unwrap();
        snapshot.folders[1].parent_folder_id = Some(id(1));
        snapshot.folders[2].parent_folder_id = Some(id(2));
        snapshot
    }

    #[test]
    fn flat_upgrade_and_downgrade_preserve_v1_bytes() {
        let original = flat();
        let bytes = original.to_canonical_bytes().unwrap();
        let hash = snapshot_sha256(&original).unwrap();
        let upgraded = SyncSnapshotV2::from_v1(original.clone()).unwrap();
        assert_eq!(upgraded.v, NESTED_SNAPSHOT_VERSION);
        assert_eq!(upgraded.notebooks, original.notebooks);
        assert!(upgraded
            .folders
            .iter()
            .all(|f| f.parent_folder_id.is_none()));
        let converted = upgraded.into_v1().unwrap();
        assert_eq!(converted, original);
        assert_eq!(converted.to_canonical_bytes().unwrap(), bytes);
        assert_eq!(snapshot_sha256(&converted).unwrap(), hash);
    }

    #[test]
    fn nested_roundtrip_preserves_order_and_parent_links() {
        let snapshot = nested();
        let bytes = snapshot.to_canonical_bytes().unwrap();
        assert_eq!(SyncSnapshotV2::parse(&bytes).unwrap(), snapshot);
        assert_eq!(snapshot_v2_sha256(&snapshot).unwrap(), sha256_hex(&bytes));
        assert_eq!(snapshot.hierarchy().unwrap().depth(id(3)), Ok(3));
        assert_eq!(snapshot.notebooks[0].folder_id, Some(id(3)));
        assert!(SyncSnapshotV1::parse(&bytes).is_err());
        assert!(snapshot.into_v1().is_err());
    }

    #[test]
    fn parent_changes_affect_canonical_hash() {
        let mut snapshot = nested();
        let hash = snapshot_v2_sha256(&snapshot).unwrap();
        snapshot.folders[2].parent_folder_id = Some(id(4));
        assert_ne!(snapshot_v2_sha256(&snapshot).unwrap(), hash);
    }

    #[test]
    fn invalid_hierarchies_cannot_be_parsed_or_hashed() {
        for (index, parent) in [(0, id(3)), (1, id(99)), (3, id(3)), (0, id(1))] {
            let mut snapshot = nested();
            snapshot.folders[index].parent_folder_id = Some(parent);
            assert!(snapshot.validate().is_err());
            assert!(snapshot.to_canonical_bytes().is_err());
            assert!(snapshot_v2_sha256(&snapshot).is_err());
            let raw = to_canonical_json(&snapshot).unwrap();
            assert!(SyncSnapshotV2::parse(&raw).is_err());
        }
        let mut snapshot = nested();
        snapshot.folders.push(snapshot.folders[0].clone());
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn v2_keeps_notebook_and_page_validation() {
        let mut snapshot = nested();
        snapshot.notebooks[0].folder_id = Some(id(99));
        assert!(snapshot.validate().is_err());
        snapshot.notebooks[0].folder_id = Some(id(3));
        snapshot.notebooks[0].pages.clear();
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn versions_and_unknown_fields_fail_closed() {
        let flat = flat();
        assert!(SyncSnapshotV2::parse(&flat.to_canonical_bytes().unwrap()).is_err());
        let upgraded = SyncSnapshotV2::from_v1(flat).unwrap();
        assert!(SyncSnapshotV1::parse(&upgraded.to_canonical_bytes().unwrap()).is_err());
        let mut json = serde_json::to_value(nested()).unwrap();
        json["folders"][0]["unknown"] = serde_json::json!(true);
        assert!(SyncSnapshotV2::parse(&serde_json::to_vec(&json).unwrap()).is_err());
    }

    #[test]
    fn invalid_legacy_snapshot_is_not_migrated() {
        let mut snapshot = flat();
        snapshot.notebooks[0].folder_id = Some(id(99));
        assert!(SyncSnapshotV2::from_v1(snapshot).is_err());
    }
}
