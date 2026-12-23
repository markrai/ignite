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
    expect(f.paths).toHaveLength(4);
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
