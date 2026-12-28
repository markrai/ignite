// S3B sync coordinator: the one owner of browser → server replication for a library.
//
//   pointer up → commit(draft)            one IndexedDB transaction (seq + exact bytes)
//   push loop  → POST ≤ MAX_BATCH rows     exact client_seq order, starting at acked + 1
//   ACK        → outbox → accepted         one transaction; bytes kept; acked advances
//   snapshot   → compact accepted          once through_server_seq ≥ server_seq
//
// Push-first: while unACKed rows exist the library session must not refresh its snapshot
// (`canRefresh()`), so the view never regresses behind strokes the server may already have.
// Failures: network/5xx → retry the SAME bytes with jittered backoff (a lost ACK is
// deduplicated by the server by OperationId); 401 → stop and lock, outbox preserved;
// a definitive refusal → fail closed ("SYNC CONFLICT"), outbox preserved, no further sends.
//
// Cross-tab: sequence allocation is atomic in IndexedDB; pushes are serialized with Web Locks
// where available, and tabs nudge each other over a BroadcastChannel. Duplicate sends from two
// tabs are harmless (server dedup; ACK recording is idempotent).

import { MAX_BATCH, RefusedError, ReplicaUnauthorizedError, TransientError, createReplicaApi, type ReplicaApi } from "../api/replicaApi";
import { ApiError, fetchVerifiedCheckpoint, negotiatedLibraryHead, type FetchLike, type NegotiatedLibraryHead } from "../api/readOnlyApi";
import type { ProtocolBridge, ReplicaProjection } from "../wasm/bridge";
import type { SyncStroke, SyncText } from "../model/types";
import { fromSeq20, REPLICA_SEQUENCE_EXHAUSTED, toSeq20 } from "./seq";
import {
  isErase,
  isFolder,
  isSetPageBackground,
  isStructure,
  isTextAdd,
  isTextDelete,
  isTextUpdate,
  isUndo,
  StoreError,
  type ConflictInfo,
  type EraseIntent,
  type Encoder,
  type FolderIntent,
  type OpDraft,
  type PendingOp,
  type ReplicaStore,
  type SetPageBackgroundIntent,
  type StructureIntent,
  type VersionedDraft,
  type VersionedOutboxRow,
} from "./store";

/** Keep each POST body well under the server's 4 MiB JSON limit. */
export const MAX_BATCH_BYTES = 3 * 1024 * 1024;
export const BACKOFF_MIN_MS = 1000;
export const BACKOFF_MAX_MS = 30_000;

export type SyncPhase = "idle" | "saved" | "syncing" | "offline" | "synced" | "conflict" | "locked";

interface OverlayBase {
  client_seq: string;
  operation_id: string;
  notebook_id: string;
  page_id: string;
  /** Set once ACKed: the op leaves the overlay when the displayed snapshot is through this. */
  server_seq: bigint | null;
}

/** One durable pending operation, projected over the displayed snapshot in client_seq order. */
export type OverlayOp =
  | (OverlayBase & { kind: "add"; stroke: SyncStroke })
  | (OverlayBase & { kind: "erase"; erase: EraseIntent })
  | (OverlayBase & { kind: "folder"; folder: FolderIntent })
  | (OverlayBase & { kind: "structure"; structure: StructureIntent })
  | (OverlayBase & { kind: "set_page_background"; set_page_background: SetPageBackgroundIntent })
  | (OverlayBase & { kind: "undo"; root_id: string })
  | (OverlayBase & { kind: "add_text"; text: SyncText })
  | (OverlayBase & { kind: "update_text"; text: SyncText })
  | (OverlayBase & { kind: "delete_text"; text_id: string });

export interface CoordinatorState {
  ready: boolean;
  replicaId: string | null;
  phase: SyncPhase;
  pending: number;
  conflict: ConflictInfo | null;
  overlay: OverlayOp[];
  /** Restrained, user-facing message for the last failed save (nothing was queued). */
  saveError: string | null;
}

