// S3B durable browser replica state in IndexedDB (`scribe-web-sync`).
//
// Stores (all keyed per library; this browser profile is one replica per library):
//   replica   {library_id, replica_id, last_client_seq, acked_client_seq, conflict}
//   outbox    [library_id, client_seq] → exact canonical envelope text, not yet ACKed
//   accepted  [library_id, client_seq] → same, plus the server_seq the server assigned
//
// Sequences are SEQ20 strings (full u64, order-preserving). The bearer token is NEVER stored
// here — it lives only in sessionStorage.
//
// Invariants:
//   * A stroke commit is ONE readwrite transaction over {replica, outbox}: read
//     last_client_seq, encode the envelope (synchronous WASM), write the outbox row and
//     advance last_client_seq. Any failure aborts it: no sequence is consumed, nothing written.
//     IndexedDB serializes overlapping readwrite transactions, so two tabs can never allocate
//     the same client_seq.
//   * Outbox rows are immutable: the exact text is resent verbatim until ACKed (lost-ACK
//     retries are deduplicated by the server by OperationId).
//   * ACK moves outbox → accepted atomically (bytes kept) and advances acked_client_seq.
//   * Accepted rows are compacted once a displayed snapshot's through_server_seq ≥ server_seq.

import type { BackgroundRef, PageSpec, SyncStroke, SyncText } from "../model/types";
import type { NegotiatedLibraryHead } from "../api/readOnlyApi";
import { parseLossless, SEQUENCE_KEYS } from "../model/lossless";
import type { ProtocolBridge, ReplicaProjectionRequest, VerifiedReplicaCheckpoint, VerifiedReceipt, VersionedOperation, PreviousReplayGeneration, ReplayGeneration } from "../wasm/bridge";
import { fromSeq20, nextSeq, REPLICA_SEQUENCE_EXHAUSTED, SequenceError, toSeq20 } from "./seq";

export const DB_NAME = "scribe-web-sync";
const VERSIONED_DB_VERSION = 4;
const GENERATION_STORE = "replay_chunks";

type StoredCheckpoint = Omit<VerifiedReplicaCheckpoint, "snapshot" | "history"> & {
  snapshot?: string;
  history?: string;
};

type RestoreBridge = Pick<ProtocolBridge, "restoreReplayGeneration">;
type AuthoringBridge = Pick<ProtocolBridge, "prepareReplicaOperation"> & Partial<RestoreBridge>;

export interface ConflictInfo {
  client_seq: string;
  operation_id: string;
  status: number;
  code: string;
  message: string;
}

export interface ReplicaRecord {
  library_id: string;
  replica_id: string;
  /** SEQ20 of the last allocated client_seq ("000…0" before the first stroke). */
  last_client_seq: string;
  /** SEQ20 of the last client_seq the server ACKed. */
  acked_client_seq: string;
  /** Fail-closed state: set on a semantic/sequencing refusal. Pending rows are preserved. */
  conflict: ConflictInfo | null;
  wire_version?: 2;
  versioned_through?: string;
  versioned_snapshot_version?: 1 | 2;
  verified_checkpoint?: StoredCheckpoint;
  replay_generation?: Pick<ReplayGeneration, "manifest_sha256" | "manifest">;
}

/** The semantic intent of one erase gesture (`EraseRegion`; radius is fixed by Rust). */
export interface EraseIntent {
  /** Lineage roots of every stroke visible on the page at pointer down. */
  observed_roots: string[];
  /** Down point followed by each sample, canonical page units (no pressure). */
  path: { x: number; y: number }[];
}

interface DraftBase {
  operation_id: string;
  notebook_id: string;
  page_id: string;
}

/** AddStroke. `kind` is absent on rows written before browser erase existed. */
export interface StrokeDraft extends DraftBase {
  kind?: "add";
  /** Presentation copy of the stroke carried by the envelope (overlay rendering only). */
  stroke: SyncStroke;
}

export interface EraseDraft extends DraftBase {
  kind: "erase";
  /** Presentation copy of the intent carried by the envelope (overlay projection only). */
  erase: EraseIntent;
}

/** One library-level folder operation (the wire `SyncOperationV1` payload). */
export type FolderIntent =
  | { type: "create_folder"; folder_id: string; title: string }
  | { type: "rename_folder"; folder_id: string; title: string }
  | { type: "delete_folder"; folder_id: string }
  | { type: "set_notebook_folder"; notebook_id: string; folder_id?: string };

/** A folder operation. Library-level: `notebook_id`/`page_id` are empty (no page). */
export interface FolderDraft extends DraftBase {
  kind: "folder";
  folder: FolderIntent;
}

/** Notebook/page structure (wire `SyncOperationV1` payload, minus `move_page`). */
export type StructureIntent =
  | { type: "create_notebook"; notebook_id: string; title: string; after_notebook_id?: string; first_page: PageSpec }
  | { type: "rename_notebook"; notebook_id: string; title: string }
  | { type: "delete_notebook"; notebook_id: string }
  | { type: "create_page"; notebook_id: string; page: PageSpec; after_page_id?: string }
  | { type: "delete_page"; notebook_id: string; page_id: string };

export interface StructureDraft extends DraftBase {
  kind: "structure";
  structure: StructureIntent;
}

/** Wire `SetPageBackground` — page paper only; strokes/text/links stay. */
export type SetPageBackgroundIntent = {
  type: "set_page_background";
  notebook_id: string;
  page_id: string;
  background: BackgroundRef;
};

export interface SetPageBackgroundDraft extends DraftBase {
  kind: "set_page_background";
  set_page_background: SetPageBackgroundIntent;
}

