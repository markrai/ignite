# Nested folders: NF.5C qualification matrix

Status: **NOT RUN**. This is the test plan, not evidence of a pass. Keep
production V2 activation and ordinary runtime migration fenced.

## Preconditions

- Use one frozen source commit, matching ARMv7hf binary, WASM and server
  artifacts. Record their SHA-256 hashes and firmware, server and browser
  versions.
- All CI jobs pass for that commit. The existing QA harness evidence must
  distinguish automated, artifact and physical results.
- Follow [physical QA isolation](physical-qa-isolation.md). Use a designated
  disposable Kindle and isolated non-production server. Do not repoint the
  production host, register a second app, install on the production Kindle
  or bypass lifecycle ownership merely because held standalone capture
  exists. The approved physical launch/isolation procedure is a prerequisite.
- Record a verified V1 backup and test restoration into a separate target
  before migration. Keep the source data and backup immutable. Use distinct
  replica identities; never duplicate a live replica journal into two writers.
- Run both flat and nested fixtures. Begin with a drained V1 outbox and a
  matching server head; verify migration, explicit V2 activation and the
  held runtime admission before accepting ordinary V2 operations.

## Automated and cross-client cases

| Case | Pass condition |
| --- | --- |
| Mixed-version enumeration and downgrade | V1 continues on flat libraries. Activated libraries refuse V1 writes and lossy backup/export. V2 discovery preserves both types. |
| Hierarchy | Depth 1–3, cycle and depth-4 refusal, legal move and delete/promotion; notebook membership preserved on both clients. |
| Offline editing | Kindle and browser each queue operations disconnected; original canonical bytes survive restart and reconnect. |
| Concurrent hierarchy edits | Conflicting moves/deletes produce documented reducer outcomes, no cycle or orphan; both clients converge to the same canonical snapshot digest at the same server cursor. |
| Ink and edits | Add, undo, erase, move, text, links and paper changes preserve the exact expected canonical state; unsupported operations visibly refuse. |
| Interrupted upload | Drop response after server acceptance; restart each client; recover matching receipt without duplicate operation, sequence or ink. |
| Interrupted local apply | Interrupt at journal/apply publication boundaries; resume exact target or refuse without overwriting unrelated local data. |
| Gate changes | Disable/re-enable V2, background and replacement gates with a nonempty queue; retained bytes unchanged; resume only under an enabled verified head. |
| Archive restore | Mixed-version archive validates, restores into a new isolated library, and preserves hierarchy, page content and digests after identity rekeying. |
| Rollback | Prior V1 executable refuses migrated storage; recovery uses tested compatible binary/data restoration, not executable-only rollback. |

Retain exact ledger bytes and before/after digests, cursor and ACK counts,
browser outbox and Kindle checkpoint evidence for each case. An expected
semantic refusal is not a lost operation. Unexpected data loss, duplicate
acceptance, inconsistent digests or successful downgrade is a release blocker.

## NF.5C.2 automated evidence additions

