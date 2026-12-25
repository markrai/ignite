import type { SnapshotFolder, SyncSnapshotV1 } from "./types";
import { validateSnapshot } from "./validate";
import type { ReplicaProjection, VersionedOperation } from "../wasm/bridge";

export const MAX_FOLDER_DEPTH = 3;

export type NestedFolderIntent =
  | { type: "create_nested_folder"; folder_id: string; title: string; parent_folder_id?: string }
  | { type: "move_folder"; folder_id: string; parent_folder_id?: string };

export function folderPath(folders: readonly SnapshotFolder[], id: string): SnapshotFolder[] {
  const byId = new Map(folders.map((f) => [f.folder_id, f]));
  const path: SnapshotFolder[] = [];
  const seen = new Set<string>();
  let next: string | undefined = id;
  while (next !== undefined) {
    const folder = byId.get(next);
    if (!folder || seen.has(next) || path.length === MAX_FOLDER_DEPTH) throw new Error("Invalid folder hierarchy.");
    seen.add(next);
    path.unshift(folder);
    next = folder.parent_folder_id;
  }
  return path;
}

export function folderLabel(folders: readonly SnapshotFolder[], id: string): string {
  return folderPath(folders, id).map((f) => f.title).join(" / ");
}

export function moveTargets(folders: readonly SnapshotFolder[], id: string): SnapshotFolder[] {
  const depth = folderPath(folders, id).length;
  const paths = folders.map((f) => ({ f, path: folderPath(folders, f.folder_id) }));
  const height = Math.max(1, ...paths.filter(({ path }) => path.some((f) => f.folder_id === id)).map(({ path }) => path.length - depth + 1));
  return paths.filter(({ path }) => !path.some((f) => f.folder_id === id) && path.length + height <= MAX_FOLDER_DEPTH).map(({ f }) => f);
}

export function displayProjection(projection: ReplicaProjection): SyncSnapshotV1 {
  const raw = JSON.parse(projection.snapshot) as Record<string, unknown>;
  if (raw.v !== projection.snapshot_version) throw new Error("Projection version mismatch.");
  if (projection.snapshot_version === 1) return validateSnapshot(raw);
  const folders = (raw.folders ?? []) as SnapshotFolder[];
  if (!Array.isArray(folders)) throw new Error("Invalid projected folders.");
  const display = validateSnapshot({ ...raw, v: 1, folders: folders.map((folder) => {
    const flat = { ...folder };
    delete flat.parent_folder_id;
    return flat;
  }) });
  const parents = new Map(folders.map((f) => [f.folder_id, f.parent_folder_id]));
  const nested = display.folders.map((f) => {
    const parent = parents.get(f.folder_id);
    if (parent !== undefined && typeof parent !== "string") throw new Error("Invalid folder parent.");
    return parent === undefined ? f : { ...f, parent_folder_id: parent };
  });
  for (const f of nested) folderPath(nested, f.folder_id);
  return { ...display, folders: nested };
}

export function legacyOperation(operation: Record<string, unknown>): VersionedOperation {
  return { type: "legacy", operation };
}