export interface UndoDraft extends DraftBase {
  kind: "undo";
  /** Lineage root of the newest visible stroke (may differ from a fragment's stroke_id). */
  root_id: string;
}

export interface TextAddDraft extends DraftBase {
  kind: "add_text";
  text: SyncText;
}

export interface TextUpdateDraft extends DraftBase {
  kind: "update_text";
  text: SyncText;
}

export interface TextDeleteDraft extends DraftBase {
  kind: "delete_text";
  text_id: string;
}

/** What the commit needs to build the envelope, minus the sequence it allocates. */
export type OpDraft =
  | StrokeDraft
  | EraseDraft
  | FolderDraft
  | StructureDraft
  | SetPageBackgroundDraft
  | UndoDraft
  | TextAddDraft
  | TextUpdateDraft
  | TextDeleteDraft;

export type PendingOp = OpDraft & {
  library_id: string;
  client_seq: string;
  /** Exact canonical SyncEnvelopeV1 text from the Rust bridge. Never re-encoded. */
  envelope: string;
};

export type AcceptedOp = PendingOp & { server_seq: string };

export interface VersionedOutboxRow {
  library_id: string;
  client_seq: string;
  operation_id: string;
  envelope: string;
}

export interface VersionedAcceptedRow extends VersionedOutboxRow {
  server_seq: string;
}

export interface VersionedReplicaRows {
  replica: ReplicaRecord | null;
  outbox: VersionedOutboxRow[];
  accepted: VersionedAcceptedRow[];
}

export interface VersionedCommitContext {
  head: NegotiatedLibraryHead;
  snapshot_version: 1 | 2;
  snapshot: string;
  history: string;
  confirmed_through: string;
  request_activation: boolean;
}

export interface VersionedDraft {
  operation_id: string;
  operation: VersionedOperation;
}

function requireMode(rec: ReplicaRecord | undefined | null, version: 1 | 2): void {
  if ((rec?.wire_version ?? 1) !== version) {
    throw new StoreError("replica_version_mismatch", "This library requires a compatible replica protocol.");
  }
}

const ENVELOPE_SEQUENCE_KEYS = new Set([...SEQUENCE_KEYS, "client_seq"]);

function requireEnvelopeIdentity(row: VersionedOutboxRow, replicaId: string, allowLegacy = false): void {
  const value = parseLossless(row.envelope, ENVELOPE_SEQUENCE_KEYS);
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new StoreError("invalid_envelope", "Invalid prepared operation.");
  }
  const env = value as Record<string, unknown>;
  if (
    (env.v !== 2 && !(allowLegacy && env.v === 1)) ||
    env.library_id !== row.library_id ||
    env.replica_id !== replicaId ||
    env.operation_id !== row.operation_id ||
    env.client_seq !== fromSeq20(row.client_seq)
  ) {
    throw new StoreError("invalid_envelope", "Prepared operation identity does not match the outbox.");
  }
}


export function isErase(op: OpDraft): op is EraseDraft {
  return op.kind === "erase";
}

export function isFolder(op: OpDraft): op is FolderDraft {
  return op.kind === "folder";
}

export function isStructure(op: OpDraft): op is StructureDraft {
  return op.kind === "structure";
}

export function isSetPageBackground(op: OpDraft): op is SetPageBackgroundDraft {
  return op.kind === "set_page_background";
}

export function isUndo(op: OpDraft): op is UndoDraft {
  return op.kind === "undo";
}

export function isTextAdd(op: OpDraft): op is TextAddDraft {
  return op.kind === "add_text";
}

export function isTextUpdate(op: OpDraft): op is TextUpdateDraft {
  return op.kind === "update_text";
}

export function isTextDelete(op: OpDraft): op is TextDeleteDraft {
  return op.kind === "delete_text";
}

export function isTextOp(op: OpDraft): op is TextAddDraft | TextUpdateDraft | TextDeleteDraft {
  return op.kind === "add_text" || op.kind === "update_text" || op.kind === "delete_text";
}

/** Synchronous envelope encoder (the WASM bridge). Throws on refusal. */
export type Encoder = (replicaId: string, clientSeq: string, draft: OpDraft) => string;

export class StoreError extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = "StoreError";
  }
}

const ZERO = toSeq20(0n);
const OPEN_RETRIES = 8;

function isRetryableOpen(e: unknown): boolean {
  const name = e instanceof DOMException ? e.name : "";
  const msg = e instanceof Error ? e.message : String(e);
  return name === "InvalidStateError" || name === "AbortError" || /closing|InvalidStateError|AbortError/i.test(msg);
}

