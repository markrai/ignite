import { VersionedSyncSession, versionedAutoSyncDelay, versionedTransient } from "../src/replica/coordinator";
import { ApiError } from "../src/api/readOnlyApi";
import { displayProjection, legacyOperation } from "../src/model/nestedFolders";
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
  const final = rows.reduce((state, row, index) => b.projectReplicaPending({
    ...projection,
    replica_id: JSON.parse(row.envelope).replica_id as string,
    snapshot_version: state.snapshot_version,
    snapshot: state.snapshot,
    history: state.history,
    confirmed_through: String(index),
    rows: [{ envelope: row.envelope }],
  }), initial);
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
  const requests: string[] = [];
  let gate = true;
  let fault: "lost" | "refuse" | null = null;
  const fetchFn: FetchLike = async (path, init) => {
    requests.push(path);
    const root = `/v1/libraries/${LIB}`;
    const current = verified(b, replicaId, rows);
    if (path === `${root}?protocol=2`) {
      return new Response(JSON.stringify({
        ...current.head, head_server_seq: rows.length, accept_nested_folders: gate,
      }));
    }
    if (path === `${root}/genesis-transfer?protocol=2`) {
      return new Response(JSON.stringify({
        v: 1, library_id: LIB, genesis_sha256: initial.head.genesis_sha256,
        byte_len: new TextEncoder().encode(initial.checkpoint.snapshot).byteLength,
      }));
    }
    if (path === `${root}/genesis-transfer/0?protocol=2&sha256=${initial.head.genesis_sha256}`) {
      return new Response(new TextEncoder().encode(initial.checkpoint.snapshot));
    }
    if (path === `${root}/genesis?protocol=2`) {
      throw new Error("indexed genesis should be used");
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
    fetchFn, expected, posts, requests,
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

describe("automatic V2 runtime synchronization", () => {
  it("does not schedule network work in active editor modes or on definitive refusal", () => {
    const idle = { mode: "read" as const, busy: false, fault: false, transient: false, pending: 0, accepted: 0, gate: true };
    expect(versionedAutoSyncDelay(idle)).toBe(15_000);
    expect(versionedAutoSyncDelay({ ...idle, pending: 1 })).toBe(1_200);
    expect(versionedAutoSyncDelay({ ...idle, accepted: 1 })).toBe(1_200);
    expect(versionedAutoSyncDelay({ ...idle, pending: 1, gate: false })).toBe(15_000);
    expect(versionedAutoSyncDelay({ ...idle, mode: "ink", pending: 1 })).toBeNull();
    expect(versionedAutoSyncDelay({ ...idle, mode: "type", pending: 1 })).toBeNull();
    expect(versionedAutoSyncDelay({ ...idle, busy: true })).toBeNull();
    expect(versionedAutoSyncDelay({ ...idle, fault: true })).toBeNull();
    expect(versionedAutoSyncDelay({ ...idle, fault: true, transient: true, pending: 1 })).toBe(15_000);
    expect(versionedTransient(new ApiError(0, "The sync server is unreachable."))).toBe(true);
    expect(versionedTransient(new ApiError(0, "Malformed negotiated library capabilities"))).toBe(false);
  });

  it("probes an unchanged verified head without replay and observes a disabled gate", async () => {
    const { b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const requests: string[] = [];
    const session = new VersionedSyncSession({
      store, bridge: b, libraryId: LIB, token: null, requestActivation: true,
      fetchFn: async (path, init) => {
        requests.push(path);
        return server.fetchFn(path, init);
      },
    });
    await session.synchronize();
    const row = await session.commit(nested);
    server.expected.push(row);
    const uploaded = await session.synchronize(false);
    expect(uploaded.pending).toBe(0);
    expect(uploaded.projection.snapshot_version).toBe(2);
    requests.length = 0;
    const idle = await session.synchronize(false);
    expect(idle.projection.snapshot).toBe(uploaded.projection.snapshot);
    expect(requests).toEqual([`/v1/libraries/${LIB}?protocol=2`]);
    server.gate(false);
    requests.length = 0;
    expect((await session.synchronize(false)).head.accept_nested_folders).toBe(false);
    expect(requests).toEqual([`/v1/libraries/${LIB}?protocol=2`]);
    await expect(session.commit(nested)).rejects.toMatchObject({ code: "checkpoint_required" });
    expect(server.posts).toHaveLength(1);
    await session.close();
    store.close();
  });

  it("durably projects V2 text and paper operations and replays their exact bytes", async () => {
    const { b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const session = new VersionedSyncSession({
      store, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    await session.synchronize();
    const activation = await session.commit(nested);
    server.expected.push(activation);
    const initial = displayProjection((await session.synchronize()).projection);
    const notebook = initial.notebooks.find((n) => n.pages.some((p) => p.background.kind === "blob"))!;
    const page = notebook.pages.find((p) => p.background.kind === "blob")!;
    const target = { notebook_id: notebook.notebook_id, page_id: page.page_id };
    const text = {
      text_id: b.mintId("text"), x: 1000, y: 2000, width: 5000, font_size: 340,
      face: "default-sans-v1", content: "A note",
    };
    const queue = async (operation: Record<string, unknown>) => {
      const row = await session.commit({ operation_id: b.mintId("operation"), operation: legacyOperation({ ...target, ...operation }) });
      server.expected.push(row);
      return row;
    };
    const view = async () => displayProjection((await session.currentView()).projection).notebooks
      .find((n) => n.notebook_id === target.notebook_id)!.pages.find((p) => p.page_id === target.page_id)!;
    await queue({ type: "add_text", text });
    expect((await view()).texts).toEqual([text]);
    const edited = { ...text, content: "Revised note" };
    await queue({ type: "update_text", text: edited });
    await queue({ type: "set_page_background", background: { kind: "blank" } });
    const paper = await view();
    expect(paper.background).toEqual({ kind: "blank" });
    expect(paper.texts).toEqual([edited]);
    expect(paper.render).toEqual(page.render);
    expect(paper.strokes).toEqual(page.strokes);
    expect(paper.links).toEqual(page.links);
    await queue({ type: "delete_text", text_id: text.text_id });
    expect((await view()).texts).toEqual([]);
    const queued = (await store.versionedRows(LIB)).outbox;
    expect(queued).toHaveLength(4);
    const final = await session.synchronize(false);
    expect(final.pending).toBe(0);
    expect(server.posts.at(-1)).toBe(`{"envelopes":[${queued.map((r) => r.envelope).join(",")}]}`);
    expect((await view()).background).toEqual({ kind: "blank" });
    expect((await view()).texts).toEqual([]);
    await session.close();
    store.close();
  });
});

describe("independent V2 replicas converge across a deleted destination", () => {
  it("retains original bytes and converges both durable stores after a lost response", async () => {
    const a = await setup();
    const otherIdb = freshIdb();
    let otherStore = await ReplicaStore.openVersioned(otherIdb);
    const server = sessionServer(a.b, a.rec.replica_id);
    const make = (store: ReplicaStore, requestActivation: boolean) => new VersionedSyncSession({
      store, bridge: a.b, libraryId: LIB, token: null, requestActivation, fetchFn: server.fetchFn,
    });
    let firstStore = a.store;
    let first = make(firstStore, true);
    let other = make(otherStore, false);
    try {
      await first.synchronize();
      const activation = await first.commit(a.nested);
      const destination = a.b.mintId("folder");
      const createDestination = await first.commit({
        operation_id: a.b.mintId("operation"),
        operation: { type: "create_nested_folder", folder_id: destination, title: "Destination" },
      });
      server.expected.push(activation, createDestination);
      await first.synchronize();
      await other.synchronize();
      const otherReplica = (await otherStore.replica(LIB))!.replica_id;
      expect(otherReplica).not.toBe(a.rec.replica_id);

      const move = await first.commit({
        operation_id: a.b.mintId("operation"),
        operation: { type: "move_folder", folder_id: child, parent_folder_id: destination },
      });
      const initial = displayProjection((await first.currentView()).projection);
      expect(initial.folders.find((f) => f.folder_id === child)?.parent_folder_id).toBe(destination);
      const nb = initial.notebooks[0]!;
      const page = nb.pages[0]!;
      const localStroke = async (session: VersionedSyncSession, x: number) => {
        const id = a.b.mintId("stroke");
        return session.commit({
          operation_id: a.b.mintId("operation"),
          operation: legacyOperation({
            type: "add_stroke", notebook_id: nb.notebook_id, page_id: page.page_id,
            stroke: { stroke_id: id, root_id: id, style: "legacy-fixed-v1", points: [{ x, y: 2000 }, { x: x + 500, y: 2500 }] },
          }),
        });
      };
      const inkA = await localStroke(first, 1000);
      const deletion = await other.commit({
        operation_id: a.b.mintId("operation"),
        operation: legacyOperation({ type: "delete_folder", folder_id: destination }),
      });
      const inkB = await localStroke(other, 2000);
      server.expected.push(deletion, inkB);
      await other.synchronize();
      server.gate(false);
      const paused = await first.synchronize();
      expect(paused.pending).toBe(2);
      expect(paused.projection.outcomes).toEqual(["noop", "applied"]);
      expect((await firstStore.versionedRows(LIB)).outbox).toEqual([move, inkA]);
      server.gate(true);

      server.expected.push(move, inkA);
      server.fail("lost");
      await expect(first.synchronize()).rejects.toThrow("unreachable");
      expect((await firstStore.versionedRows(LIB)).outbox).toEqual([move, inkA]);
      await first.close();
      firstStore.close();
      firstStore = await ReplicaStore.openVersioned(a.idb);
      first = make(firstStore, false);
      expect((await firstStore.versionedRows(LIB)).outbox).toEqual([move, inkA]);
      await other.close();
      otherStore.close();
      otherStore = await ReplicaStore.openVersioned(otherIdb);
      other = make(otherStore, false);
      const stateB = await other.synchronize();
      const postsBefore = server.posts.length;
      const stateA = await first.synchronize();
      expect(server.posts).toHaveLength(postsBefore);
      expect(stateA.pending).toBe(0);
      expect(stateB.pending).toBe(0);
      expect(stateA.head.head_server_seq).toBe(6n);
      expect(stateB.head.head_server_seq).toBe(6n);
      expect(stateA.head.snapshot_sha256).toBe(stateB.head.snapshot_sha256);
      expect(hash(stateA.projection.snapshot)).toBe(stateA.head.snapshot_sha256);
      expect(stateA.projection.snapshot).toBe(stateB.projection.snapshot);
      expect(stateA.projection.history).toBe(stateB.projection.history);
      const final = displayProjection(stateA.projection);
      expect(final.folders.find((f) => f.folder_id === child)?.parent_folder_id).toBe(parent);
      expect(final.folders.some((f) => f.folder_id === destination)).toBe(false);
      expect(final.notebooks[0]!.pages[0]!.strokes).toHaveLength(page.strokes.length + 2);
      expect((await firstStore.replica(LIB))?.replica_id).toBe(a.rec.replica_id);
      expect((await otherStore.replica(LIB))?.replica_id).toBe(otherReplica);
      expect(server.posts.at(-1)).toBe(`{"envelopes":[${move.envelope},${inkA.envelope}]}`);
    } finally {
      await first.close();
      await other.close();
      firstStore.close();
      otherStore.close();
    }
  });
});

describe("durable replay generation cache", () => {
  it("reopens the published generation and requests only a verified suffix", async () => {
    const { idb, b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const make = (storage: ReplicaStore) => new VersionedSyncSession({
      store: storage, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    const first = make(store);
    await first.synchronize();
    const row = await first.commit(nested);
    server.expected.push(row);
    const uploaded = await first.synchronize();
    const cached = await store.readReplayGeneration(LIB);
    expect(cached?.confirmed_through).toBe("1");
    expect(cached?.replica?.operations[0]?.envelope).toBe(row.envelope);
    expect(cached?.generation.chunks.length).toBeGreaterThan(0);
    const stored = (await store.replica(LIB))?.verified_checkpoint;
    expect(stored?.snapshot).toBeUndefined();
    expect(stored?.history).toBeUndefined();
    expect((await store.readVerifiedView(LIB, b)).checkpoint).toEqual(verified(b, rec.replica_id, [row]).checkpoint);
    await first.close();
    store.close();
    const reopened = await ReplicaStore.openVersioned(idb);
    const second = make(reopened);
    expect(await reopened.readReplayGeneration(LIB)).toEqual(cached);
    server.requests.length = 0;
    const unchanged = await second.synchronize();
    expect(server.requests).toEqual([`/v1/libraries/${LIB}?protocol=2`]);
    expect(unchanged.projection.snapshot).toBe(uploaded.projection.snapshot);
    const edit = await second.commit({
      operation_id: b.mintId("operation"),
      operation: legacyOperation({ type: "rename_folder", folder_id: child, title: "Renamed" }),
    });
    server.expected.push(edit);
    server.requests.length = 0;
    const next = await second.synchronize();
    expect(server.requests.filter((p) => p.includes("/genesis"))).toEqual([]);
    expect(server.requests.filter((p) => p.includes("&after="))).toEqual([
      `/v1/libraries/${LIB}/operations?protocol=2&after=1&limit=1`,
    ]);
    expect(next.pending).toBe(0);
    const updated = await reopened.readReplayGeneration(LIB);
    expect(updated?.confirmed_through).toBe("2");
    expect(updated?.replica?.operations.map((r) => r.envelope)).toEqual([row.envelope, edit.envelope]);
    expect(updated?.generation.manifest_sha256).not.toBe(cached?.generation.manifest_sha256);
    await second.close();
    reopened.close();
  });

  it("refuses a corrupted generation without discarding pending operations", async () => {
    const { idb, b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const make = (storage: ReplicaStore) => new VersionedSyncSession({
      store: storage, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    const first = make(store);
    await first.synchronize();
    const row = await first.commit(nested);
    const cache = (await store.readReplayGeneration(LIB))!;
    await first.close();
    store.close();
    const open = idb.open(DB_NAME);
    const db = await new Promise<IDBDatabase>((resolve, reject) => {
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    const tx = db.transaction("replay_chunks", "readwrite");
    const chunk = cache.generation.chunks[0]!;
    tx.objectStore("replay_chunks").put({ library_id: LIB, sha256: chunk.sha256, bytes: chunk.bytes + " " });
    await new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error);
      tx.onerror = () => reject(tx.error);
    });
    db.close();
    const reopened = await ReplicaStore.openVersioned(idb);
    const session = make(reopened);
    await expect(session.synchronize()).rejects.toThrow();
    expect((await reopened.versionedRows(LIB)).outbox).toEqual([row]);
    expect(server.posts).toEqual([]);
    await session.close();
    reopened.close();
  });
});

describe("replay generation upgrade and atomic publication", () => {
  it("upgrades schema 2 with existing V2 identity and exact pending bytes intact", async () => {
    const { b, store, nested } = await setup();
    const row = await store.commitVersionedOp(LIB, nested, context(), b);
    const original = await store.versionedRows(LIB);
    store.close();
    const idb = freshIdb();
    const open = idb.open(DB_NAME, 2);
    open.onupgradeneeded = () => {
      const db = open.result;
      db.createObjectStore("replica", { keyPath: "library_id" });
      db.createObjectStore("outbox", { keyPath: ["library_id", "client_seq"] });
      db.createObjectStore("accepted", { keyPath: ["library_id", "client_seq"] });
    };
    const db = await new Promise<IDBDatabase>((resolve, reject) => {
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    const tx = db.transaction(["replica", "outbox"], "readwrite");
    tx.objectStore("replica").add(original.replica!);
    tx.objectStore("outbox").add(row);
    await new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error);
    });
    db.close();
    const upgraded = await ReplicaStore.openVersioned(idb);
    expect(await upgraded.versionedRows(LIB)).toEqual(original);
    expect(await upgraded.readReplayGeneration(LIB)).toBeUndefined();
    const old = idb.open(DB_NAME, 2);
    await expect(new Promise((resolve, reject) => {
      old.onsuccess = () => { old.result.close(); resolve(old.result); };
      old.onerror = () => reject(old.error);
    })).rejects.toMatchObject({ name: "VersionError" });
    upgraded.close();
  });

  it("aborts checkpoint and chunk replacement together if a generation is malformed", async () => {
    const { b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const session = new VersionedSyncSession({
      store, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    await session.synchronize();
    const row = await session.commit(nested);
    const original = await store.versionedRows(LIB);
    const base = (await store.readReplayGeneration(LIB))!;
    const initial = verified(b, rec.replica_id);
    const target = verified(b, rec.replica_id, [row]);
    const result = b.verifyReplayGeneration({
      replay: {
        library_id: LIB,
        genesis_sha256: target.head.genesis_sha256,
        through_server_seq: "1",
        snapshot_version: 2,
        snapshot_sha256: target.head.snapshot_sha256,
        genesis_response: "",
        tail_responses: [`{"library_id":"${LIB}","head_server_seq":1,"operations":[{"server_seq":1,"envelope":${row.envelope}}],"next_after":1}`],
        replica_id: rec.replica_id,
      },
      previous: base,
    });
    expect(result.checkpoint).toEqual(target.checkpoint);
    expect(initial.checkpoint.confirmed_through).toBe("0");
    const broken = {
      ...result.generation,
      chunks: [...result.generation.chunks, result.generation.chunks[0]!],
    };
    await expect(store.publishVerifiedCheckpoint(LIB, target.head, result.checkpoint, true, broken, b))
      .rejects.toMatchObject({ code: "checkpoint_mismatch" });
    const damaged = {
      ...result.generation,
      chunks: result.generation.chunks.map((chunk, i) => i === 0 ? { ...chunk, bytes: chunk.bytes + " " } : chunk),
    };
    await expect(store.publishVerifiedCheckpoint(LIB, target.head, result.checkpoint, true, damaged, b))
      .rejects.toMatchObject({ code: "checkpoint_mismatch" });
    expect(await store.versionedRows(LIB)).toEqual(original);
    expect(await store.readReplayGeneration(LIB)).toEqual(base);
    expect((await store.versionedRows(LIB)).outbox).toEqual([row]);
    await session.close();
    store.close();
  });
});

describe("authoritative browser checkpoint generation", () => {
  it("upgrades a schema 3 duplicate payload without changing queued bytes or replica identity", async () => {
    const { b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const make = (storage: ReplicaStore) => new VersionedSyncSession({
      store: storage, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    const session = make(store);
    await session.synchronize();
    const row = await session.commit(nested);
    const original = await store.versionedRows(LIB);
    const base = (await store.readReplayGeneration(LIB))!;
    const checkpoint = (await store.readVerifiedView(LIB, b)).checkpoint!;
    await session.close();
    store.close();

    const idb = freshIdb();
    const open = idb.open(DB_NAME, 3);
    open.onupgradeneeded = () => {
      const db = open.result;
      db.createObjectStore("replica", { keyPath: "library_id" });
      db.createObjectStore("outbox", { keyPath: ["library_id", "client_seq"] });
      db.createObjectStore("accepted", { keyPath: ["library_id", "client_seq"] });
      db.createObjectStore("replay_chunks", { keyPath: ["library_id", "sha256"] });
    };
    const db = await new Promise<IDBDatabase>((resolve, reject) => {
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    const tx = db.transaction(["replica", "outbox", "replay_chunks"], "readwrite");
    tx.objectStore("replica").add({ ...original.replica!, verified_checkpoint: checkpoint });
    tx.objectStore("outbox").add(row);
    for (const chunk of base.generation.chunks) {
      tx.objectStore("replay_chunks").add({ library_id: LIB, ...chunk });
    }
    await new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error);
    });
    db.close();

    const upgraded = await ReplicaStore.openVersioned(idb);
    const legacy = await upgraded.readVerifiedView(LIB, b);
    expect(legacy.checkpoint).toEqual(checkpoint);
    expect(legacy.outbox).toEqual([row]);
    expect(await upgraded.readReplayGeneration(LIB)).toEqual(base);
    const initial = verified(b, rec.replica_id);
    await upgraded.publishVerifiedCheckpoint(LIB, initial.head, checkpoint, true, base.generation, b);
    const migrated = await upgraded.versionedRows(LIB);
    expect(migrated.replica).toEqual(original.replica);
    expect(migrated.outbox).toEqual(original.outbox);
    expect((await upgraded.readVerifiedView(LIB, b)).checkpoint).toEqual(checkpoint);
    await expect(upgraded.publishVerifiedCheckpoint(LIB, initial.head, checkpoint, true))
      .rejects.toMatchObject({ code: "checkpoint_mismatch" });
    expect(await upgraded.versionedRows(LIB)).toEqual(migrated);
    const old = idb.open(DB_NAME, 3);
    await expect(new Promise((resolve, reject) => {
      old.onsuccess = () => { old.result.close(); resolve(old.result); };
      old.onerror = () => reject(old.error);
    })).rejects.toMatchObject({ name: "VersionError" });
    upgraded.close();
  });

  it("refuses corrupted chunks during both display and authoring without consuming a sequence", async () => {
    const { idb, b, rec, store, nested } = await setup();
    const server = sessionServer(b, rec.replica_id);
    const session = new VersionedSyncSession({
      store, bridge: b, libraryId: LIB, token: null, requestActivation: true, fetchFn: server.fetchFn,
    });
    await session.synchronize();
    const original = await store.versionedRows(LIB);
    const generation = (await store.readReplayGeneration(LIB))!.generation;
    const chunk = generation.chunks[0]!;
    const open = idb.open(DB_NAME);
    const db = await new Promise<IDBDatabase>((resolve, reject) => {
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    const tx = db.transaction("replay_chunks", "readwrite");
    tx.objectStore("replay_chunks").delete([LIB, chunk.sha256]);
    await new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onabort = () => reject(tx.error);
    });
    db.close();
    await expect(session.currentView()).rejects.toMatchObject({ code: "checkpoint_mismatch" });
    await expect(session.commit(nested)).rejects.toMatchObject({ code: "checkpoint_mismatch" });
    expect(await store.versionedRows(LIB)).toEqual(original);
    expect(server.posts).toEqual([]);
    await session.close();
    store.close();
  });
});
