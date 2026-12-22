import { describe, expect, it } from "vitest";
import { ReplicaStore, DB_NAME } from "../src/replica/store";
import { toSeq20 } from "../src/replica/seq";
import { bridge, draft, encoderFor, freshIdb, LIB } from "./replicaHelpers";
import { snapshotJson, manifest } from "./fixtures";
import type { SyncSnapshotV1 } from "../src/model/types";
import type { VersionedCommitContext, VersionedDraft } from "../src/replica/store";

const parent = "01a0c450-6c11-7401-8203-040506070811";
const child = "01a0c450-6c12-7401-8203-040506070812";
const history = JSON.stringify({
  v: 1, deleted_notebooks: [], deleted_pages: [], deleted_strokes: [], known_roots: [],
});

function context(): VersionedCommitContext {
  const snapshot = structuredClone(snapshotJson) as SyncSnapshotV1;
  snapshot.library_id = LIB;
  snapshot.folders = [{ folder_id: parent, title: "Parent" }];
  for (const nb of snapshot.notebooks) {
    delete nb.folder_id;
    for (const page of nb.pages) {
      page.strokes = [];
      page.texts = [];
      page.links = [];
    }
  }
  return {
    head: {
      library_id: LIB,
      genesis_sha256: manifest.snapshot_sha256,
      snapshot_sha256: manifest.snapshot_sha256,
      head_server_seq: 0n,
      protocol_version: 2,
      snapshot_version: 1,
      nested_folders_active: false,
      accept_nested_folders: true,
      accept_replace_stroke_lineages: false,
    },
    snapshot_version: 1,
    snapshot: JSON.stringify(snapshot),
    history,
    confirmed_through: "0",
    request_activation: true,
  };
}

async function setup() {
  const idb = freshIdb();
  const b = await bridge();
  const flat = await ReplicaStore.open(idb);
  const rec = await flat.ensureReplica(LIB, () => b.mintId("replica"));
  flat.close();
  const store = await ReplicaStore.openVersioned(idb);
  const nested: VersionedDraft = {
    operation_id: b.mintId("operation"),
    operation: { type: "create_nested_folder", folder_id: child, title: "Child", parent_folder_id: parent },
  };
  return { idb, b, rec, store, nested };
}