function delay(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function req<T>(r: IDBRequest<T>): Promise<T> {
  return new Promise((res, rej) => {
    r.onsuccess = () => res(r.result);
    r.onerror = () => rej(r.error);
  });
}

function done(tx: IDBTransaction): Promise<void> {
  return new Promise((res, rej) => {
    tx.oncomplete = () => res();
    tx.onabort = () => rej(tx.error ?? new StoreError("aborted", "transaction aborted"));
    tx.onerror = () => undefined; // reported through onabort
  });
}

function range(lib: string): IDBKeyRange {
  return IDBKeyRange.bound([lib, ZERO], [lib, "99999999999999999999"]);
}

function generationRange(lib: string): IDBKeyRange {
  return IDBKeyRange.bound([lib, ""], [lib, "\uffff"]);
}

interface GenerationRow {
  library_id: string;
  sha256: string;
  bytes: string;
}

function previousGeneration(
  rec: ReplicaRecord | undefined | null,
  chunks: GenerationRow[],
  lib: string,
): PreviousReplayGeneration | undefined {
  if (!rec?.replay_generation) {
    if (chunks.length || (rec?.verified_checkpoint &&
        (typeof rec.verified_checkpoint.snapshot !== "string" ||
         typeof rec.verified_checkpoint.history !== "string"))) {
      throw new StoreError("checkpoint_mismatch", "Missing or unbound replay generation.");
    }
    return undefined;
  }
  const checkpoint = rec.verified_checkpoint;
  if (rec.wire_version !== 2 || !checkpoint || checkpoint.library_id !== lib ||
      checkpoint.replica?.replica_id !== rec.replica_id) {
    throw new StoreError("checkpoint_mismatch", "Replay generation is not bound to a verified replica.");
  }
  return {
    library_id: checkpoint.library_id,
    genesis_sha256: checkpoint.genesis_sha256,
    confirmed_through: checkpoint.confirmed_through,
    snapshot_version: checkpoint.snapshot_version,
    snapshot_sha256: checkpoint.snapshot_sha256,
    replica: checkpoint.replica,
    generation: {
      ...rec.replay_generation,
      chunks: chunks.map(({ sha256, bytes }) => ({ sha256, bytes })),
    },
  };
}

function checkpointPayload(
  rec: ReplicaRecord | null | undefined,
  chunks: GenerationRow[],
  lib: string,
  bridge: Partial<RestoreBridge>,
): VerifiedReplicaCheckpoint | undefined {
  const stored = rec?.verified_checkpoint;
  const previous = previousGeneration(rec, chunks, lib);
  if (!stored) return undefined;
  if (previous) {
    if (!bridge.restoreReplayGeneration) {
      throw new StoreError("checkpoint_required", "A compatible generation verifier is required.");
    }
    let restored: VerifiedReplicaCheckpoint;
    try {
      restored = bridge.restoreReplayGeneration(previous);
    } catch {
      throw new StoreError("checkpoint_mismatch", "The published replay generation failed verification.");
    }
    if ((stored.snapshot !== undefined && stored.snapshot !== restored.snapshot) ||
        (stored.history !== undefined && stored.history !== restored.history) ||
        (stored.snapshot === undefined) !== (stored.history === undefined)) {
      throw new StoreError("checkpoint_mismatch", "Legacy checkpoint differs from its verified generation.");
    }
    return restored;
  }
  if (typeof stored.snapshot !== "string" || typeof stored.history !== "string") {
    throw new StoreError("checkpoint_mismatch", "Verified checkpoint payload is missing.");
  }
  return { ...stored, snapshot: stored.snapshot, history: stored.history };
}

export class ReplicaStore {
  private closed = false;

  private constructor(private readonly db: IDBDatabase) {}

  static async open(factory: IDBFactory = indexedDB): Promise<ReplicaStore> {
    return ReplicaStore.openDatabase(factory);
  }

  static async openVersioned(factory: IDBFactory = indexedDB): Promise<ReplicaStore> {
    return ReplicaStore.openDatabase(factory, VERSIONED_DB_VERSION);
  }

  private static async openDatabase(factory: IDBFactory, version?: number): Promise<ReplicaStore> {
    let last: unknown;
    for (let i = 0; i < OPEN_RETRIES; i++) {
      try {
        const open = version === undefined ? factory.open(DB_NAME) : factory.open(DB_NAME, version);
        open.onupgradeneeded = () => {
          const db = open.result;
          if (!db.objectStoreNames.contains("replica")) db.createObjectStore("replica", { keyPath: "library_id" });
          if (!db.objectStoreNames.contains("outbox")) db.createObjectStore("outbox", { keyPath: ["library_id", "client_seq"] });
          if (!db.objectStoreNames.contains("accepted")) db.createObjectStore("accepted", { keyPath: ["library_id", "client_seq"] });
          if (db.version >= VERSIONED_DB_VERSION && !db.objectStoreNames.contains(GENERATION_STORE)) {
            db.createObjectStore(GENERATION_STORE, { keyPath: ["library_id", "sha256"] });
          }
        };
        const db = await new Promise<IDBDatabase>((resolve, reject) => {
          let blocked = false;
          open.onblocked = () => {
            blocked = true;
            reject(new StoreError("upgrade_blocked", "Close older Ignite tabs before upgrading replica storage."));
          };
          open.onerror = () => reject(open.error);
          open.onsuccess = () => {
            if (blocked) open.result.close();
            else resolve(open.result);
          };
        });
        if (db.version > VERSIONED_DB_VERSION) {
          db.close();
          throw new StoreError("unsupported_storage_version", "Replica storage requires a newer Ignite version.");
        }
        const store = new ReplicaStore(db);
        db.onversionchange = () => store.close();
        return store;
      } catch (e) {
        last = e;
        if (!isRetryableOpen(e) || i === OPEN_RETRIES - 1) throw e;
        await delay(40 * (i + 1));
      }
    }
    throw last instanceof Error ? last : new StoreError("save_failed", String(last));
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.db.close();
  }

  async replica(lib: string): Promise<ReplicaRecord | null> {
    const tx = this.db.transaction("replica", "readonly");
    return ((await req(tx.objectStore("replica").get(lib))) as ReplicaRecord | undefined) ?? null;
  }

  /** The persistent ReplicaId for `lib`; `mint` runs only if none exists yet (never regenerated). */
  async ensureReplica(lib: string, mint: () => string): Promise<ReplicaRecord> {
    const existing = await this.replica(lib);
    if (existing) return existing;
    const candidate = mint();
    const tx = this.db.transaction("replica", "readwrite");
    const s = tx.objectStore("replica");
    let out: ReplicaRecord | null = null;
    const g = s.get(lib);
    g.onsuccess = () => {
      const cur = g.result as ReplicaRecord | undefined;
      if (cur) {
        out = cur; // another tab won the race; keep its identity
        return;
      }
      out = { library_id: lib, replica_id: candidate, last_client_seq: ZERO, acked_client_seq: ZERO, conflict: null };
      s.put(out);
    };
    await done(tx);
    return out!;
  }

  /**
   * Atomically allocate the next client_seq, encode, and durably queue one operation.
   * Throws `StoreError` (nothing consumed) on conflict, exhaustion or encoder refusal.
   */
  async commitOp(lib: string, draft: OpDraft, encode: Encoder): Promise<PendingOp> {
    const tx = this.db.transaction(["replica", "outbox"], "readwrite");
    const rs = tx.objectStore("replica");
    const os = tx.objectStore("outbox");
    let failure: unknown = null;
    let op: PendingOp | null = null;
    const g = rs.get(lib);
    g.onsuccess = () => {
      try {
        const rec = g.result as ReplicaRecord | undefined;
        if (!rec) throw new StoreError("no_replica", "No browser replica for this library.");
        requireMode(rec, 1);
        if (rec.conflict) throw new StoreError("conflict", "Sync conflict: writing is paused.");
        const next = nextSeq(fromSeq20(rec.last_client_seq));
        if (next === null) throw new StoreError(REPLICA_SEQUENCE_EXHAUSTED, "This browser replica has exhausted its sequence space.");
        const seq = toSeq20(next);
        const envelope = encode(rec.replica_id, seq, draft);
        op = { library_id: lib, client_seq: seq, ...draft, envelope };
        os.add(op);
        rs.put({ ...rec, last_client_seq: seq });
      } catch (e) {
        failure = e;
        tx.abort();
      }
    };
    try {
      await done(tx);
    } catch (e) {
      if (failure instanceof StoreError || failure instanceof SequenceError) throw failure;
      throw new StoreError("save_failed", failure instanceof Error ? failure.message : e instanceof Error ? e.message : String(e));
    }
    return op!;
  }

  async outbox(lib: string, limit?: number): Promise<PendingOp[]> {
    const tx = this.db.transaction(["replica", "outbox"], "readonly");
    const [rec, rows] = await Promise.all([
      req(tx.objectStore("replica").get(lib)) as Promise<ReplicaRecord | undefined>,
      req(tx.objectStore("outbox").getAll(range(lib), limit)) as Promise<PendingOp[]>,
    ]);
    requireMode(rec, 1);
    return rows;
  }

  async accepted(lib: string): Promise<AcceptedOp[]> {
    const tx = this.db.transaction(["replica", "accepted"], "readonly");
    const [rec, rows] = await Promise.all([
      req(tx.objectStore("replica").get(lib)) as Promise<ReplicaRecord | undefined>,
      req(tx.objectStore("accepted").getAll(range(lib))) as Promise<AcceptedOp[]>,
    ]);
    requireMode(rec, 1);
    return rows;
  }

  async versionedRows(lib: string): Promise<VersionedReplicaRows> {
    const tx = this.db.transaction(["replica", "outbox", "accepted"], "readonly");
    const [replica, outbox, accepted] = await Promise.all([
      req(tx.objectStore("replica").get(lib)) as Promise<ReplicaRecord | undefined>,
      req(tx.objectStore("outbox").getAll(range(lib))) as Promise<VersionedOutboxRow[]>,
      req(tx.objectStore("accepted").getAll(range(lib))) as Promise<VersionedAcceptedRow[]>,
    ]);
    return { replica: replica ?? null, outbox, accepted };
  }

  async readReplayGeneration(lib: string): Promise<PreviousReplayGeneration | undefined> {
    if (this.db.version !== VERSIONED_DB_VERSION) {
      throw new StoreError("upgrade_required", "Open versioned replica storage explicitly.");
    }
    const tx = this.db.transaction(["replica", GENERATION_STORE], "readonly");
    const [rec, chunks] = await Promise.all([
      req(tx.objectStore("replica").get(lib)) as Promise<ReplicaRecord | undefined>,
      req(tx.objectStore(GENERATION_STORE).getAll(generationRange(lib))) as Promise<GenerationRow[]>,
    ]);
    return previousGeneration(rec, chunks, lib);
  }

  async readVerifiedView(lib: string, bridge: RestoreBridge): Promise<VersionedReplicaRows & {
    checkpoint: VerifiedReplicaCheckpoint | undefined;
  }> {
    if (this.db.version !== VERSIONED_DB_VERSION) {
      throw new StoreError("upgrade_required", "Open versioned replica storage explicitly.");
    }
    const tx = this.db.transaction(["replica", "outbox", "accepted", GENERATION_STORE], "readonly");
    const [rec, outbox, accepted, chunks] = await Promise.all([
      req(tx.objectStore("replica").get(lib)) as Promise<ReplicaRecord | undefined>,
      req(tx.objectStore("outbox").getAll(range(lib))) as Promise<VersionedOutboxRow[]>,
      req(tx.objectStore("accepted").getAll(range(lib))) as Promise<VersionedAcceptedRow[]>,
      req(tx.objectStore(GENERATION_STORE).getAll(generationRange(lib))) as Promise<GenerationRow[]>,
    ]);
    return {
      replica: rec ?? null, outbox, accepted,
      checkpoint: checkpointPayload(rec, chunks, lib, bridge),
    };
  }

  private async editVersionedRows<T>(
    lib: string,
    edit: (rec: ReplicaRecord, out: VersionedOutboxRow[], acc: VersionedAcceptedRow[], tx: IDBTransaction, chunks: GenerationRow[]) => T,
    readChunks = false,
  ): Promise<T> {
    if (this.db.version !== VERSIONED_DB_VERSION) {
      throw new StoreError("upgrade_required", "Open versioned replica storage explicitly.");
    }
    const tx = this.db.transaction(["replica", "outbox", "accepted", GENERATION_STORE], "readwrite");
    let failure: unknown;
    let result: T;
    const replica = tx.objectStore("replica").get(lib);
    const outbox = tx.objectStore("outbox").getAll(range(lib));
    const accepted = tx.objectStore("accepted").getAll(range(lib));
    const chunks = readChunks ? tx.objectStore(GENERATION_STORE).getAll(generationRange(lib)) : undefined;
    let remaining = chunks ? 4 : 3;
    const ready = () => {
      if (--remaining !== 0) return;
      try {
        const rec = replica.result as ReplicaRecord | undefined;
        if (!rec) throw new StoreError("no_replica", "No browser replica for this library.");
        result = edit(rec, outbox.result as VersionedOutboxRow[], accepted.result as VersionedAcceptedRow[], tx, (chunks?.result as GenerationRow[] | undefined) ?? []);
      } catch (e) {
        failure = e;
        tx.abort();
      }
    };
    replica.onsuccess = ready;
    outbox.onsuccess = ready;
    accepted.onsuccess = ready;
    if (chunks) chunks.onsuccess = ready;
    try {
      await done(tx);
    } catch (e) {
      throw failure ?? e;
    }
    return result!;
  }

  async publishVerifiedCheckpoint(
    lib: string,
    head: NegotiatedLibraryHead,
    checkpoint: VerifiedReplicaCheckpoint,
    requestActivation: boolean,
    generation?: ReplayGeneration,
    bridge?: RestoreBridge,
  ): Promise<void> {
    await this.editVersionedRows(lib, (rec, out, acc, tx) => {
      if (rec.conflict) throw new StoreError("conflict", "Sync conflict: writing is paused.");
      const refuse = (message: string): never => {
        throw new StoreError("checkpoint_mismatch", message);
      };
      const through = fromSeq20(checkpoint.confirmed_through);
      if (
        head.protocol_version !== 2 || head.library_id !== lib || checkpoint.library_id !== lib ||
        head.genesis_sha256 !== checkpoint.genesis_sha256 ||
        head.snapshot_sha256 !== checkpoint.snapshot_sha256 ||
        head.snapshot_version !== checkpoint.snapshot_version ||
        head.nested_folders_active !== (checkpoint.snapshot_version === 2) ||
        head.head_server_seq !== through || checkpoint.replica?.replica_id !== rec.replica_id ||
        (rec.versioned_through !== undefined && through < fromSeq20(rec.versioned_through)) ||
        (rec.versioned_snapshot_version === 2 && checkpoint.snapshot_version !== 2)
      ) refuse("Verified checkpoint does not match the replica or negotiated head.");
      if (rec.wire_version === undefined) {
        if ((!requestActivation && !head.nested_folders_active) || !head.accept_nested_folders) {
          throw new StoreError("activation_required", "Versioned migration requires explicit activation and the server gate.");
        }
        if (out.length || rec.last_client_seq !== rec.acked_client_seq ||
            acc.some((row) => fromSeq20(row.server_seq) > through)) {
          throw new StoreError("outbox_not_drained", "Drain and confirm the V1 outbox before switching protocols.");
        }
      } else {
        requireMode(rec, 2);
      }
      const previous = rec.verified_checkpoint;
      if (previous && !rec.replay_generation &&
          (typeof previous.snapshot !== "string" || typeof previous.history !== "string")) {
        refuse("Previous checkpoint has no generation or legacy payload.");
      }
      if (previous && (
        previous.genesis_sha256 !== checkpoint.genesis_sha256 ||
        through < fromSeq20(previous.confirmed_through) ||
        (through === fromSeq20(previous.confirmed_through) && (
          (previous.snapshot !== undefined && previous.snapshot !== checkpoint.snapshot) ||
          (previous.history !== undefined && previous.history !== checkpoint.history) ||
          previous.snapshot_sha256 !== checkpoint.snapshot_sha256 ||
          previous.snapshot_version !== checkpoint.snapshot_version ||
          (rec.replay_generation !== undefined &&
            rec.replay_generation.manifest_sha256 !== generation?.manifest_sha256)
        ))
      )) refuse("Verified checkpoint regressed or changed at the same cursor.");
      if (rec.replay_generation && !generation) refuse("A verified generation cannot be downgraded.");
      const proof = checkpoint.replica!;
      const receipts = new Map<string, VerifiedReceipt>();
      let client = 0n;
      let server = 0n;
      for (const receipt of proof.operations) {
        const seq = fromSeq20(receipt.client_seq);
        const at = fromSeq20(receipt.server_seq);
        if (nextSeq(client) !== seq || at <= server || at > through) {
          refuse("Invalid verified receipt ordering.");
        }
        const key = toSeq20(seq);
        requireEnvelopeIdentity({ ...receipt, library_id: lib, client_seq: key }, rec.replica_id, true);
        receipts.set(key, receipt);
        client = seq;
        server = at;
      }
      for (const old of previous?.replica?.operations ?? []) {
        const found = receipts.get(toSeq20(fromSeq20(old.client_seq)));
        if (!found || found.operation_id !== old.operation_id ||
            found.envelope !== old.envelope || fromSeq20(found.server_seq) !== fromSeq20(old.server_seq)) {
          refuse("Previously verified ledger receipt changed.");
        }
      }
      const last = fromSeq20(rec.last_client_seq);
      const acked = fromSeq20(rec.acked_client_seq);
      if (client > last || acked > last) refuse("Server receipt exceeds local sequence authority.");
      let acceptedServer = server;
      let acceptedClient = client;
      for (const row of acc) {
        if (row.library_id !== lib) refuse("Wrong accepted library.");
        const seq = fromSeq20(row.client_seq);
        const at = fromSeq20(row.server_seq);
        requireEnvelopeIdentity(row, rec.replica_id, true);
        if (seq > acked) refuse("Accepted row exceeds acknowledged sequence.");
        if (at <= through || seq <= client) {
          const receipt = receipts.get(row.client_seq);
          if (!receipt || receipt.envelope !== row.envelope || receipt.operation_id !== row.operation_id ||
              fromSeq20(receipt.server_seq) !== at) refuse("Accepted row has no exact verified receipt.");
          tx.objectStore("accepted").delete([lib, row.client_seq]);
        } else {
          if (nextSeq(acceptedClient) !== seq || at <= acceptedServer) refuse("Accepted suffix has a gap or wrong order.");
          acceptedClient = seq;
          acceptedServer = at;
        }
      }
      if (acked > client && acceptedClient !== acked) refuse("Acknowledged sequence lacks durable provenance.");
      if (previous) {
        const oldClient = BigInt(previous.replica?.operations.length ?? 0);
        const acceptedKeys = new Set(acc.map((row) => row.client_seq));
        const newlyConfirmed = client < acked ? client : acked;
        for (let seq = oldClient + 1n; seq <= newlyConfirmed; seq++) {
          if (!acceptedKeys.has(toSeq20(seq))) refuse("Newly confirmed ACK is missing its durable row.");
        }
      }
      let cursor = acked;
      for (const row of out) {
        if (row.library_id !== lib || nextSeq(cursor) !== fromSeq20(row.client_seq)) {
          refuse("Durable outbox sequence gap.");
        }
        requireEnvelopeIdentity(row, rec.replica_id);
        cursor = fromSeq20(row.client_seq);
        if (cursor <= client) {
          const receipt = receipts.get(row.client_seq);
          if (!receipt || receipt.envelope !== row.envelope || receipt.operation_id !== row.operation_id) {
            refuse("Lost ACK does not match the original durable operation.");
          }
          tx.objectStore("outbox").delete([lib, row.client_seq]);
        }
      }
      if (cursor !== last) refuse("Durable sequence does not match the outbox.");
      const nextAcked = client > acked ? client : acked;
      const chunks = tx.objectStore(GENERATION_STORE);
      chunks.delete(generationRange(lib));
      let pointer: ReplicaRecord["replay_generation"] = undefined;
      if (generation) {
        if (!/^[0-9a-f]{64}$/.test(generation.manifest_sha256) ||
            typeof generation.manifest !== "string" || !generation.manifest.length ||
            !Array.isArray(generation.chunks) || !generation.chunks.length) {
          refuse("Invalid replay generation.");
        }
        const seen = new Set<string>();
        for (const chunk of generation.chunks) {
          if (!/^[0-9a-f]{64}$/.test(chunk.sha256) || typeof chunk.bytes !== "string" ||
              !chunk.bytes.length || seen.has(chunk.sha256)) {
            refuse("Invalid or duplicate replay generation chunk.");
          }
          seen.add(chunk.sha256);
          chunks.add({ library_id: lib, sha256: chunk.sha256, bytes: chunk.bytes });
        }
        if (!bridge) refuse("A compatible generation verifier is required.");
        const { snapshot, history, ...metadata } = checkpoint;
        let restored: VerifiedReplicaCheckpoint;
        try {
          restored = bridge!.restoreReplayGeneration({ ...metadata, generation });
        } catch {
          throw new StoreError("checkpoint_mismatch", "The proposed replay generation failed verification.");
        }
        if (restored.snapshot !== snapshot || restored.history !== history) {
          refuse("Generation does not match the verified checkpoint payload.");
        }
        pointer = { manifest_sha256: generation.manifest_sha256, manifest: generation.manifest };
      }
      const { snapshot, history, ...metadata } = checkpoint;
      const stored: StoredCheckpoint = pointer ? metadata : { ...metadata, snapshot, history };
      tx.objectStore("replica").put({
        ...rec, wire_version: 2, acked_client_seq: toSeq20(nextAcked),
        versioned_through: toSeq20(through), versioned_snapshot_version: checkpoint.snapshot_version,
        verified_checkpoint: stored,
        replay_generation: pointer,
      });
    });
  }

  async commitVerifiedVersionedOp(
    lib: string,
    draft: VersionedDraft,
    head: NegotiatedLibraryHead,
    bridge: AuthoringBridge,
  ): Promise<VersionedOutboxRow> {
    return this.commitVersioned(lib, draft, head, undefined, bridge);
  }

  async commitVersionedOp(
    lib: string,
    draft: VersionedDraft,
    context: VersionedCommitContext,
    bridge: AuthoringBridge,
  ): Promise<VersionedOutboxRow> {
    return this.commitVersioned(lib, draft, context.head, context, bridge);
  }

  private async commitVersioned(
    lib: string,
    draft: VersionedDraft,
    head: NegotiatedLibraryHead,
    supplied: VersionedCommitContext | undefined,
    bridge: AuthoringBridge,
  ): Promise<VersionedOutboxRow> {
    return this.editVersionedRows(lib, (rec, out, acc, tx, chunks) => {
      const checkpoint = checkpointPayload(rec, chunks, lib, bridge);
      if (!supplied && !checkpoint) {
        throw new StoreError("checkpoint_required", "Publish a verified checkpoint before writing.");
      }
      const context: VersionedCommitContext = supplied ?? {
        head, snapshot_version: checkpoint!.snapshot_version,
        snapshot: checkpoint!.snapshot, history: checkpoint!.history,
        confirmed_through: checkpoint!.confirmed_through, request_activation: true,
      };
      if (rec.conflict) throw new StoreError("conflict", "Sync conflict: writing is paused.");
      const through = fromSeq20(context.confirmed_through);
      if (
        context.head.library_id !== lib ||
        context.head.head_server_seq !== through ||
        context.snapshot_version !== context.head.snapshot_version ||
        (rec.versioned_through !== undefined && through < fromSeq20(rec.versioned_through)) ||
        (rec.versioned_snapshot_version === 2 && context.snapshot_version !== 2)
      ) {
        throw new StoreError("stale_confirmed_state", "Refresh the verified confirmed state before writing.");
      }
      if (checkpoint && (
        checkpoint.genesis_sha256 !== context.head.genesis_sha256 ||
        checkpoint.snapshot_sha256 !== context.head.snapshot_sha256 ||
        checkpoint.snapshot !== context.snapshot || checkpoint.history !== context.history ||
        fromSeq20(checkpoint.confirmed_through) !== through ||
        checkpoint.snapshot_version !== context.snapshot_version
      )) {
        throw new StoreError("stale_confirmed_state", "Use the durably verified checkpoint before writing.");
      }
      if (rec.wire_version === undefined) {
        if (!context.request_activation && !context.head.nested_folders_active) {
          throw new StoreError("activation_required", "Versioned authoring requires explicit activation.");
        }
        if (out.length !== 0 || rec.last_client_seq !== rec.acked_client_seq ||
            acc.some((row) => fromSeq20(row.server_seq) > through)) {
          throw new StoreError("outbox_not_drained", "Drain and confirm the V1 outbox before switching protocols.");
        }
      } else {
        requireMode(rec, 2);
      }
      let expected = fromSeq20(rec.acked_client_seq);
      for (const row of out) {
        const next = nextSeq(expected);
        if (next === null || fromSeq20(row.client_seq) !== next) {
          throw new StoreError("outbox_gap", "The durable outbox has a sequence gap.");
        }
        requireEnvelopeIdentity(row, rec.replica_id);
        expected = next;
      }
      if (expected !== fromSeq20(rec.last_client_seq)) {
        throw new StoreError("outbox_gap", "The durable sequence does not match the outbox.");
      }
      const next = nextSeq(expected);
      if (next === null) throw new StoreError(REPLICA_SEQUENCE_EXHAUSTED, "This browser replica has exhausted its sequence space.");
      const seq = toSeq20(next);
      const rows: { client_seq: string; envelope: string; accepted_server_seq?: string }[] = [
        ...acc.map((row) => ({ client_seq: row.client_seq, envelope: row.envelope, accepted_server_seq: row.server_seq })),
        ...out.map((row) => ({ client_seq: row.client_seq, envelope: row.envelope })),
      ];
      rows.sort((a, b) => a.client_seq < b.client_seq ? -1 : a.client_seq > b.client_seq ? 1 : 0);
      const projection: ReplicaProjectionRequest = {
        snapshot_version: context.snapshot_version,
        snapshot: context.snapshot,
        history: context.history,
        confirmed_through: context.confirmed_through,
        replica_id: rec.replica_id,
        rows: rows.map((row) => ({ envelope: row.envelope, accepted_server_seq: row.accepted_server_seq })),
      };
      const prepared = bridge.prepareReplicaOperation({
        projection,
        head: context.head,
        request_activation: true,
        operation_id: draft.operation_id,
        client_seq: seq,
        operation: draft.operation,
      });
      if (prepared.projection.snapshot_version !== 2) {
        throw new StoreError("replica_version_mismatch", "Prepared projection did not retain V2.");
      }
      const row = { library_id: lib, client_seq: seq, operation_id: draft.operation_id, envelope: prepared.envelope };
      requireEnvelopeIdentity(row, rec.replica_id);
      tx.objectStore("outbox").add(row);
      tx.objectStore("replica").put({
        ...rec, last_client_seq: seq, wire_version: 2,
        versioned_through: toSeq20(through), versioned_snapshot_version: context.snapshot_version,
      });
      return row;
    }, true);
  }

  async markVersionedRefusal(lib: string, sent: VersionedOutboxRow, conflict: ConflictInfo): Promise<void> {
    await this.editVersionedRows(lib, (rec, out, _acc, tx) => {
      requireMode(rec, 2);
      const row = out.find((entry) => entry.client_seq === sent.client_seq);
      if (row && row.operation_id === sent.operation_id && row.envelope === sent.envelope && !rec.conflict) {
        tx.objectStore("replica").put({ ...rec, conflict });
      }
    });
  }

  async recordVersionedAcks(lib: string, acks: readonly { client_seq: string; operation_id: string; server_seq: bigint }[]): Promise<void> {
    await this.editVersionedRows(lib, (rec, out, acc, tx) => {
      requireMode(rec, 2);
      let acked = fromSeq20(rec.acked_client_seq);
      const proof = rec.verified_checkpoint?.replica?.operations ?? [];
      const compacted = new Map(proof.map((receipt) => [toSeq20(fromSeq20(receipt.client_seq)), receipt]));
      const confirmed = rec.verified_checkpoint ? fromSeq20(rec.verified_checkpoint.confirmed_through) : 0n;
      let lastServer = acc.reduce((max, row) => {
        const seq = fromSeq20(row.server_seq);
        return seq > max ? seq : max;
      }, confirmed);
      const bySeq = new Map(out.map((row) => [row.client_seq, row]));
      const accepted = new Map(acc.map((row) => [row.client_seq, row]));
      for (const ack of acks) {
        const clientSeq = fromSeq20(ack.client_seq);
        const key = toSeq20(clientSeq);
        const prior = accepted.get(key);
        if (prior) {
          if (prior.operation_id !== ack.operation_id || fromSeq20(prior.server_seq) !== ack.server_seq) {
            throw new StoreError("ack_mismatch", "Conflicting duplicate acknowledgement.");
          }
          continue;
        }
        const receipt = compacted.get(key);
        if (receipt) {
          if (receipt.operation_id !== ack.operation_id || fromSeq20(receipt.server_seq) !== ack.server_seq) {
            throw new StoreError("ack_mismatch", "Conflicting acknowledgement for a verified operation.");
          }
          continue;
        }
        const row = bySeq.get(key);
        if (!row || row.operation_id !== ack.operation_id || nextSeq(acked) !== clientSeq || ack.server_seq <= lastServer) {
          throw new StoreError("ack_mismatch", "Acknowledgement does not match the next durable operation.");
        }
        requireEnvelopeIdentity(row, rec.replica_id);
        const entry = { ...row, server_seq: toSeq20(ack.server_seq) };
        tx.objectStore("accepted").add(entry);
        tx.objectStore("outbox").delete([lib, key]);
        bySeq.delete(key);
        accepted.set(key, entry);
        acked = clientSeq;
        lastServer = ack.server_seq;
      }
      tx.objectStore("replica").put({ ...rec, acked_client_seq: toSeq20(acked) });
    });
  }

  async pendingCount(lib: string): Promise<number> {
    const tx = this.db.transaction("outbox", "readonly");
    return req(tx.objectStore("outbox").count(range(lib)));
  }

  /**
   * Record a server ACK for a batch: each outbox row → accepted with its server_seq, and
   * acked_client_seq advances. Idempotent (another tab may already have recorded it).
   * `acks` pairs each sent row with its result, in client_seq order.
   */
  async recordAcks(lib: string, acks: { client_seq: string; operation_id: string; server_seq: bigint }[]): Promise<void> {
    const tx = this.db.transaction(["replica", "outbox", "accepted"], "readwrite");
    const rs = tx.objectStore("replica");
    const os = tx.objectStore("outbox");
    const as = tx.objectStore("accepted");
    let failure: unknown = null;
    const g = rs.get(lib);
    g.onsuccess = () => {
      const rec = g.result as ReplicaRecord;
      try {
        requireMode(rec, 1);
      } catch (e) {
        failure = e;
        tx.abort();
        return;
      }
      let acked = rec.acked_client_seq;
      let pending = acks.length;
      if (pending === 0) return;
      for (const a of acks) {
        const r = os.get([lib, a.client_seq]);
        r.onsuccess = () => {
          const row = r.result as PendingOp | undefined;
          if (row) {
            if (row.operation_id !== a.operation_id) {
              failure = new StoreError("ack_mismatch", `ACK operation ${a.operation_id} does not match client_seq ${a.client_seq}`);
              tx.abort();
              return;
            }
            as.put({ ...row, server_seq: toSeq20(a.server_seq) });
            os.delete([lib, a.client_seq]);
          }
          if (a.client_seq > acked) acked = a.client_seq;
          if (--pending === 0) rs.put({ ...rec, acked_client_seq: acked });
        };
      }
    };
    try {
      await done(tx);
    } catch (e) {
      throw failure ?? e;
    }
  }

  /** Drop accepted rows the displayed snapshot already contains. */
  async compact(lib: string, throughServerSeq: bigint): Promise<number> {
    const through = toSeq20(throughServerSeq);
    const tx = this.db.transaction(["replica", "accepted"], "readwrite");
    const s = tx.objectStore("accepted");
    let n = 0;
    let failure: unknown;
    const g = tx.objectStore("replica").get(lib);
    g.onsuccess = () => {
      try {
        requireMode(g.result as ReplicaRecord | undefined, 1);
      } catch (e) {
        failure = e;
        tx.abort();
        return;
      }
      const cur = s.openCursor(range(lib));
      cur.onsuccess = () => {
        const c = cur.result;
        if (!c) return;
        if ((c.value as AcceptedOp).server_seq <= through) {
          c.delete();
          n++;
        }
        c.continue();
      };
    };
    try {
      await done(tx);
    } catch (e) {
      throw failure ?? e;
    }
    return n;
  }

  /** Fail closed. The outbox is preserved untouched. */
  async setConflict(lib: string, conflict: ConflictInfo | null, version: 1 | 2 = 1): Promise<void> {
    const tx = this.db.transaction("replica", "readwrite");
    const s = tx.objectStore("replica");
    const g = s.get(lib);
    let failure: unknown;
    g.onsuccess = () => {
      const rec = g.result as ReplicaRecord | undefined;
      try {
        requireMode(rec, version);
        if (rec) s.put({ ...rec, conflict });
      } catch (e) {
        failure = e;
        tx.abort();
      }
    };
    try {
      await done(tx);
    } catch (e) {
      throw failure ?? e;
    }
  }

  /**
   * The durable pending overlay for the displayed snapshot: accepted-but-not-yet-visible rows,
   * then unACKed outbox rows — in client_seq order.
   */
  async overlay(lib: string, throughServerSeq: bigint): Promise<PendingOp[]> {
    const through = toSeq20(throughServerSeq);
    const tx = this.db.transaction(["replica", "accepted", "outbox"], "readonly");
    const [rec, acc, out] = await Promise.all([
      req(tx.objectStore("replica").get(lib)) as Promise<ReplicaRecord | undefined>,
      req(tx.objectStore("accepted").getAll(range(lib))) as Promise<AcceptedOp[]>,
      req(tx.objectStore("outbox").getAll(range(lib))) as Promise<PendingOp[]>,
    ]);
    requireMode(rec, 1);
    return [...acc.filter((a) => a.server_seq > through), ...out].sort((a, b) => (a.client_seq < b.client_seq ? -1 : a.client_seq > b.client_seq ? 1 : 0));
  }
}
