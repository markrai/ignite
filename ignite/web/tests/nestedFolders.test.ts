import { describe, expect, it } from "vitest";
import { displayProjection, folderLabel, folderPath, moveTargets } from "../src/model/nestedFolders";
import type { SnapshotFolder } from "../src/model/types";
import { validateSnapshot } from "../src/model/validate";
import { snapshotJson } from "./fixtures";

const ids = Array.from({ length: 6 }, (_, i) => `01a0c450-6c1${i}-7401-8203-04050607081${i}`);
const folders: SnapshotFolder[] = [
  { folder_id: ids[0]!, title: "Work" },
  { folder_id: ids[1]!, title: "Ignite", parent_folder_id: ids[0] },
  { folder_id: ids[2]!, title: "Notes", parent_folder_id: ids[1] },
  { folder_id: ids[3]!, title: "Personal" },
  { folder_id: ids[4]!, title: "Archive", parent_folder_id: ids[3] },
  { folder_id: ids[5]!, title: "Other" },
];

describe("nested folder presentation", () => {
  it("preserves ancestry and direct membership in the verified display projection", () => {
    const flat = validateSnapshot(snapshotJson);
    const raw = { ...flat, v: 2, folders, notebooks: flat.notebooks.map((nb, i) => i === 0 ? { ...nb, folder_id: ids[2] } : nb) };
    const display = displayProjection({ snapshot_version: 2, snapshot: JSON.stringify(raw), history: "{}", outcomes: [] });
    expect(display.folders).toEqual(folders);
    expect(display.notebooks[0]?.folder_id).toBe(ids[2]);
    expect(folderLabel(display.folders, ids[2]!)).toBe("Work / Ignite / Notes");
  });

  it("excludes self, descendants and destinations that overflow subtree depth", () => {
    expect(moveTargets(folders, ids[0]!)).toEqual([]);
    expect(moveTargets(folders, ids[1]!).map((f) => f.folder_id)).toEqual([ids[0], ids[3], ids[5]]);
    expect(moveTargets(folders, ids[2]!).map((f) => f.folder_id)).toEqual([ids[0], ids[1], ids[3], ids[4], ids[5]]);
  });

  it("refuses missing parents, cycles and excessive depth", () => {
    expect(() => folderPath([{ ...folders[0]!, parent_folder_id: "missing" }], ids[0]!)).toThrow();
    expect(() => folderPath([{ ...folders[0]!, parent_folder_id: ids[0] }], ids[0]!)).toThrow();
    expect(() => folderPath([...folders, { folder_id: "fourth", title: "Too deep", parent_folder_id: ids[2] }], "fourth")).toThrow();
  });

  it("preserves strict V1 validation and refuses a mismatched projection version", () => {
    expect(() => validateSnapshot({ ...validateSnapshot(snapshotJson), folders })).toThrow();
    expect(() => displayProjection({ snapshot_version: 2, snapshot: JSON.stringify(snapshotJson), history: "{}", outcomes: [] })).toThrow();
  });
});
