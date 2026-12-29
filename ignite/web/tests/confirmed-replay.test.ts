import { describe, expect, it, vi } from "vitest";
import { fetchVerifiedCheckpoint, MAX_REPLAY_OPERATIONS, type FetchLike } from "../src/api/readOnlyApi";
import type { ConfirmedReplayRequest } from "../src/wasm/bridge";
import { manifest } from "./fixtures";

const id = manifest.library_id;
const hash = manifest.snapshot_sha256;
const root = `/v1/libraries/${id}`;
const token = "f".repeat(64);

function fixture(target = 101, corrupt = false) {
  const paths: string[] = [];
  const genesis = `{"library_id":"${id}","genesis_sha256":"${hash}","snapshot":{"v":1}}`;
  const first = `{"library_id":"${id}","head_server_seq":102,"operations":[${Array.from({length:100}, (_, i) => `{"server_seq":${i+1},"envelope":{"client_seq":9007199254740993}}`).join(",")}],"next_after":100}`;
  const last = `{"library_id":"${id}","head_server_seq":102,"operations":[{"server_seq":101,"envelope":{"v":2}}],"next_after":${corrupt ? 100 : 101}}`;
  const fetchFn: FetchLike = async (path, init) => {
    paths.push(path);
    expect(init.method).toBe("GET");
    expect((init.headers as Record<string,string>).Authorization).toBe(`Bearer ${token}`);
    if (path === `${root}?protocol=2`) return new Response(JSON.stringify({
      library_id: id, genesis_sha256: hash, snapshot_sha256: hash,
      head_server_seq: target, protocol_version: 2, snapshot_version: 2,
      nested_folders_active: true, accept_nested_folders: true,
      accept_replace_stroke_lineages: false,
    }));
    if (path === `${root}/genesis-transfer?protocol=2`) return new Response(null, { status: 404 });
    if (path === `${root}/genesis?protocol=2`) return new Response(genesis);
    if (path === `${root}/operations?protocol=2&after=0&limit=100`) return new Response(first);
    if (path === `${root}/operations?protocol=2&after=100&limit=1`) return new Response(last);
    throw new Error("unexpected path");
  };
  const verifyConfirmedReplay = vi.fn((req: ConfirmedReplayRequest) => ({
    library_id: req.library_id, genesis_sha256: req.genesis_sha256,
    confirmed_through: req.through_server_seq, snapshot_version: req.snapshot_version,
    snapshot_sha256: req.snapshot_sha256, snapshot: "verified", history: "history",
  }));
  return { paths, genesis, first, last, fetchFn, bridge: { verifyConfirmedReplay } };
}

describe("negotiated confirmed catch-up", () => {
  it("pins the head, uses only GET and preserves original tail bytes for Rust", async () => {
    const f = fixture();
    const result = await fetchVerifiedCheckpoint(token, id, f.bridge, f.fetchFn);
    expect(result.checkpoint.confirmed_through).toBe("101");
    expect(f.paths).toHaveLength(5);
    expect(f.bridge.verifyConfirmedReplay).toHaveBeenCalledExactlyOnceWith({
      library_id: id, genesis_sha256: hash, through_server_seq: "101",
      snapshot_version: 2, snapshot_sha256: hash,
      genesis_response: f.genesis, tail_responses: [f.first, f.last],
    });
  });

  it("refuses stalled cursor before invoking the verifier", async () => {
    const f = fixture(101, true);
    await expect(fetchVerifiedCheckpoint(token, id, f.bridge, f.fetchFn)).rejects.toThrow("does not advance");
    expect(f.bridge.verifyConfirmedReplay).not.toHaveBeenCalled();
  });

  it("refuses oversized initial replay before fetching genesis", async () => {
    const f = fixture(Number(MAX_REPLAY_OPERATIONS) + 1);
    await expect(fetchVerifiedCheckpoint(token, id, f.bridge, f.fetchFn)).rejects.toThrow("operation limit");
    expect(f.paths).toHaveLength(1);
  });
});

describe("indexed genesis download", () => {
  const chunkSize = 1024 * 1024;
  const raw = '{"v":1,"title":"' + "a".repeat(chunkSize - 17) + '🖋️"}';
  const bytes = new TextEncoder().encode(raw);

  function indexed(mode: "valid" | "short" | "long" | "wrong" | "oversized" | "unauthorized") {
    const f = fixture(0);
    const paths: string[] = [];
    const fetchFn: FetchLike = async (path, init) => {
      paths.push(path);
      if (path === `${root}/genesis-transfer?protocol=2`) {
        if (mode === "unauthorized") return new Response(null, { status: 401 });
        return new Response(JSON.stringify({
          v: 1, library_id: id, genesis_sha256: mode === "wrong" ? "0".repeat(64) : hash,
          byte_len: mode === "oversized" ? 33 * chunkSize : bytes.length,
        }));
      }
      if (path.startsWith(`${root}/genesis-transfer/`)) {
        expect(init.method).toBe("GET");
        const i = Number(path.split("/").at(-1)!.split("?")[0]);
        const chunk = bytes.slice(i * chunkSize, (i + 1) * chunkSize);
        if (mode === "short") return new Response(chunk.slice(0, -1));
        if (mode === "long") return new Response(new Uint8Array(chunk.length + 1));
        return new Response(chunk);
      }
      return f.fetchFn(path, init);
    };
    return { ...f, fetchFn, paths };
  }

  it("reassembles exact UTF-8 across chunk boundaries for the Rust verifier", async () => {
    const f = indexed("valid");
    await fetchVerifiedCheckpoint(token, id, f.bridge, f.fetchFn);
    expect(f.paths).toEqual([
      `${root}?protocol=2`,
      `${root}/genesis-transfer?protocol=2`,
      `${root}/genesis-transfer/0?protocol=2&sha256=${hash}`,
      `${root}/genesis-transfer/1?protocol=2&sha256=${hash}`,
    ]);
    expect(f.bridge.verifyConfirmedReplay.mock.calls[0]![0].genesis_response)
      .toBe(`{"library_id":"${id}","genesis_sha256":"${hash}","snapshot":${raw}}`);
  });

  it.each(["short", "long", "wrong", "oversized", "unauthorized"] as const)(
    "refuses %s without legacy fallback or verification",
    async (mode) => {
      const f = indexed(mode);
      await expect(fetchVerifiedCheckpoint(token, id, f.bridge, f.fetchFn)).rejects.toThrow();
      expect(f.bridge.verifyConfirmedReplay).not.toHaveBeenCalled();
      expect(f.paths).not.toContain(`${root}/genesis?protocol=2`);
    },
  );
});
