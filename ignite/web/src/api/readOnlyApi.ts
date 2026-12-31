// S3A read-only API client. THIS MODULE IS THE WHOLE BROWSER ↔ SERVER SURFACE.
//
// It can only issue GET requests to same-origin `/v1/...` paths: libraries, one library's head,
// its current snapshot, and blobs. There is deliberately no way to POST operations or genesis,
// PUT blobs, or DELETE anything — ignite-web S3A cannot modify notebook state. (Tested; the
// Playwright gate also fails on any non-GET `/v1` request.)
//
// The bearer token is sent only in the Authorization header of these same-origin requests. It
// never appears in URLs, errors or logs.

import { parseLossless } from "../model/lossless";
import type { ProtocolBridge, VerifiedReplicaCheckpoint, PreviousReplayGeneration, ReplayGeneration } from "../wasm/bridge";
import type { LibraryHead, LibrarySummary, SnapshotResponse } from "../model/types";
import {
  sha256 as checkSha,
  uuid as checkUuid,
  validateLibraryHead,
  validateLibraryList,
  validateSnapshotResponse,
} from "../model/validate";

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
    this.name = "ApiError";
  }
}

/** 401: the token is missing, wrong or revoked. */
export class UnauthorizedError extends ApiError {
  constructor() {
    super(401, "The server rejected the connection (token missing or invalid).");
    this.name = "UnauthorizedError";
  }
}

export type FetchLike = (input: string, init: RequestInit) => Promise<Response>;

export interface ReadOnlyApi {
  listLibraries(): Promise<LibrarySummary[]>;
  libraryHead(libraryId: string): Promise<LibraryHead>;
  snapshot(libraryId: string): Promise<SnapshotResponse>;
  blob(sha256: string): Promise<Uint8Array>;
}

/** The only request primitive: method is fixed to GET and the path to same-origin `/v1/`. */
async function get(fetchFn: FetchLike, token: string | null, path: string): Promise<Response> {
  if (!path.startsWith("/v1/") || path.includes("..") || path.includes("//")) {
    throw new ApiError(0, "internal: refused non-/v1 path");
  }
  const headers: Record<string, string> = { Accept: "application/json" };
  if (token) headers.Authorization = `Bearer ${token}`;
  let resp: Response;
  try {
    resp = await fetchFn(path, {
      method: "GET",
      headers,
      cache: "no-store",
      credentials: "same-origin",
      redirect: "error",
      referrerPolicy: "no-referrer",
    });
  } catch {
    throw new ApiError(0, "The sync server is unreachable.");
  }
  if (resp.status === 401) throw new UnauthorizedError();
  if (!resp.ok) throw new ApiError(resp.status, `Server error ${resp.status} for ${path.split("?")[0]}`);
  return resp;
}

async function json(resp: Response): Promise<unknown> {
  try {
    // Lossless: u64 sequence fields become bigint (JSON.parse would round them above 2^53).
    return parseLossless(await resp.text());
  } catch {
    throw new ApiError(resp.status, "Malformed JSON from server");
  }
}

export interface NegotiatedLibraryHead extends LibraryHead {
  protocol_version: 2;
  snapshot_version: 1 | 2;
  nested_folders_active: boolean;
  accept_nested_folders: boolean;
  accept_replace_stroke_lineages: boolean;
}

export async function negotiatedLibraryHead(
  token: string | null,
  libraryId: string,
  fetchFn: FetchLike = (i, init) => fetch(i, init),
): Promise<NegotiatedLibraryHead> {
  const id = checkUuid(libraryId, "library id");
  const raw = await json(await get(fetchFn, token, `/v1/libraries/${id}?protocol=2`));
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    throw new ApiError(0, "Malformed negotiated library head");
  }
  const {
    protocol_version, snapshot_version, nested_folders_active,
    accept_nested_folders, accept_replace_stroke_lineages, ...base
  } = raw as Record<string, unknown>;
  if (
    protocol_version !== 2 ||
    (snapshot_version !== 1 && snapshot_version !== 2) ||
    typeof nested_folders_active !== "boolean" ||
    nested_folders_active !== (snapshot_version === 2) ||
    typeof accept_nested_folders !== "boolean" ||
    typeof accept_replace_stroke_lineages !== "boolean"
  ) {
    throw new ApiError(0, "Malformed negotiated library capabilities");
  }
  const head = validateLibraryHead(base);
  if (head.library_id !== id) throw new ApiError(0, "library id mismatch");
  return {
    ...head, protocol_version, snapshot_version, nested_folders_active,
    accept_nested_folders, accept_replace_stroke_lineages,
  };
}

