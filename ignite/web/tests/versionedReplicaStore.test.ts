import { VersionedSyncSession } from "../src/replica/coordinator";
import type { FetchLike } from "../src/api/readOnlyApi";
import { createHash } from "node:crypto";
import { describe, expect, it } from "vitest";
import { ReplicaStore, DB_NAME } from "../src/replica/store";
import { toSeq20 } from "../src/replica/seq";
import { bridge, draft, encoderFor, freshIdb, LIB } from "./replicaHelpers";
import { snapshotJson, manifest } from "./fixtures";
import type { SyncSnapshotV1 } from "../src/model/types";
import type { VersionedCommitContext, VersionedDraft, VersionedOutboxRow } from "../src/replica/store";
import type { ProtocolBridge } from "../src/wasm/bridge";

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

function hash(text: string): string {
  return createHash("sha256").update(text).digest("hex");
}

function verified(b: ProtocolBridge, replicaId: string, rows: VersionedOutboxRow[] = []) {
  const ctx = context();
  const projection = {
    snapshot_version: ctx.snapshot_version,
    snapshot: ctx.snapshot,
    history: ctx.history,
    confirmed_through: "0",
    replica_id: replicaId,
    rows: [],
  };
  const initial = b.projectReplicaPending(projection);
  const final = b.projectReplicaPending({
    ...projection,
    snapshot: initial.snapshot,
    history: initial.history,
    rows: rows.map((row) => ({ envelope: row.envelope })),
  });
  const genesisHash = hash(initial.snapshot);
  const head = {
    ...ctx.head,
    genesis_sha256: genesisHash,
    snapshot_sha256: hash(final.snapshot),
    snapshot_version: final.snapshot_version,
    nested_folders_active: final.snapshot_version === 2,
    head_server_seq: BigInt(rows.length),
  };
  const genesis_response = `{"library_id":"${LIB}","genesis_sha256":"${genesisHash}","snapshot":${initial.snapshot}}`;
  const operations = rows.map((row, i) => `{"server_seq":${i + 1},"envelope":${row.envelope}}`).join(",");
  const tail_responses = rows.length ? [
    `{"library_id":"${LIB}","head_server_seq":${rows.length},"operations":[${operations}],"next_after":${rows.length}}`,
  ] : [];
  const checkpoint = b.verifyConfirmedReplay({
    library_id: LIB,
    genesis_sha256: genesisHash,
    snapshot_sha256: head.snapshot_sha256,
    snapshot_version: head.snapshot_version,
    through_server_seq: head.head_server_seq.toString(),
    genesis_response,
    tail_responses,
    replica_id: replicaId,
  });
  return { head, checkpoint };
}