describe("durable versioned replica boundary", () => {
  it("keeps the original identity and bytes across reopen and fences legacy operations", async () => {
    const { idb, b, rec, store, nested } = await setup();
    const row = await store.commitVersionedOp(LIB, nested, context(), b);
    expect(row.client_seq).toBe(toSeq20(1n));
    expect(row.envelope).toContain('"v":2');
    expect(JSON.parse(row.envelope).replica_id).toBe(rec.replica_id);
    store.close();
    const old = idb.open(DB_NAME, 1);
    await expect(new Promise((resolve, reject) => {
      old.onsuccess = () => { old.result.close(); resolve(old.result); };
      old.onerror = () => reject(old.error);
    })).rejects.toMatchObject({ name: "VersionError" });
    const reopened = await ReplicaStore.open(idb);
    const loaded = await reopened.versionedRows(LIB);
    expect(loaded.replica?.wire_version).toBe(2);
    expect(loaded.replica?.replica_id).toBe(rec.replica_id);
    expect(loaded.outbox).toEqual([row]);
    await expect(reopened.outbox(LIB)).rejects.toMatchObject({ code: "replica_version_mismatch" });
    await expect(reopened.overlay(LIB, 0n)).rejects.toMatchObject({ code: "replica_version_mismatch" });
    await expect(reopened.commitOp(LIB, await draft(), await encoderFor())).rejects.toMatchObject({ code: "replica_version_mismatch" });
    await expect(reopened.compact(LIB, 1n)).rejects.toMatchObject({ code: "replica_version_mismatch" });
    await expect(reopened.recordAcks(LIB, [{ client_seq: row.client_seq, operation_id: row.operation_id, server_seq: 1n }])).rejects.toMatchObject({ code: "replica_version_mismatch" });
    expect((await reopened.versionedRows(LIB)).outbox).toEqual([row]);
    reopened.close();
  });

  it("refuses activation with a pending V1 operation without consuming a sequence", async () => {
    const { b, store, nested } = await setup();
    const legacy = await store.commitOp(LIB, await draft(), await encoderFor());
    await expect(store.commitVersionedOp(LIB, nested, context(), b)).rejects.toMatchObject({ code: "outbox_not_drained" });
    const loaded = await store.versionedRows(LIB);
    expect(loaded.outbox).toEqual([legacy]);
    expect(loaded.replica?.wire_version).toBeUndefined();
    expect(loaded.replica?.last_client_seq).toBe(toSeq20(1n));
    store.close();
  });

  it("requires accepted V1 operations to be included in the confirmed checkpoint", async () => {
    const { b, store, nested } = await setup();
    const legacy = await store.commitOp(LIB, {
      kind: "folder",
      operation_id: b.mintId("operation"),
      notebook_id: "",
      page_id: "",
      folder: { type: "create_folder", folder_id: parent, title: "Parent" },
    }, await encoderFor());
    await store.recordAcks(LIB, [{ client_seq: legacy.client_seq, operation_id: legacy.operation_id, server_seq: 1n }]);
    await expect(store.commitVersionedOp(LIB, nested, context(), b)).rejects.toMatchObject({ code: "outbox_not_drained" });
    const confirmed = context();
    confirmed.confirmed_through = "1";
    confirmed.head.head_server_seq = 1n;
    const v2 = await store.commitVersionedOp(LIB, nested, confirmed, b);
    expect(v2.client_seq).toBe(toSeq20(2n));
    const loaded = await store.versionedRows(LIB);
    expect(loaded.accepted[0]?.envelope).toBe(legacy.envelope);
    expect(loaded.outbox).toEqual([v2]);
    store.close();
  });

  it("keeps unrelated flat libraries writable after a versioned switch", async () => {
    const { b, store, nested } = await setup();
    await store.commitVersionedOp(LIB, nested, context(), b);
    const other = b.mintId("operation");
    const rec = await store.ensureReplica(other, () => b.mintId("replica"));
    const row = await store.commitOp(other, await draft(), await encoderFor(other));
    expect(row.client_seq).toBe(toSeq20(1n));
    expect((await store.outbox(other))[0]?.envelope).toBe(row.envelope);
    expect(rec.wire_version).toBeUndefined();
    store.close();
  });

  it("rolls back preparation refusal and does not allocate a sequence", async () => {
    const { b, store, nested } = await setup();
    const denied = context();
    denied.head.accept_nested_folders = false;
    await expect(store.commitVersionedOp(LIB, nested, denied, b)).rejects.toThrow();
    const loaded = await store.versionedRows(LIB);
    expect(loaded.outbox).toEqual([]);
    expect(loaded.replica?.wire_version).toBeUndefined();
    expect(loaded.replica?.last_client_seq).toBe(toSeq20(0n));
    expect((await store.commitVersionedOp(LIB, nested, context(), b)).client_seq).toBe(toSeq20(1n));
    store.close();
  });

  it("serializes competing tabs and retains exact bytes through duplicate ACKs", async () => {
    const { idb, b, store, nested } = await setup();
    const other = await ReplicaStore.openVersioned(idb);
    const second: VersionedDraft = {
      operation_id: b.mintId("operation"),
      operation: { type: "create_nested_folder", folder_id: b.mintId("folder"), title: "Other", parent_folder_id: parent },
    };
    const rows = (await Promise.all([
      store.commitVersionedOp(LIB, nested, context(), b),
      other.commitVersionedOp(LIB, second, context(), b),
    ])).sort((a, z) => a.client_seq.localeCompare(z.client_seq));
    expect(rows.map((row) => row.client_seq)).toEqual([toSeq20(1n), toSeq20(2n)]);
    const acks = rows.map((row, i) => ({ client_seq: row.client_seq, operation_id: row.operation_id, server_seq: 9007199254740993n + BigInt(i) }));
    await store.recordVersionedAcks(LIB, acks);
    await other.recordVersionedAcks(LIB, acks);
    const loaded = await store.versionedRows(LIB);
    expect(loaded.outbox).toEqual([]);
    expect(loaded.accepted.map((row) => row.envelope)).toEqual(rows.map((row) => row.envelope));
    expect(loaded.replica?.acked_client_seq).toBe(toSeq20(2n));
    await expect(store.recordVersionedAcks(LIB, [{ ...acks[0]!, server_seq: 1n }])).rejects.toMatchObject({ code: "ack_mismatch" });
    expect((await store.versionedRows(LIB)).accepted).toEqual(loaded.accepted);
    store.close();
    other.close();
  });

  it("rejects stale confirmed checkpoints and unknown acknowledgements", async () => {
    const { b, store, nested } = await setup();
    const ctx = context();
    ctx.head.head_server_seq = 5n;
    ctx.confirmed_through = "5";
    const row = await store.commitVersionedOp(LIB, nested, ctx, b);
    await expect(store.commitVersionedOp(LIB, { ...nested, operation_id: b.mintId("operation") }, context(), b)).rejects.toMatchObject({ code: "stale_confirmed_state" });
    await expect(store.recordVersionedAcks(LIB, [{ client_seq: toSeq20(2n), operation_id: row.operation_id, server_seq: 6n }])).rejects.toMatchObject({ code: "ack_mismatch" });
    expect((await store.versionedRows(LIB)).outbox).toEqual([row]);
    store.close();
  });
});
