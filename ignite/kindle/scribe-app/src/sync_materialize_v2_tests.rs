use std::fs;
use std::path::PathBuf;

use kindle_platform::FbGeometry;
use sync_engine::testkit::fd;

use super::*;
use crate::folders::versioned::{migrate_offline, read_local, LocalFolders};
use crate::folders::{read_folders, FolderStore, FOLDERS_DIR, FOLDERS_FILE};
use crate::ink::InkRequest;
use crate::library::open_or_create_library;
use crate::sync_local::{
    build_snapshot_read_only, build_snapshot_v2_read_only, ensure_sync_identity,
};
use crate::ui_gfx::paper_background;

struct Fixture {
    root: PathBuf,
    blobs: PathBuf,
    flat: SyncSnapshotV1,
}

impl Fixture {
    fn new() -> Self {
        let base =
            std::env::temp_dir().join(format!("scribe-materialize-v2-{}", uuid::Uuid::now_v7()));
        let root = base.join("library");
        let blobs = base.join("blobs");
        fs::create_dir_all(&blobs).unwrap();
        let geometry = FbGeometry {
            xres: 200,
            yres: 160,
            xres_virtual: 208,
            yres_virtual: 160,
            xoffset: 0,
            yoffset: 0,
            bits_per_pixel: 8,
            line_length: 208,
            smem_len: 208 * 160,
        };
        open_or_create_library(
            &root,
            InkRequest::Default,
            &geometry,
            &paper_background(&geometry),
        )
        .unwrap();
        let mut folders = FolderStore::open(&root);
        let live = vec!["notebook-1".to_owned()];
        let parent = folders.create("Parent", &live).unwrap();
        folders
            .set_folder("notebook-1", Some(&parent), &live)
            .unwrap();
        let identity = ensure_sync_identity(&root).unwrap().identity;
        let flat = build_snapshot_read_only(&root, &identity).unwrap();
        Self { root, blobs, flat }
    }

    fn migrate(&self) {
        let old = read_folders(&self.root).unwrap();
        migrate_offline(&self.root, self.flat.library_id, &old).unwrap();
    }

    fn actual(&self) -> SyncSnapshotV2 {
        build_snapshot_v2_read_only(&self.root, &read_identity(&self.root).unwrap().unwrap())
            .unwrap()
    }

    fn target(&self) -> SyncSnapshotV2 {
        let mut snapshot = SyncSnapshotV2::from_v1(self.flat.clone()).unwrap();
        let parent = snapshot.folders[0].folder_id;
        snapshot.folders.insert(
            0,
            SnapshotFolderV2 {
                folder_id: fd(2),
                title: "Child".into(),
                parent_folder_id: Some(parent),
            },
        );
        snapshot.notebooks[0].folder_id = Some(fd(2));
        snapshot
    }

    fn materializer<'a>(&'a self, hook: Hook<'a>) -> LocalMaterializer<'a> {
        LocalMaterializer {
            library_root: &self.root,
            device: DeviceGeometry {
                width: 200,
                height: 160,
                line_length: 208,
            },
            blob_dir: &self.blobs,
            hook,
            scope: None,
        }
    }

    fn folder_bytes(&self) -> Vec<u8> {
        fs::read(self.root.join(FOLDERS_DIR).join(FOLDERS_FILE)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.root.parent().unwrap());
    }
}

#[test]
fn nested_snapshot_round_trip_preserves_local_identity_and_order() {
    let f = Fixture::new();
    f.migrate();
    let target = f.target();
    let materializer = f.materializer(&no_hook);
    let report = materializer.reconcile_v2(&target).unwrap();
    assert!(report.folders_changed);
    assert_eq!(f.actual(), target);
    let LocalFolders::V2(local) = read_local(&f.root, f.flat.library_id).unwrap() else {
        panic!("expected V2 folders");
    };
    assert_eq!(local.folders[0].id, "folder-2");
    assert_eq!(local.folders[1].id, "folder-1");
    assert_eq!(local.folders[0].parent_id.as_deref(), Some("folder-1"));
    let bytes = f.folder_bytes();
    assert!(!materializer.reconcile_v2(&target).unwrap().changed());
    assert_eq!(f.folder_bytes(), bytes);
    let mut moved = target;
    moved.folders[0].parent_folder_id = None;
    moved.folders.swap(0, 1);
    assert!(materializer.reconcile_v2(&moved).unwrap().folders_changed);
    assert_eq!(f.actual(), moved);
    let LocalFolders::V2(local) = read_local(&f.root, f.flat.library_id).unwrap() else {
        panic!("expected V2 folders");
    };
    assert_eq!(local.folders[1].id, "folder-2");
    assert_eq!(local.next_folder_ordinal, 3);
}

#[test]
fn interrupted_folder_materialization_is_idempotent() {
    let f = Fixture::new();
    f.migrate();
    let target = f.target();
    let fail = |point: &str| {
        if point == "after_folders" {
            Err("interrupted".into())
        } else {
            Ok(())
        }
    };
    assert!(f.materializer(&fail).reconcile_v2(&target).is_err());
    let bytes = f.folder_bytes();
    assert!(!f
        .materializer(&no_hook)
        .reconcile_v2(&target)
        .unwrap()
        .changed());
    assert_eq!(f.folder_bytes(), bytes);
    assert_eq!(f.actual(), target);
}

#[test]
fn mismatched_versions_refuse_before_notebook_changes() {
    let f = Fixture::new();
    let materializer = f.materializer(&no_hook);
    let mut target = f.target();
    target.notebooks[0].title = "Must not change".into();
    let bytes = f.folder_bytes();
    assert!(materializer.reconcile_v2(&target).is_err());
    assert_eq!(f.folder_bytes(), bytes);
    let identity = read_identity(&f.root).unwrap().unwrap();
    assert_eq!(
        build_snapshot_read_only(&f.root, &identity).unwrap(),
        f.flat
    );
    f.migrate();
    let bytes = f.folder_bytes();
    let mut flat = f.flat.clone();
    flat.notebooks[0].title = "Must not change".into();
    assert!(materializer.reconcile(&flat).is_err());
    assert_eq!(f.folder_bytes(), bytes);
    assert_eq!(f.actual(), SyncSnapshotV2::from_v1(f.flat.clone()).unwrap());
    assert!(build_snapshot_read_only(&f.root, &identity).is_err());
}

#[test]
fn invalid_target_and_scoped_v2_refuse_before_mutating() {
    let f = Fixture::new();
    f.migrate();
    let before = f.actual();
    let bytes = f.folder_bytes();
    let mut invalid = f.target();
    invalid.notebooks[0].title = "Must not change".into();
    invalid.folders[1].parent_folder_id = Some(fd(2));
    assert!(f.materializer(&no_hook).reconcile_v2(&invalid).is_err());
    let scope = HashSet::new();
    let mut scoped = f.materializer(&no_hook);
    scoped.scope = Some(&scope);
    assert!(scoped.reconcile_v2(&f.target()).is_err());
    assert_eq!(f.folder_bytes(), bytes);
    assert_eq!(f.actual(), before);
}