describe("durable verified checkpoint publication", () => {
  it("recovers a lost ACK and compacts confirmed ACKs atomically across reopen", async () => {
    const { idb, b, rec, store, nested } = await setup();
    const initial = verified(b, rec.replica_id);
    await store.publishVerifiedCheckpoint(LIB, initial.head, initial.checkpoint, true);
    const first = await store.commitVerifiedVersionedOp(LIB, nested, initial.head, b);
    const second = await store.commitVerifiedVersionedOp(LIB, {
      operation_id: b.mintId("operation"),
      operation: { type: "create_nested_folder", folder_id: b.mintId("folder"), title: "Sibling", parent_folder_id: parent },
    }, initial.head, b);
    await store.recordVersionedAcks(LIB, [{ client_seq: first.client_seq, operation_id: first.operation_id, server_seq: 1n }]);
    const caught = verified(b, rec.replica_id, [first, second]);
    await store.publishVerifiedCheckpoint(LIB, caught.head, caught.checkpoint, false);
    store.close();
    const reopened = await ReplicaStore.openVersioned(idb);
    const state = await reopened.versionedRows(LIB);
    expect(state.outbox).toEqual([]);
    expect(state.accepted).toEqual([]);
    expect(state.replica?.acked_client_seq).toBe(toSeq20(2n));
    expect(state.replica?.verified_checkpoint).toEqual(caught.checkpoint);
    await reopened.recordVersionedAcks(LIB, [{ client_seq: second.client_seq, operation_id: second.operation_id, server_seq: 2n }]);
    await expect(reopened.recordVersionedAcks(LIB, [{ client_seq: second.client_seq, operation_id: second.operation_id, server_seq: 3n }])).rejects.toMatchObject({ code: "ack_mismatch" });
    await expect(reopened.publishVerifiedCheckpoint(LIB, initial.head, initial.checkpoint, true)).rejects.toMatchObject({ code: "checkpoint_mismatch" });
    reopened.close();
  });

  it("aborts compaction if an acknowledged row does not have the exact ledger receipt", async () => {
    const { b, rec, store, nested } = await setup();
    const initial = verified(b, rec.replica_id);
    await store.publishVerifiedCheckpoint(LIB, initial.head, initial.checkpoint, true);
    const row = await store.commitVerifiedVersionedOp(LIB, nested, initial.head, b);
    await store.recordVersionedAcks(LIB, [{ client_seq: row.client_seq, operation_id: row.operation_id, server_seq: 2n }]);
    const caught = verified(b, rec.replica_id, [row]);
    const before = await store.versionedRows(LIB);
    await expect(store.publishVerifiedCheckpoint(LIB, caught.head, caught.checkpoint, false)).rejects.toMatchObject({ code: "checkpoint_mismatch" });
    expect(await store.versionedRows(LIB)).toEqual(before);
    store.close();
  });

  it("refuses unverified authoring and checkpoints from another replica", async () => {
    const { b, rec, store, nested } = await setup();
    const initial = verified(b, rec.replica_id);
    await expect(store.commitVerifiedVersionedOp(LIB, nested, initial.head, b)).rejects.toMatchObject({ code: "checkpoint_required" });
    const other = verified(b, b.mintId("replica"));
    await expect(store.publishVerifiedCheckpoint(LIB, other.head, other.checkpoint, true)).rejects.toMatchObject({ code: "checkpoint_mismatch" });
    expect((await store.replica(LIB))?.wire_version).toBeUndefined();
    store.close();
  });

  it("keeps an ACKed suffix ahead of the checkpoint until its exact receipt arrives", async () => {
    const { b, rec, store, nested } = await setup();
    const initial = verified(b, rec.replica_id);
    await store.publishVerifiedCheckpoint(LIB, initial.head, initial.checkpoint, true);
    const first = await store.commitVerifiedVersionedOp(LIB, nested, initial.head, b);
    const second = await store.commitVerifiedVersionedOp(LIB, {
      operation_id: b.mintId("operation"),
      operation: { type: "create_nested_folder", folder_id: b.mintId("folder"), title: "Sibling", parent_folder_id: parent },
    }, initial.head, b);
    await store.recordVersionedAcks(LIB, [first, second].map((row, i) => ({
      client_seq: row.client_seq, operation_id: row.operation_id, server_seq: BigInt(i + 1),
    })));
    const caught = verified(b, rec.replica_id, [first]);
    await store.publishVerifiedCheckpoint(LIB, caught.head, caught.checkpoint, false);
    const state = await store.versionedRows(LIB);
    expect(state.accepted).toEqual([{ ...second, server_seq: toSeq20(2n) }]);
    expect(state.replica?.acked_client_seq).toBe(toSeq20(2n));
    const final = verified(b, rec.replica_id, [first, second]);
    await store.publishVerifiedCheckpoint(LIB, final.head, final.checkpoint, false);
    expect((await store.versionedRows(LIB)).accepted).toEqual([]);
    store.close();
  });
});