export interface CoordinatorDeps {
  store: ReplicaStore;
  api: ReplicaApi;
  libraryId: string;
  mintReplicaId: () => string;
  encoder: Encoder;
  /** Ask the library session to poll now (after an ACK). */
  requestRefresh: () => void;
  onUnauthorized: () => void;
  setTimeout?: (fn: () => void, ms: number) => unknown;
  clearTimeout?: (h: unknown) => void;
  /** Uniform [0, 1) from a CSPRNG (jitter only; never used for identity). */
  random?: () => number;
  channel?: BroadcastLike | null;
  locks?: LocksLike | null;
}

export interface BroadcastLike {
  postMessage(m: unknown): void;
  onmessage: ((e: MessageEvent) => void) | null;
  close(): void;
}

export interface LocksLike {
  request<T>(name: string, cb: () => Promise<T>): Promise<T>;
}

function cryptoRandom(): number {
  const a = new Uint32Array(1);
  crypto.getRandomValues(a);
  return a[0]! / 2 ** 32;
}

export function backoffDelay(attempt: number, random: () => number): number {
  const base = Math.min(BACKOFF_MAX_MS, BACKOFF_MIN_MS * 2 ** Math.min(attempt, 10));
  return Math.round(base / 2 + (random() * base) / 2);
}

export function conflictText(c: ConflictInfo): string {
  return `SYNC CONFLICT — the server refused a pending operation (${c.code}). Your pending operation has been preserved.`;
}

function toOverlay(rows: (PendingOp & { server_seq?: string })[]): OverlayOp[] {
  return rows.map((r) => {
    const base: OverlayBase = {
      client_seq: r.client_seq,
      operation_id: r.operation_id,
      notebook_id: r.notebook_id,
      page_id: r.page_id,
      server_seq: r.server_seq === undefined ? null : fromSeq20(r.server_seq),
    };
    if (isFolder(r)) return { ...base, kind: "folder", folder: r.folder };
    if (isStructure(r)) return { ...base, kind: "structure", structure: r.structure };
    if (isSetPageBackground(r)) return { ...base, kind: "set_page_background", set_page_background: r.set_page_background };
    if (isUndo(r)) return { ...base, kind: "undo", root_id: r.root_id };
    if (isTextAdd(r)) return { ...base, kind: "add_text", text: r.text };
    if (isTextUpdate(r)) return { ...base, kind: "update_text", text: r.text };
    if (isTextDelete(r)) return { ...base, kind: "delete_text", text_id: r.text_id };
    return isErase(r) ? { ...base, kind: "erase", erase: r.erase } : { ...base, kind: "add", stroke: r.stroke };
  });
}

export class SyncCoordinator {
  state: CoordinatorState = { ready: false, replicaId: null, phase: "idle", pending: 0, conflict: null, overlay: [], saveError: null };
  private listeners = new Set<() => void>();
  private pushing: Promise<void> | null = null;
  private again = false;
  private timer: unknown = null;
  private attempt = 0;
  private stopped = false;
  private offline = false;
  private through = 0n;
  private readonly setT: (fn: () => void, ms: number) => unknown;
  private readonly clearT: (h: unknown) => void;
  private readonly random: () => number;

  constructor(private readonly d: CoordinatorDeps) {
    this.setT = d.setTimeout ?? ((fn, ms) => globalThis.setTimeout(fn, ms));
    this.clearT = d.clearTimeout ?? ((h) => globalThis.clearTimeout(h as ReturnType<typeof setTimeout>));
    this.random = d.random ?? cryptoRandom;
    if (d.channel) {
      d.channel.onmessage = () => {
        void this.reload().then(() => this.kick());
      };
    }
  }

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private set(patch: Partial<CoordinatorState>): void {
    this.state = { ...this.state, ...patch };
    for (const l of this.listeners) l();
  }

  /** Push-first gate for the library session. */
  canRefresh(): boolean {
    return this.state.pending === 0 || this.state.conflict !== null;
  }

  /** Load durable state; resume pushing anything left from an earlier visit. */
  async start(): Promise<void> {
    this.stopped = false;
    await this.reload();
    this.set({ ready: true });
    this.kick();
  }

