# Nested notebook folders

Status: NF.2a snapshot contract. The shared hierarchy rules live in `sync-protocol` and are
re-exported by `sync-engine`. The new V2 snapshot type is available for validation and explicit
conversion; existing endpoints, histories, on-device storage and UI continue to use V1.

## Structure

Home is depth zero. A folder directly under Home is depth one. The maximum folder depth is three;
notebooks do not count towards it. Notebooks can be filed at Home or in any live folder. A folder
may contain notebooks and child folders simultaneously.

Folder identity is independent of title, parent, and display order. The hierarchy is a logical
parent relation, not a filesystem layout. The existing canonical folder order remains the source
of sibling display order; the hierarchy's map ordering is for deterministic validation only.

The shared `MAX_FOLDER_DEPTH` constant and `FolderHierarchy` enforce the rules for import,
creation, subtree moves, and deletion. Reject duplicate IDs, missing parents, self-parenting,
cycles, and over-depth structures without modifying the existing hierarchy. Moving a folder
preserves descendants' IDs and parent links and validates the entire resulting subtree.
Deleting a folder promotes its immediate child folders to the deleted folder's parent (Home
when absent); the same operation must promote its directly filed notebooks. No notebook or
descendant folder is deleted.

## Compatibility and synchronization

Existing folders have no parent and remain top-level. Both the current local folder file and
wire snapshot deny unknown fields. Adding an optional field is therefore not sufficient for
mixed-version interoperability.

Before enabling any nested-folder writes:

- Define a versioned persisted representation and migration preserving existing folder IDs,
  notebook membership, ordinal allocation, canonical order and atomic-write behavior.
- Define the versioned wire representation and folder-create/move operations, and negotiate
  support with every participating replica. Older clients must not receive or write a
  hierarchy they cannot represent; never silently flatten it. Establish an explicit
  unsupported-version/upgrade path before any incompatible state is produced.
- Use one semantic hierarchy validator in the protocol/reducer and replica projection paths.
  Validate a complete candidate state before committing it. Apply concurrent changes in
  canonical server order, including deterministic rejection/no-op rules for deleted
  parents, competing moves, cycles and depth overflow. Preserve tombstones and operation
  identity. A failed move must not modify any membership or ordering.
- Include parent links in snapshot validation, canonical hashing, startup reconciliation,
  materialization, server restore, portable backups and re-keying. Do not invalidate old flat
  histories merely by upgrading the client. Define downgrade behavior before release.

### NF.2a snapshot contract

`SyncSnapshotV2` has `v = 2` and uses `SnapshotFolderV2` with an optional
`parent_folder_id` (absent means Home). Canonical folder and notebook array order is unchanged.
V1 types and `SNAPSHOT_VERSION` remain unchanged; the V2 constant is separate. Both versions
share validation of notebooks, pages, backgrounds, strokes, text and links. V2 also validates
the complete hierarchy before canonical serialization or hashing.

`SyncSnapshotV2::from_v1` validates and converts a flat snapshot without changing identities,
content or membership. `into_v1` permits conversion only when every folder is top-level; it
refuses nested data rather than flattening it. A flat round trip preserves V1 canonical bytes
and hash. A V2 snapshot is a new version and has its own canonical hash. Neither parser
implicitly upgrades or downgrades the other version.

This is a typed contract, not a server rollout. Do not use V2 with the current V1 ledger,
confirmed snapshot, backup manifest or endpoints. V2 publication, history replay, version
negotiation and downgrade barriers must be implemented before any nested state can be
persisted or sent. The old flat behavior remains the only active product behavior.

## Interface

Kindle: keep the existing folder view, add child folder tiles, a breadcrumb/back path, and a
Notebook/Folder choice when creating inside a folder. At depth three, offer only Notebook.
A move picker excludes the source subtree and destinations that would push any descendant
past the depth limit. Search remains global and displays the containing path. A delete
confirmation describes the promotion behavior rather than implying recursive deletion.

Web: present the same hierarchy, operations, depth limit and deletion semantics. Keep the
existing sort modes applied within each parent, and preserve selection by identity.

## Remaining implementation

- NF.2a: versioned snapshot contract and explicit flat migration (this checkpoint).
- NF.2b: nested operation/reducer and history contract, conflict semantics and activation gates.
- NF.2c: versioned local storage, materialization, migration and backup/restore integration.
- NF.3: Kindle creation, browsing, moves, deletion, search and breadcrumbs.
- NF.4: Web parity, including offline operations and conflict handling.
- NF.5: mixed-version, restore, rollback, convergence and physical Kindle qualification.

No production feature enablement or release version change is included in NF.1.