function sessionServer(b: ProtocolBridge, replicaId: string) {
  const initial = verified(b, replicaId);
  const rows: VersionedOutboxRow[] = [];
  const expected: VersionedOutboxRow[] = [];
  const posts: string[] = [];
  let gate = true;
  let fault: "lost" | "refuse" | null = null;
  const fetchFn: FetchLike = async (path, init) => {
    const root = `/v1/libraries/${LIB}`;
    const current = verified(b, replicaId, rows);
    if (path === `${root}?protocol=2`) {
      return new Response(JSON.stringify({
        ...current.head, head_server_seq: rows.length, accept_nested_folders: gate,
      }));
    }
    if (path === `${root}/genesis?protocol=2`) {
      return new Response(`{"library_id":"${LIB}","genesis_sha256":"${initial.head.genesis_sha256}","snapshot":${initial.checkpoint.snapshot}}`);
    }
    if (init.method === "GET" && path.startsWith(`${root}/operations?protocol=2&`)) {
      const params = new URLSearchParams(path.split("?")[1]);
      const after = Number(params.get("after"));
      const limit = Number(params.get("limit"));
      const entries = rows.slice(after, after + limit).map((row, i) =>
        `{"server_seq":${after + i + 1},"envelope":${row.envelope}}`,
      );
      return new Response(`{"library_id":"${LIB}","head_server_seq":${rows.length},"operations":[${entries.join(",")}],"next_after":${after + entries.length}}`);
    }
    if (path === `${root}/operations?protocol=2` && init.method === "POST") {
      posts.push(String(init.body));
      expect(init.body).toBe(`{"envelopes":[${expected.map((row) => row.envelope).join(",")}]}`);
      const failure = fault;
      fault = null;
      if (failure === "refuse") {
        return new Response(JSON.stringify({ error: "invalid_operation", message: "refused", envelope_index: 0 }), { status: 422 });
      }
      const results = expected.splice(0).map((row) => {
        rows.push(row);
        return { operation_id: row.operation_id, server_seq: rows.length, outcome: "applied", duplicate: false };
      });
      if (failure === "lost") throw new Error("ACK lost");
      return new Response(JSON.stringify({ library_id: LIB, head_server_seq: rows.length, results }));
    }
    throw new Error("unexpected request");
  };
  return {
    fetchFn, expected, posts,
    gate: (enabled: boolean) => { gate = enabled; },
    fail: (kind: "lost" | "refuse") => { fault = kind; },
  };
}

describe("explicit negotiated versioned session", () => {
  it("recovers a lost ACK before attempting another POST, including across restart", async () => {
    const { idb, b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const make = (storage: ReplicaStore) => new VersionedSyncSession({
      store: storage, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    const first = make(store);
    await expect(first.commit(nested)).rejects.toMatchObject({ code: "checkpoint_required" });
    await first.synchronize();
    const row = await first.commit(nested);
    const local = await first.currentView();
    expect(local.pending).toBe(1);
    expect(local.pendingOperationIds).toEqual([row.operation_id]);
    expect(local.projection.snapshot_version).toBe(2);
    expect(server.posts).toHaveLength(0);
    server.expected.push(row);
    server.fail("lost");
    await expect(first.synchronize()).rejects.toThrow("unreachable");
    expect((await store.versionedRows(LIB)).outbox).toEqual([row]);
    await first.close();
    store.close();
    const reopened = await ReplicaStore.openVersioned(idb);
    const next = make(reopened);
    const state = await next.synchronize();
    expect(state.pending).toBe(0);
    expect(state.accepted).toBe(0);
    expect(state.projection.snapshot_version).toBe(2);
    expect(server.posts).toHaveLength(1);
    await next.close();
    reopened.close();
  });

  it("keeps pending bytes while the gate is off and confirms them when reenabled", async () => {
    const { b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const session = new VersionedSyncSession({
      store, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    await session.synchronize();
    const row = await session.commit(nested);
    server.expected.push(row);
    server.gate(false);
    expect((await session.synchronize()).pending).toBe(1);
    expect(server.posts).toEqual([]);
    await expect(session.commit(nested)).rejects.toMatchObject({ code: "checkpoint_required" });
    server.gate(true);
    expect((await session.synchronize()).pending).toBe(0);
    expect(server.posts).toHaveLength(1);
    await session.close();
    store.close();
  });

  it("persists a definitive refusal without replacing or dropping the original row", async () => {
    const { b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const session = new VersionedSyncSession({
      store, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    await session.synchronize();
    const row = await session.commit(nested);
    server.expected.push(row);
    server.fail("refuse");
    await expect(session.synchronize()).rejects.toMatchObject({ status: 422 });
    const state = await store.versionedRows(LIB);
    expect(state.outbox).toEqual([row]);
    expect(state.replica?.conflict?.operation_id).toBe(row.operation_id);
    await expect(session.synchronize()).rejects.toMatchObject({ code: "conflict" });
    await session.retryAfterConflict();
    expect((await session.synchronize()).pending).toBe(0);
    expect(server.posts[1]).toBe(server.posts[0]);
    await session.close();
    store.close();
  });
});