The final NF.5C.1 commit `2326212` passed workflow [51824153636](https://github.com/markrai/ignite/actions/runs/51824153636). That qualifies the existing host/CI checks, not physical use. The following new regression scenarios must pass CI before progressing:

- Native host: authenticated loopback server, verified migration, real V2 HTTP fetch/upload, offline page capture, concurrent remote deletion and ink, paused gate, simulated lost successful upload response, reopened journal, exact ledger bytes and snapshot digest comparison. The remote author is a protocol peer, not a running browser.
- Browser host: two independent durable IndexedDB test stores using the actual WASM bridge and verified replay with a simulated HTTP ledger; concurrent move/delete and ink, gate pause, lost response and reopen, equal canonical snapshot/history and exact retained bytes.

Both tests are automated host-level coverage. They do not yet constitute a real browser-to-Kindle end-to-end pass, physical input qualification, archive restoration on the device, or release approval. No production gate is changed.

## Physical Kindle cases

Compare against the current qualified V1 build using equivalent disposable
notebooks, matching orientation, geometry and brush settings. Repeat each
case, including cold launch and warm runs. Save raw diagnostic logs rather
than only averages.

- Create, navigate, rename, search, move and promote nested folders at all
  depths; return from a notebook into the correct scope.
- Exercise rapid consecutive strokes, long strokes, undo, partial erase,
  lasso move, text display, linked-page jumps, page insert/move/delete and
  paper changes. Compare persistence timing and input backlog to V1.
- Leave Home idle across several probe intervals; unchanged heads cause
  no automatic progress dialog or panel refresh. Change data remotely;
  confirm automatic Home sync and reload. Queue enough local operations
  for multiple batches; check that each batch drains, exact bytes survive
  failure, and paused gates do not cause repeated full replay.
- Open a notebook while a head probe is in flight. A read-only probe may
  complete, but no mutating sync pass may run until capture is closed.
  Start explicit or automatic full sync, tap its progress dialog and
  underlying tiles, and verify that no stale tap opens or edits a page.
- Exercise signal/exit during a slow head request and after a submitted
  batch; verify input devices are released, worker completion or recovery
  is evidenced, and singleton is not released while a writer survives.
- Repeat sleep/wake, orientation changes and the previously deferred OR.4
  scenarios with a bound page and while Home synchronization is pending.
  Do not extend support to rotation during a wet stroke.
- Test a realistic large library and near replay limits. Record RSS/peak RSS,
  CPU, Home and page-open/close latency, full replay duration, paper and
  erase/move latency, stroke commit p50/p95/max, rapid-second-down acceptance
  and input stream gaps. Include cold and warm results.

## Proposed performance admission (requires owner review)

Require zero unexpected persistence errors, lost or duplicated strokes,
active input gaps, unjournaled writes, or deadlocks in the test set. Compare
V2 p95 stroke-commit and page-transition times with the measured V1 baseline.
Do not invent a latency pass threshold from host results: agree on tolerable
absolute and relative regression once the physical baseline is captured.
Record both the additional per-stroke journal durability cost and the
uncompacted history/replay costs. A successful small-library smoke test
does not qualify large libraries.

## Release decision

NF.5C remains NOT RUN until the actual evidence is reviewed. A passing CI
run alone does not authorize deployment or migration. Any release decision
must additionally resolve the ordinary production launch and lifecycle
admission, activation consent, backup/restore path, bounded replay and
journal growth, and feature parity/refusal policy. Keep production
activation off until those are explicitly accepted. Do not infer a
PHYSICAL_QA_PASS from this document.

## NF.5S.1 scalability remediation (in progress)

The initial implementation checkpoint removes per-operation full-state copies
from server transactions, reads lightweight consistent head metadata, and
streams operator replay rows. The server still rewrites the canonical current
state once per accepted batch. Final replay hashing uses a borrowed canonical
snapshot representation rather than a full nested notebook clone.

The shared engine can resume from a fully verified in-memory checkpoint with
the exact operation ID set and replica sequence map retained. This is not
durable client resume: no disk or IndexedDB generation is restored by this
API, and no provisional state becomes authoritative. Kindle and Web lifetime
replay limits remain in force until durable generations are qualified.

Legacy initial synchronization and oversized pending envelopes now refuse
explicitly rather than retrying or stalling indefinitely. These refusals
preserve local data but do not provide large-genesis transfer.

B1, B2 and B6 are partial. B3 and B4 remain open. B5 is partial pending bounded
genesis upload/download and restore. No release gate is satisfied by this
checkpoint alone. No production activation or physical qualification is
authorized.

### NF.5S.1B durable replay generation checkpoint

The shared replay engine now emits content-addressed page components,
a separate history component and exact identity-index chunks of at most
1,024 entries. A generation manifest binds the target head, cursor,
snapshot version, canonical digest and every component. Verified and
staging manifests have distinct kinds. Restoring either requires the
digest of the previously published local manifest; content hashes do not
authenticate server history or permit trusting a downloaded manifest.
Staging restoration requires the exact captured target and cannot return
a verified checkpoint until final replay verification succeeds.

The held native client publishes immutable chunks before its existing
checkpoint/capability publication, binding the generation digest in the
capability record. Subsequent authenticated catch-up resumes from that
verified cursor and retains the prior exact own receipts. A missing
optional generation binding falls back to the existing full replay;
a corrupt referenced generation refuses. Superseded cache chunks are
retired only after the new binding has been durably published under the
existing journal lock. No operation or receipt retirement is introduced.

This is a partial implementation. The existing monolithic checkpoint
remains the materialization and offline authoring authority. Native
generation loading still constructs the full live reducer state and
reads the old receipt/checkpoint record. The manifest, page and history
components are limited to 16 MiB each; identity chunks are individually
bounded but the aggregate exact indexes remain in memory. The shared
staging API is tested but not yet used for interrupted device bootstrap.
Web IndexedDB integration, durable staged download, bounded history
storage, full replacement of the old checkpoint, large genesis support
and representative-scale qualification remain outstanding. Existing
cumulative replay ceilings and production admission fences are unchanged.

### NF.5S.1B Web replay generation integration

Versioned browser storage upgrades to schema 3 without rewriting legacy
outbox or accepted rows. The shared replay engine emits canonical generation
chunks; the browser publishes those chunks, the manifest binding, the
verified checkpoint and exact receipt reconciliation in one IndexedDB
transaction. Subsequent refreshes load the published generation and request
only the authenticated suffix. Missing generation metadata on an older
record allows existing full replay; referenced corruption refuses rather
than silently discarding local work. Prior own receipts remain exact.

This is incremental network replay, not a bounded-memory Web implementation:
the WASM call still buffers the generation and fetched suffix, the browser
still retains the monolithic checkpoint for display/authoring, and chunk
rows are replaced atomically rather than incrementally retained. Durable
provisional bootstrap and bounded WASM transfers, memory admission,
large-genesis support and representative-scale qualification are outstanding.
The cumulative operation limit and per-pass byte limit remain unchanged.

### NF.5S.1B native authoritative generation persistence

New native checkpoint records use format 2: the library/replica binding,
cursor, canonical digest, generation manifest hash and exact receipt list.
Snapshot and history strings are no longer duplicated in the authoritative
record. The existing journal lock and apply/capture markers still bind to
the exact published checkpoint bytes. Legacy format 1 remains readable;
a successful verified publication upgrades it without changing canonical
state or retiring receipts. Old executables reject the new record format.

Chunks are durable before the authoritative record is replaced. The
capability record is withdrawn before ACK recovery and republished only
after checkpoint publication. If interrupted between checkpoint and
capability publication, the new record can recover materialization and
resume replay, but offline authoring remains fenced until verified
capabilities are republished. Old chunks are pruned only after the new
binding is durable. Target snapshot hashing no longer allocates an entire
canonical byte buffer.

This does not bound the entire live reducer, receipt list, history chunk,
or materialization/projection allocations. The previous cumulative replay
limits are retained. Browser monolithic persistence, durable provisional
bootstrap, large-genesis transfer and representative-scale qualification
are still outstanding.

### NF.5S.1B Web authoritative generation persistence

Versioned browser storage advances to schema 4. For new generation-backed
publications, the replica record retains checkpoint metadata and exact
own receipts, not duplicate canonical snapshot and history strings.
The WASM restore request verifies the local manifest, referenced chunks,
identity indexes and receipts before reconstructing the projection payload.
Read-only views capture replica, queue and generation rows together;
authoring restores and checks the generation within the same transaction
that allocates the next sequence and queues the exact envelope.

Legacy schema 2/3 records are preserved during upgrade. A legacy duplicate
payload is checked against the generation on restoration and removed at
verified publication. Same-cursor generation changes and downgrades to a
legacy payload are refused. The chunk and checkpoint publication remains
atomic; malformed or corrupt generation publication cannot retire queued
operations. Older versioned clients cannot open the newer schema.

This removes duplicate durable payloads on both clients, but does not
bound transient WASM memory, aggregate receipts or live reducer state.
Browser authoring and display still reconstruct the full snapshot/history,
and publication still replaces all generation chunk rows. Durable
provisional replay, incremental bounded WASM transfer, large-genesis
onboarding and representative-scale qualification remain outstanding.
Existing cumulative replay limits and production activation remain fenced.

### NF.5S.1B native bootstrap staging and scope review

For a held native epoch without a published checkpoint, initial replay
can now persist provisional progress using the existing generation format.
Only one staging generation is retained, in a separate disposable directory;
the journal, verified checkpoint, authoring capabilities and apply records
are not altered by staging. Save progress at coarse intervals (4,096
operations or 16 MiB of replay traffic after the last save), not on each
response. A restart resumes from the saved cursor for the identical
authenticated target and epoch. Changed targets or corrupt provisional
data restart verification from genesis; no authoritative state is discarded.
The remaining cumulative replay byte budget survives restart. Promotion
still requires final canonical verification and exact journal receipts.
After successful publication, provisional components are removed.

This is deliberately restricted to initial native catch-up under the
existing journal lock. Normal suffix catch-up and the pre-migration V1
verification path are unchanged. The original 32 MiB and 50,000 operation
ceilings remain. The browser still needs bounded streaming WASM transfer;
adding a second browser staging implementation before measuring that
boundary would add persistence complexity without solving memory pressure.

Reassess remaining work against the representative fixture rather than
the number of intermediate format changes. Verified state, exact receipts,
resource admission and safe first sync are release requirements. Avoid
additional cache formats, per-operation checkpoints, Merkle redesign,
speculative paged reducers and browser bootstrap persistence unless the
measured workload warrants them. Next prioritize migration reuse of the
existing V1 verified baseline, large-genesis transfer and actual memory
measurements. Device and production activation remain blocked.

### NF.5S.1C migration baseline and endpoint binding

A drained V1 epoch already verified and materialized by the V1 engine can
use its locally confirmed baseline and a matching negotiated flat head
to authorize folder metadata conversion. The migration no longer fetches
genesis and replays the entire remote ledger merely to compare the same
canonical snapshot. The existing drained-journal, confirmed-log, genesis,
local snapshot, capability and maintenance checks remain under the sync
lock. Genesis and snapshot digest checks stream their input. This change
does not manufacture an exact replay index from a compacted V1 checkpoint;
the first V2 catch-up still requires verified replay and retains its
existing resource ceilings.

Paired epochs use the stable server ID rather than an old address; a
restored epoch without a URL can migrate and the final epoch records the
verified endpoint. A public status check precedes credential use, followed
by authenticated status and an identity recheck during migration. This
uses the existing trusted-LAN control protocol, not cryptographic server
authentication. URL-only QA/developer epochs still require the original
URL. Legacy epochs acquiring a new server ID require complete retained
canonical V1 history, contiguous per-replica sequences and matching
remote envelope digests. A compacted history cannot prove that binding
and refuses safely. The original epoch is retained until the final
durable migration write; interrupted migration resumes the recorded
binding. No production activation is introduced.

This is partial NF.5S.1C: the conversion avoids the former remote replay
ceiling, but local live-state memory and first V2 bootstrap remain
unqualified. Existing production-paired unbound epochs with compacted
history need a separately reviewed continuity or re-adoption path.
Representative migration and subsequent synchronization, large genesis
upload/download and B1–B6 performance qualification remain outstanding.

### NF.5S.1D negotiated genesis transfer

The server exposes an additive authenticated capability endpoint and a
manifest publication route. Clients reuse the existing content-addressed
blob PUT path for ordered 1 MiB genesis chunks. The manifest binds library
identity, exact total length and the original canonical genesis SHA-256.
The server verifies each indexed chunk and the complete reconstructed
genesis before invoking the existing atomic V1 bootstrap transaction.
An identical retry is idempotent. The 4 MiB JSON request limit is unchanged;
a transfer has an explicit 256 MiB total-size admission limit. Genesis
metadata and digest-bound indexed download routes expose the original
stored bytes in bounded responses and preserve the V1 nested-library fence.

The native first-upload path selects this negotiated mechanism only when
the local canonical genesis exceeds the legacy request limit. It reads
background references without constructing the entire snapshot again and
streams one transfer chunk at a time, verifying the exact epoch digest
and publication ACK. Older servers refuse explicitly. Interrupted uploads
can resend identical content-addressed chunks without publishing partial
libraries. No new server-side upload-session database or wire-format
change to snapshots/envelopes is needed.

This is partial NF.5S.1D: the server still assembles and parses the
whole genesis within the explicit cap, and stored upload chunks are not
garbage-collected by this change. Bounded download responses are available
but native restore and Web onboarding have not been wired to use them.
Client live-state memory, lifetime operation ceilings, resumed download
and representative-scale qualification remain outstanding. No production
activation or device action is authorized.

### NF.5S.1D indexed genesis download consumers

Kindle V1 library adoption and Web V2 replica bootstrap consume the
negotiated genesis metadata and digest-bound indexed download endpoints.
Each response is bounded to its exact expected size; metadata identity,
length and the existing canonical genesis verification must all match.
Older servers may fall back to the original GET only on a missing or
unsupported route (404/405), not on malformed metadata, authentication
failure, corrupted bytes or a failed chunk request. Browser decoding
preserves exact UTF-8 even when a code point crosses a chunk boundary.
The existing Rust replay verifier remains the authority for the browser.

Held native replay reuses the retained local genesis where available,
checking its exact digest and canonical state using ConfirmedReplay.
An invalid retained genesis is refused rather than silently replaced.
Local genesis bytes still count against the existing replay byte budget.
Normal verified suffix catch-up does not request genesis metadata or data.

The existing adoption size limit (128 MiB raw for indexed downloads),
Web and native replay budgets and lifetime operation ceilings are unchanged.
Both fresh download consumers still assemble the complete genesis in
memory before verification. This change does not establish a qualified
maximum library size or implement persistent download resumption.
Representative-scale measurement and replay ceiling remediation remain
the next release blockers; no production activation is introduced.

### NF.5S.3A native replay admission

Native versioned replay now bounds each operations response to 32 MiB
and at most 50 operations, reducing the requested page size if a response
exceeds the byte limit. There is no cumulative ledger byte budget or
50,000-operation lifetime ceiling for normal versioned synchronization.
The separate exact legacy server-binding admission limit is retained.
The existing 16 MiB/4,096-operation provisional save thresholds apply to
both bootstrap and suffix catch-up; this is not a total sync wall-clock
limit. The authenticated target is captured for each invocation.

The disposable staging record binds the exact epoch and the digest of
the authoritative checkpoint record, if present. A valid stage may be
retargeted to an advancing head of the same library and genesis, without
publishing intermediate state or acknowledging journal operations. A
same-cursor conflict or regressing target is refused for staging reuse.
The original staging target is checked against its manifest before
retargeting. Old initial-bootstrap staging records remain readable; their
saved byte budget is no longer used. The canonical final snapshot digest,
exact sequence and operation identity checks, receipt reconciliation and
atomic publication remain required.

This slice does not change browser admission, genesis size caps, per-page
generation size limits, exact legacy identity-binding admission, or
production activation. The full native reducer and verified materialization
still require representative-scale host and physical Kindle qualification.

### NF.5S.3B streaming Web replay

The versioned browser session now feeds the existing Rust confirmed replay
verifier one bounded tail response at a time. Each invocation pins one
authenticated head. The previous verified generation or bounded genesis
seeds one transient replay; neither an intermediate cursor nor a partial
receipt list is published to IndexedDB. Finish still requires the complete
canonical digest and exact identity and sequence verification. A failed or
aborted stream discards its provisional state. A concurrent stream in the
same WASM instance is refused rather than mixing replay states.

The tail response cap is 8 MiB and 100 operations, with smaller pages
requested on a byte-limit refusal. The old cumulative transfer and lifetime
operation caps no longer govern streaming versioned sessions. A separate
32 MiB logical admission budget covers serialized generation components,
manifest and own receipt data. It is checked at initialization, after each
8 MiB or 1,024 operations of replay, and before final publication. This is
a conservative state-size proxy, not a hard allocator/RSS ceiling. The
existing genesis limit, per-component limit, full-state display and
generation restore paths remain. The nonstreaming compatibility API retains
its previous transfer and operation limits.

No persistent browser staging, new IndexedDB schema, production activation
or dependency change is introduced. A disrupted browser stream must restart
from its previous verified generation or genesis. The representative
231.8 MB snapshot is not admitted by this policy. Browser/WASM peak memory,
latency, the admission threshold and real-device qualification remain open.

### NF.5S.3C server resource admission

New V1 and V2 operations that would produce a page whose canonical JSON
exceeds the replay generation's 16 MiB component limit are refused within
the existing atomic submit transaction, before sequence allocation. Page
admission uses the same compact serde JSON serialization as generation
persistence; the per-batch AddStroke size cache avoids reserializing the
entire touched page for each append. Other page changes are measured
exactly, and deletion invalidates affected cached sizes. Duplicate receipts
and historical semantic replay are unchanged. New genesis publication and
restore also check every page. No existing ledger is rewritten; oversized
historical pages are not repaired by this change.

The new-genesis admission limit is 128 MiB, matching native V1 adoption's
raw snapshot ceiling. Transfer metadata still represents up to 256 MiB
for existing libraries; the upload capability advertises the lower new
publication limit. An exact existing transfer can still be verified as
an idempotent retry. Oversized new transfer manifests are refused before
chunk assembly. Existing genesis reads are not restricted further.

The 128 MiB ceiling is not a memory qualification or a guarantee that
every client can restore a library of that size. Native V2 replay's
retained genesis cap and browser state admission remain stricter.
The aggregate history/manifest component limits are also unchanged.
Representative-scale server ingest overhead and physical memory need
qualification. No production activation or storage format change.