  /**
   * Stop pushing. Does not close the store: the owner must `await idle()` first so an
   * in-flight `outbox` transaction cannot outlive the connection.
   */
  stop(): void {
    this.stopped = true;
    this.again = false;
    if (this.timer !== null) this.clearT(this.timer);
    this.timer = null;
    this.d.channel?.close();
  }

  /** The persistent browser ReplicaId (minted once, on first entry to write mode). */
  async ensureReplica(): Promise<string> {
    const rec = await this.d.store.ensureReplica(this.d.libraryId, this.d.mintReplicaId);
    this.set({ replicaId: rec.replica_id, conflict: rec.conflict });
    return rec.replica_id;
  }

  private async reload(): Promise<void> {
    if (this.stopped) return;
    const lib = this.d.libraryId;
    const [rec, overlay, pending] = await Promise.all([
      this.d.store.replica(lib),
      this.d.store.overlay(lib, 0n),
      this.d.store.pendingCount(lib),
    ]);
    if (this.stopped) return;
    const conflict = rec?.conflict ?? null;
    this.set({
      replicaId: rec?.replica_id ?? null,
      conflict,
      pending,
      overlay: toOverlay(overlay),
      phase: this.phaseFor(pending, conflict),
    });
  }

  private phaseFor(pending: number, conflict: ConflictInfo | null): SyncPhase {
    if (conflict) return "conflict";
    if (this.state.phase === "locked") return "locked";
    if (pending === 0) return this.state.ready || this.state.overlay.length > 0 ? "synced" : "idle";
    if (this.offline) return "offline";
    return this.pushing ? "syncing" : "saved";
  }

  /**
   * Pointer up: durably queue exactly one AddStroke or EraseRegion. Resolves once it is in IndexedDB; the
   * send happens asynchronously. On failure nothing is queued and no sequence is consumed.
   */
  async commit(draft: OpDraft): Promise<PendingOp | null> {
    if (this.state.conflict) {
      this.set({ saveError: "Writing is paused by a sync conflict." });
      return null;
    }
    try {
      await this.ensureReplica();
      const op = await this.d.store.commitOp(this.d.libraryId, draft, this.d.encoder);
      const pending = this.state.pending + 1;
      this.set({
        saveError: null,
        pending,
        overlay: [...this.state.overlay, ...toOverlay([op])],
        phase: this.phaseFor(pending, null),
      });
      this.d.channel?.postMessage("changed");
      this.kick();
      return op;
    } catch (e) {
      const msg =
        e instanceof StoreError && e.code === REPLICA_SEQUENCE_EXHAUSTED
          ? "This browser can’t save more strokes for this library (sequence exhausted)."
          : e instanceof StoreError && e.code === "conflict"
            ? "Writing is paused by a sync conflict."
            : draft.kind === "folder"
            ? "Couldn’t save that folder change on this device. Nothing was changed."
            : draft.kind === "structure"
            ? "Couldn’t save that library change on this device. Nothing was changed."
            : draft.kind === "set_page_background"
            ? "Couldn’t change the paper on this device. Nothing was changed."
            : draft.kind === "undo"
            ? "Couldn’t undo on this device. Nothing was changed."
            : "Couldn’t save that stroke on this device. It was not added.";
      this.set({ saveError: msg });
      return null;
    }
  }

  /** The library session displayed a snapshot through `through`: compact what it contains. */
  async snapshotApplied(through: bigint): Promise<void> {
    if (this.stopped) return;
    if (through <= this.through && this.through !== 0n) return;
    this.through = through;
    await this.d.store.compact(this.d.libraryId, through);
    if (this.stopped) return;
    await this.reload();
  }

  /** Browser came back online / a tab nudged us: try now. */
  online(): void {
    this.attempt = 0;
    this.kick();
  }

  /** Start (or coalesce into) a push pass. */
  kick(): void {
    if (this.stopped || this.state.phase === "locked" || this.state.conflict) return;
    if (this.timer !== null) {
      this.clearT(this.timer);
      this.timer = null;
    }
    if (this.pushing) {
      this.again = true;
      return;
    }
    this.pushing = this.runPush().finally(() => {
      this.pushing = null;
      if (this.again && !this.stopped) {
        this.again = false;
        this.kick();
      }
    });
  }