export async function negotiatedLibraries(
  token: string | null,
  fetchFn: FetchLike = (i, init) => fetch(i, init),
): Promise<LibrarySummary[]> {
  const raw = await json(await get(fetchFn, token, "/v1/libraries?protocol=2"));
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) throw new ApiError(0, "Malformed versioned library list");
  const record = raw as Record<string, unknown>;
  if (record.v !== 2 || !Array.isArray(record.libraries)) throw new ApiError(0, "Malformed versioned library list");
  return record.libraries.map((row: unknown) => {
    if (typeof row !== "object" || row === null || Array.isArray(row)) throw new ApiError(0, "Malformed versioned library");
    const { snapshot_version, ...base } = row as Record<string, unknown>;
    if (snapshot_version !== 1 && snapshot_version !== 2) throw new ApiError(0, "Unsupported library snapshot version");
    return { ...validateLibraryList({ v: 1, libraries: [base] })[0]!, snapshot_version };
  });
}

export const MAX_REPLAY_BYTES = 32 * 1024 * 1024;
export const MAX_REPLAY_OPERATIONS = 50_000n;
const MAX_STREAM_TAIL_BYTES = 8 * 1024 * 1024;

async function boundedText(resp: Response, remaining: number): Promise<{ text: string; bytes: number }> {
  const reader = resp.body?.getReader();
  if (!reader) throw new ApiError(0, "Missing replay response body");
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  let bytes = 0;
  let text = "";
  try {
    for (;;) {
      const part = await reader.read();
      if (part.done) break;
      bytes += part.value.byteLength;
      if (bytes > remaining) throw new ApiError(0, "Verified replay exceeds byte limit");
      text += decoder.decode(part.value, { stream: true });
    }
    text += decoder.decode();
    return { text, bytes };
  } catch (error) {
    await reader.cancel().catch(() => undefined);
    throw error instanceof ApiError ? error : new ApiError(0, "Invalid or interrupted replay response");
  } finally {
    reader.releaseLock();
  }
}

const GENESIS_CHUNK_BYTES = 1024 * 1024;
const GENESIS_METADATA_BYTES = 64 * 1024;

async function readGenesisChunk(resp: Response, target: Uint8Array): Promise<void> {
  const reader = resp.body?.getReader();
  if (!reader) throw new ApiError(0, "Missing genesis chunk body");
  let offset = 0;
  try {
    for (;;) {
      const part = await reader.read();
      if (part.done) break;
      if (part.value.byteLength > target.byteLength - offset) {
        throw new ApiError(0, "Genesis chunk exceeds declared length");
      }
      target.set(part.value, offset);
      offset += part.value.byteLength;
    }
    if (offset !== target.byteLength) throw new ApiError(0, "Truncated genesis chunk");
  } catch (error) {
    await reader.cancel().catch(() => undefined);
    throw error instanceof ApiError ? error : new ApiError(0, "Interrupted genesis chunk");
  } finally {
    reader.releaseLock();
  }
}

