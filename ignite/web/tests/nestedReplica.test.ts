import { describe, expect, it } from "vitest";
import { negotiatedLibraries, negotiatedLibraryHead, type FetchLike } from "../src/api/readOnlyApi";
import { createReplicaApi } from "../src/api/replicaApi";
import { manifest } from "./fixtures";

const lib = manifest.library_id;
const op = "01a0c450-6c04-7401-8203-040506070804";
const token = "a".repeat(64);
const head = {
  library_id: lib,
  genesis_sha256: manifest.snapshot_sha256,
  head_server_seq: 1,
  snapshot_sha256: manifest.snapshot_sha256,
  protocol_version: 2,
  snapshot_version: 1,
  nested_folders_active: false,
  accept_nested_folders: false,
  accept_replace_stroke_lineages: false,
};

describe("negotiated replica transport", () => {
  it("requests an authenticated V2 head without changing the V1 API", async () => {
    const fetchFn: FetchLike = async (url, init) => {
      expect(url).toBe(`/v1/libraries/${lib}?protocol=2`);
      expect(init.method).toBe("GET");
      expect((init.headers as Record<string, string>).Authorization).toBe(`Bearer ${token}`);
      return new Response(JSON.stringify(head));
    };
    const result = await negotiatedLibraryHead(token, lib, fetchFn);
    expect(result.snapshot_version).toBe(1);
    expect(result.head_server_seq).toBe(1n);
    expect(result.accept_nested_folders).toBe(false);
  });

  it("refuses inconsistent capabilities and an unnegotiated response", async () => {
    for (const response of [
      { ...head, nested_folders_active: true },
      { ...head, protocol_version: 1 },
      { ...head, accept_nested_folders: "yes" },
    ]) {
      await expect(negotiatedLibraryHead(null, lib, async () => new Response(JSON.stringify(response)))).rejects.toThrow();
    }
  });

  it("submits original V2 bytes, retaining the V1 route by default", async () => {
    const paths: string[] = [];
    const bodies: unknown[] = [];
    const fetchFn: FetchLike = async (url, init) => {
      paths.push(url);
      bodies.push(init.body);
      expect((init.headers as Record<string, string>)["X-Scribe-Request"]).toBe("1");
      return new Response(JSON.stringify({
        library_id: lib, head_server_seq: 1,
        results: [{ operation_id: op, server_seq: 1, outcome: "applied", duplicate: false }],
      }));
    };
    const v2 = '{"v":2,"client_seq":9007199254740993}';
    const v1 = '{"v":1,"client_seq":9007199254740993}';
    await createReplicaApi(null, fetchFn, 2).submit(lib, [{ operation_id: op, envelope: v2 }]);
    await createReplicaApi(null, fetchFn).submit(lib, [{ operation_id: op, envelope: v1 }]);
    expect(paths).toEqual([`/v1/libraries/${lib}/operations?protocol=2`, `/v1/libraries/${lib}/operations`]);
    expect(bodies).toEqual([`{"envelopes":[${v2}]}`, `{"envelopes":[${v1}]}`]);
    await expect(createReplicaApi(null, fetchFn, 2).submit(lib, [{ operation_id: op, envelope: v1 }])).rejects.toThrow();
    expect(paths).toHaveLength(2);
  });
});

describe("negotiated library discovery", () => {
  it("preserves the snapshot version and full-width ledger cursor", async () => {
    const result = await negotiatedLibraries(token, async (path, init) => {
      expect(path).toBe("/v1/libraries?protocol=2");
      expect(init.method).toBe("GET");
      expect((init.headers as Record<string, string>).Authorization).toBe(`Bearer ${token}`);
      return new Response(`{"v":2,"libraries":[{"library_id":"${lib}","head_server_seq":9007199254740993,"snapshot_sha256":"${manifest.snapshot_sha256}","notebook_count":2,"page_count":3,"snapshot_version":2}]}`);
    });
    expect(result[0]?.snapshot_version).toBe(2);
    expect(result[0]?.head_server_seq).toBe(9007199254740993n);
  });

  it("refuses an unnegotiated or unsupported library list", async () => {
    await expect(negotiatedLibraries(null, async () => new Response('{"v":1,"libraries":[]}'))).rejects.toThrow();
    await expect(negotiatedLibraries(null, async () => new Response(JSON.stringify({
      v: 2, libraries: [{ library_id: lib, snapshot_version: 3 }],
    })))).rejects.toThrow();
  });
});