  /** Test hook: resolves when the current push pass (if any) finishes. */
  async idle(): Promise<void> {
    while (this.pushing) await this.pushing;
  }

  private async runPush(): Promise<void> {
    if (this.stopped) return;
    const name = `scribe-web-sync:${this.d.libraryId}`;
    const body = () => this.pushAll();
    try {
      if (this.d.locks) await this.d.locks.request(name, body);
      else await body();
    } catch (e) {
      // A closed generation must not keep issuing transactions; any error after stop is teardown.
      if (this.stopped) return;
      throw e;
    }
  }

  private async pushAll(): Promise<void> {
    const lib = this.d.libraryId;
    let sentAny = false;
    for (;;) {
      if (this.stopped) return;
      const rec = await this.d.store.replica(lib);
      if (this.stopped) return;
      if (!rec || rec.conflict) {
        await this.reload();
        return;
      }
      const rows = await this.d.store.outbox(lib, MAX_BATCH);
      if (this.stopped) return;
      if (rows.length === 0) break;
      const expected = toSeq20(fromSeq20(rec.acked_client_seq) + 1n);
      if (rows[0]!.client_seq !== expected) {
        await this.failClosed({
          client_seq: rows[0]!.client_seq,
          operation_id: rows[0]!.operation_id,
          status: 0,
          code: "outbox_gap",
          message: `outbox starts at ${rows[0]!.client_seq}, expected ${expected}`,
        });
        return;
      }
      const batch: PendingOp[] = [];
      let bytes = 0;
      for (const r of rows) {
        if (batch.length > 0 && bytes + r.envelope.length > MAX_BATCH_BYTES) break;
        batch.push(r);
        bytes += r.envelope.length;
      }
      this.set({ phase: "syncing" });
      try {
        const ack = await this.d.api.submit(lib, batch);
        await this.d.store.recordAcks(
          lib,
          batch.map((r, i) => ({ client_seq: r.client_seq, operation_id: r.operation_id, server_seq: ack.results[i]!.server_seq })),
        );
        this.attempt = 0;
        this.offline = false;
        sentAny = true;
        await this.reload();
        this.d.channel?.postMessage("changed");
      } catch (e) {
        if (e instanceof TransientError) {
          this.offline = true;
          await this.reload();
          this.set({ phase: "offline" });
          this.retryLater();
          return;
        }
        if (e instanceof ReplicaUnauthorizedError) {
          this.set({ phase: "locked" });
          this.d.onUnauthorized();
          return;
        }
        if (e instanceof RefusedError) {
          const i = e.envelopeIndex !== null && e.envelopeIndex < batch.length ? e.envelopeIndex : 0;
          await this.failClosed({
            client_seq: batch[i]!.client_seq,
            operation_id: batch[i]!.operation_id,
            status: e.status,
            code: e.code,
            message: e.message,
          });
          return;
        }
        // Storage failure while recording an ACK: the rows stay in the outbox; resending the
        // same bytes is safe (server dedup), so treat it as transient.
        this.retryLater();
        return;
      }
    }
    this.set({ phase: this.phaseFor(0, null) });
    if (sentAny) this.d.requestRefresh();
  }

  private retryLater(): void {
    if (this.stopped) return;
    const ms = backoffDelay(this.attempt++, this.random);
    this.timer = this.setT(() => {
      this.timer = null;
      this.kick();
    }, ms);
  }

  private async failClosed(c: ConflictInfo): Promise<void> {
    await this.d.store.setConflict(this.d.libraryId, c);
    await this.reload();
    this.d.channel?.postMessage("changed");
  }

  /** Clear a stored conflict and resubmit the preserved outbox (same envelope bytes). */
  async retryAfterConflict(): Promise<void> {
    await this.d.store.setConflict(this.d.libraryId, null);
    await this.reload();
    this.kick();
  }
}

export function versionedUnauthorized(error: unknown): boolean {
  return error instanceof ReplicaUnauthorizedError;
}

export function versionedConflict(error: unknown): boolean {
  return (error instanceof StoreError && error.code === "conflict") ||
    (error instanceof RefusedError && error.status !== 200);
}