async function downloadGenesis(
  request: (path: string) => Promise<Response>,
  root: string,
  head: NegotiatedLibraryHead,
  remaining: number,
): Promise<{ text: string; bytes: number } | undefined> {
  const path = `${root}/genesis-transfer`;
  let response: Response;
  try {
    response = await request(`${path}?protocol=2`);
  } catch (error) {
    if (error instanceof ApiError && (error.status === 404 || error.status === 405)) return undefined;
    throw error;
  }
  const metadata = await boundedText(response, Math.min(remaining, GENESIS_METADATA_BYTES));
  let value: Record<string, unknown>;
  try {
    const parsed = parseLossless(metadata.text);
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) throw new Error();
    value = parsed as Record<string, unknown>;
  } catch {
    throw new ApiError(0, "Malformed genesis transfer metadata");
  }
  const length = value.byte_len;
  if (value.v !== 1 || value.library_id !== head.library_id ||
      value.genesis_sha256 !== head.genesis_sha256 ||
      typeof length !== "number" || !Number.isSafeInteger(length) || length <= 0) {
    throw new ApiError(0, "Genesis transfer metadata identity or size mismatch");
  }
  const prefix = `{"library_id":"${head.library_id}","genesis_sha256":"${head.genesis_sha256}","snapshot":`;
  const overhead = prefix.length + 1 + metadata.bytes;
  if (length > remaining - overhead) throw new ApiError(0, "Verified replay exceeds byte limit");
  const bytes = new Uint8Array(length);
  for (let offset = 0; offset < length; offset += GENESIS_CHUNK_BYTES) {
    const index = offset / GENESIS_CHUNK_BYTES;
    const chunk = bytes.subarray(offset, Math.min(offset + GENESIS_CHUNK_BYTES, length));
    await readGenesisChunk(await request(`${path}/${index}?protocol=2&sha256=${head.genesis_sha256}`), chunk);
  }
  let snapshot: string;
  try {
    snapshot = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
  } catch {
    throw new ApiError(0, "Invalid genesis UTF-8");
  }
  return { text: prefix + snapshot + "}", bytes: length + overhead };
}

export async function fetchVerifiedCheckpoint(
  token: string | null,
  libraryId: string,
  bridge: Pick<ProtocolBridge, "verifyConfirmedReplay">,
  fetchFn: FetchLike = (i, init) => fetch(i, init),
  replicaId?: string,
  incremental?: {
    bridge: Pick<ProtocolBridge, "beginReplayStream">;
    previous?: PreviousReplayGeneration;
  },
): Promise<{ head: NegotiatedLibraryHead; checkpoint: VerifiedReplicaCheckpoint; generation?: ReplayGeneration }> {
  const id = checkUuid(libraryId, "library id");
  const head = await negotiatedLibraryHead(token, id, fetchFn);
  const replica = replicaId === undefined ? undefined : checkUuid(replicaId, "replica id");
  const target = head.head_server_seq;
  if (!incremental && target > MAX_REPLAY_OPERATIONS) throw new ApiError(0, "Verified replay exceeds operation limit");
  const root = `/v1/libraries/${id}`;
  let remaining = MAX_REPLAY_BYTES;
  const read = async (path: string): Promise<string> => {
    const body = await boundedText(await get(fetchFn, token, path), remaining);
    remaining -= body.bytes;
    return body.text;
  };
  const previous = incremental?.previous;
  if (previous && (
    previous.library_id !== id ||
    previous.genesis_sha256 !== head.genesis_sha256 ||
    previous.snapshot_version > head.snapshot_version ||
    previous.replica?.replica_id !== replica
  )) throw new ApiError(0, "Replay generation identity mismatch");
  let after = previous ? BigInt(previous.confirmed_through) : 0n;
  if (after < 0n || after > target ||
      (previous && after === target && previous.snapshot_sha256 !== head.snapshot_sha256)) {
    throw new ApiError(0, "Replay generation conflicts with captured head");
  }
  let genesis_response = "";
  if (!previous) {
    const transfer = await downloadGenesis((path) => get(fetchFn, token, path), root, head, remaining);
    if (transfer) {
      genesis_response = transfer.text;
      remaining -= transfer.bytes;
    } else {
      genesis_response = await read(`${root}/genesis?protocol=2`);
    }
  }
  const tail_responses: string[] = [];
  const request = {
    library_id: id,
    genesis_sha256: head.genesis_sha256,
    through_server_seq: target.toString(),
    snapshot_version: head.snapshot_version,
    snapshot_sha256: head.snapshot_sha256,
    genesis_response,
    tail_responses,
    ...(replica === undefined ? {} : { replica_id: replica }),
  };
  const stream = incremental?.bridge.beginReplayStream({ replay: request, ...(previous ? { previous } : {}) });
  if (stream) {
    request.genesis_response = "";
    genesis_response = "";
  }
  let result: { checkpoint: VerifiedReplicaCheckpoint; generation?: ReplayGeneration };
  try {
    let pageSize = 100n;
    while (after < target) {
      let limit = target - after < pageSize ? target - after : pageSize;
      if (stream) {
        let raw: string;
        for (;;) {
          try {
            raw = (await boundedText(await get(fetchFn, token, `${root}/operations?protocol=2&after=${after}&limit=${limit}`), MAX_STREAM_TAIL_BYTES)).text;
            break;
          } catch (error) {
            if (!(error instanceof ApiError) || error.message !== "Verified replay exceeds byte limit" || limit <= 1n) throw error;
            limit /= 2n;
            pageSize = limit;
          }
        }
        const next = BigInt(stream.advance(raw));
        if (next <= after || next > target || next - after > limit) {
          throw new ApiError(0, "Confirmed tail does not advance toward the captured head");
        }
        after = next;
        continue;
      }
      const raw = await read(`${root}/operations?protocol=2&after=${after}&limit=${limit}`);
      let body: Record<string, unknown>;
      try {
        const parsed = parseLossless(raw);
        if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) throw new Error();
        body = parsed as Record<string, unknown>;
      } catch {
        throw new ApiError(0, "Malformed confirmed tail response");
      }
      const next = body.next_after;
      if (
        body.library_id !== id ||
        typeof body.head_server_seq !== "bigint" || body.head_server_seq < target ||
        typeof next !== "bigint" || next <= after || next > target || next - after > limit ||
        !Array.isArray(body.operations) || BigInt(body.operations.length) !== next - after
      ) {
        throw new ApiError(0, "Confirmed tail does not advance toward the captured head");
      }
      tail_responses.push(raw);
      after = next;
    }
    result = stream ? stream.finish() : { checkpoint: bridge.verifyConfirmedReplay(request) };
  } finally {
    stream?.abort();
  }
  const { checkpoint, generation } = result;
  if (
    checkpoint.library_id !== id ||
    checkpoint.genesis_sha256 !== head.genesis_sha256 ||
    checkpoint.confirmed_through !== target.toString() ||
    checkpoint.snapshot_version !== head.snapshot_version ||
    checkpoint.snapshot_sha256 !== head.snapshot_sha256 ||
    (replica !== undefined && checkpoint.replica?.replica_id !== replica)
  ) throw new ApiError(0, "Verified checkpoint identity mismatch");
  return { head, checkpoint, ...(generation ? { generation } : {}) };
}

export function createReadOnlyApi(token: string | null, fetchFn: FetchLike = (i, init) => fetch(i, init)): ReadOnlyApi {
  return {
    async listLibraries() {
      return validateLibraryList(await json(await get(fetchFn, token, "/v1/libraries")));
    },
    async libraryHead(libraryId) {
      const id = checkUuid(libraryId, "library id");
      const head = validateLibraryHead(await json(await get(fetchFn, token, `/v1/libraries/${id}`)));
      if (head.library_id !== id) throw new ApiError(0, "library id mismatch");
      return head;
    },
    async snapshot(libraryId) {
      const id = checkUuid(libraryId, "library id");
      return validateSnapshotResponse(await json(await get(fetchFn, token, `/v1/libraries/${id}/snapshot`)), id);
    },
    async blob(sha) {
      const s = checkSha(sha, "blob");
      const resp = await get(fetchFn, token, `/v1/blobs/${s}`);
      return new Uint8Array(await resp.arrayBuffer());
    },
  };
}