export function versionedTransient(error: unknown): boolean {
  return error instanceof TransientError ||
    (error instanceof ApiError && (error.status >= 500 ||
      (error.status === 0 && /unreachable|interrupted/i.test(error.message))));
}

export function versionedAutoSyncDelay(state: {
  mode: "read" | "ink" | "type";
  busy: boolean;
  fault: boolean;
  transient: boolean;
  pending: number;
  accepted: number;
  gate: boolean;
}): number | null {
  if (state.mode !== "read" || state.busy || (state.fault && !state.transient)) return null;
  if (state.fault || !state.gate) return 15_000;
  return state.pending || state.accepted ? 1_200 : 15_000;
}

export interface VersionedSessionDeps {
  store: ReplicaStore;
  bridge: Pick<ProtocolBridge, "verifyConfirmedReplay" | "verifyReplayGeneration" | "restoreReplayGeneration" | "prepareReplicaOperation" | "projectReplicaPending" | "mintId">;
  libraryId: string;
  token: string | null;
  requestActivation: boolean;
  fetchFn?: FetchLike;
  locks?: LocksLike | null;
}

export interface VersionedSessionState {
  head: NegotiatedLibraryHead;
  projection: ReplicaProjection;
  pending: number;
  accepted: number;
  pendingOperationIds: string[];
}

export class VersionedSyncSession {
  private head: NegotiatedLibraryHead | null = null;
  private closed = false;
  private queue: Promise<unknown> = Promise.resolve();
  private readonly api: ReplicaApi;

  constructor(private readonly d: VersionedSessionDeps) {
    this.api = createReplicaApi(d.token, d.fetchFn, 2);
  }

  private serial<T>(body: () => Promise<T>): Promise<T> {
    if (this.closed) return Promise.reject(new StoreError("session_closed", "Replica session is closed."));
    const run = this.queue.then(body);
    this.queue = run.catch(() => undefined);
    return run;
  }

  async close(): Promise<void> {
    this.closed = true;
    await this.queue;
    this.head = null;
  }

  private async refresh(): Promise<NegotiatedLibraryHead> {
    const { store, libraryId, bridge, token, fetchFn, requestActivation } = this.d;
    const rec = await store.ensureReplica(libraryId, () => bridge.mintId("replica"));
    if (rec.conflict) throw new StoreError("conflict", "Sync conflict: writing is paused.");
    const previous = await store.readReplayGeneration(libraryId);
    const result = await fetchVerifiedCheckpoint(token, libraryId, bridge, fetchFn, rec.replica_id, {
      bridge, ...(previous ? { previous } : {}),
    });
    if (!result.generation) throw new StoreError("checkpoint_mismatch", "Missing verified replay generation.");
    await store.publishVerifiedCheckpoint(libraryId, result.head, result.checkpoint, requestActivation, result.generation, bridge);
    return result.head;
  }

  private async view(head: NegotiatedLibraryHead): Promise<VersionedSessionState> {
    const { store, libraryId, bridge } = this.d;
    const { replica, outbox, accepted, checkpoint } = await store.readVerifiedView(libraryId, bridge);
    if (!replica || replica.wire_version !== 2 || !checkpoint || replica.conflict ||
        checkpoint.genesis_sha256 !== head.genesis_sha256 ||
        checkpoint.snapshot_sha256 !== head.snapshot_sha256 ||
        fromSeq20(checkpoint.confirmed_through) !== head.head_server_seq ||
        checkpoint.snapshot_version !== head.snapshot_version) {
      throw new StoreError("stale_confirmed_state", "Refresh the verified replica session.");
    }
    const projection = bridge.projectReplicaPending({
      snapshot_version: checkpoint.snapshot_version,
      snapshot: checkpoint.snapshot,
      history: checkpoint.history,
      confirmed_through: checkpoint.confirmed_through,
      replica_id: replica.replica_id,
      rows: [
        ...accepted.map((row) => ({ envelope: row.envelope, accepted_server_seq: row.server_seq })),
        ...outbox.map((row) => ({ envelope: row.envelope })),
      ],
    });
    return {
      head, projection, pending: outbox.length, accepted: accepted.length,
      pendingOperationIds: [...accepted, ...outbox].map((row) => row.operation_id),
    };
  }

  synchronize(force = true): Promise<VersionedSessionState> {
    return this.serial(async () => {
      const previous = this.head;
      this.head = null;
      const run = async () => {
        const { store, libraryId } = this.d;
        if (!force && previous) {
          const { replica, outbox, accepted } = await store.versionedRows(libraryId);
          if (replica?.wire_version === 2 && !replica.conflict && !outbox.length && !accepted.length) {
            const probe = await negotiatedLibraryHead(this.d.token, libraryId, this.d.fetchFn);
            if (
              probe.genesis_sha256 === previous.genesis_sha256 &&
              probe.snapshot_sha256 === previous.snapshot_sha256 &&
              probe.head_server_seq === previous.head_server_seq &&
              probe.snapshot_version === previous.snapshot_version
            ) {
              try {
                const state = await this.view(probe);
                this.head = probe;
                return state;
              } catch (e) {
                if (!(e instanceof StoreError && e.code === "stale_confirmed_state")) throw e;
              }
            }
          }
        }
        let head = await this.refresh();
        const { replica, outbox } = await store.versionedRows(libraryId);
        if (!replica || replica.wire_version !== 2 || replica.conflict) {
          throw new StoreError("conflict", "Replica is not ready to synchronize.");
        }
        const batch: VersionedOutboxRow[] = [];
        if (head.accept_nested_folders) {
          let bytes = 16;
          let expected = fromSeq20(replica.acked_client_seq);
          for (const row of outbox.slice(0, MAX_BATCH)) {
            if (fromSeq20(row.client_seq) !== expected + 1n || !row.envelope.startsWith('{"v":2,')) {
              throw new StoreError("outbox_gap", "Invalid versioned outbox sequence or envelope.");
            }
            const size = new TextEncoder().encode(row.envelope).byteLength + 1;
            if (bytes + size > MAX_BATCH_BYTES) {
              if (batch.length === 0) throw new StoreError("batch_too_large", "The queued operation exceeds the upload limit.");
              break;
            }
            batch.push(row);
            bytes += size;
            expected += 1n;
          }
        }
        if (batch.length) {
          try {
            const ack = await this.api.submit(libraryId, batch);
            if (ack.results.some((result) => result.server_seq > ack.head_server_seq)) {
              throw new StoreError("ack_mismatch", "Acknowledgement exceeds server head.");
            }
            await store.recordVersionedAcks(libraryId, batch.map((row, i) => ({
              client_seq: row.client_seq, operation_id: row.operation_id, server_seq: ack.results[i]!.server_seq,
            })));
          } catch (error) {
            if (error instanceof RefusedError && error.status !== 200) {
              const index = error.envelopeIndex;
              const row = batch[index !== null && index >= 0 && index < batch.length ? index : 0]!;
              await store.markVersionedRefusal(libraryId, row, {
                client_seq: row.client_seq, operation_id: row.operation_id,
                status: error.status, code: error.code, message: error.message,
              });
            }
            throw error;
          }
          head = await this.refresh();
        }
        const state = await this.view(head);
        this.head = head;
        return state;
      };
      return this.d.locks ? this.d.locks.request(`scribe-web-sync:${this.d.libraryId}`, run) : run();
    });
  }

  commit(draft: VersionedDraft): Promise<VersionedOutboxRow> {
    return this.serial(async () => {
      const head = this.head;
      if (!head?.accept_nested_folders) throw new StoreError("checkpoint_required", "Refresh an enabled verified session before writing.");
      return this.d.store.commitVerifiedVersionedOp(this.d.libraryId, draft, head, this.d.bridge);
    });
  }

  currentView(): Promise<VersionedSessionState> {
    return this.serial(async () => {
      if (!this.head) throw new StoreError("checkpoint_required", "Refresh the verified session first.");
      return this.view(this.head);
    });
  }

  async retryAfterConflict(): Promise<void> {
    await this.serial(async () => {
      this.head = null;
      await this.d.store.setConflict(this.d.libraryId, null, 2);
    });
  }
}
