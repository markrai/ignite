# Nested notebook folders

Status: NF.2c.2b.1 versioned portable backup contract. The shared hierarchy rules live in `sync-protocol` and are
re-exported by `sync-engine`. The new V2 snapshot type is available for validation and explicit
conversion; existing clients, on-device storage and UI continue to use V1.

## Structure

Home is depth zero. A folder directly under Home is depth one. The maximum folder depth is three;
notebooks do not count towards it. Notebooks can be filed at Home or in any live folder. A folder
may contain notebooks and child folders simultaneously.

Folder identity is independent of title, parent, and display order. The hierarchy is a logical
parent relation, not a filesystem layout. The existing canonical folder order remains the source
of sibling display order; the hierarchy's map ordering is for deterministic validation only.

The shared `MAX_FOLDER_DEPTH` constant and `FolderHierarchy` enforce the rules for import,
creation, subtree moves, and deletion. Reject duplicate IDs, missing parents, self-parenting,
cycles, and over-depth structures without modifying the existing hierarchy. Moving a folder
preserves descendants' IDs and parent links and validates the entire resulting subtree.
Deleting a folder promotes its immediate child folders to the deleted folder's parent (Home
when absent); the same operation must promote its directly filed notebooks. No notebook or
descendant folder is deleted.

## Compatibility and synchronization

Existing folders have no parent and remain top-level. Both the current local folder file and
wire snapshot deny unknown fields. Adding an optional field is therefore not sufficient for
mixed-version interoperability.

Before enabling any nested-folder writes:

- Define a versioned persisted representation and migration preserving existing folder IDs,
  notebook membership, ordinal allocation, canonical order and atomic-write behavior.
- Define the versioned wire representation and folder-create/move operations, and negotiate
  support with every participating replica. Older clients must not receive or write a
  hierarchy they cannot represent; never silently flatten it. Establish an explicit
  unsupported-version/upgrade path before any incompatible state is produced.
- Use one semantic hierarchy validator in the protocol/reducer and replica projection paths.
  Validate a complete candidate state before committing it. Apply concurrent changes in
  canonical server order, including deterministic rejection/no-op rules for deleted
  parents, competing moves, cycles and depth overflow. Preserve tombstones and operation
  identity. A failed move must not modify any membership or ordering.
- Include parent links in snapshot validation, canonical hashing, startup reconciliation,
  materialization, server restore, portable backups and re-keying. Do not invalidate old flat
  histories merely by upgrading the client. Define downgrade behavior before release.

### NF.2a snapshot contract

`SyncSnapshotV2` has `v = 2` and uses `SnapshotFolderV2` with an optional
`parent_folder_id` (absent means Home). Canonical folder and notebook array order is unchanged.
V1 types and `SNAPSHOT_VERSION` remain unchanged; the V2 constant is separate. Both versions
share validation of notebooks, pages, backgrounds, strokes, text and links. V2 also validates
the complete hierarchy before canonical serialization or hashing.

`SyncSnapshotV2::from_v1` validates and converts a flat snapshot without changing identities,
content or membership. `into_v1` permits conversion only when every folder is top-level; it
refuses nested data rather than flattening it. A flat round trip preserves V1 canonical bytes
and hash. A V2 snapshot is a new version and has its own canonical hash. Neither parser
implicitly upgrades or downgrades the other version.

This is a typed contract, not a server rollout. Do not use V2 with the current V1 ledger,
confirmed snapshot, backup manifest or endpoints. V2 publication, history replay, version
negotiation and downgrade barriers must be implemented before any nested state can be
persisted or sent. The old flat behavior remains the only active product behavior.

### NF.2b.1 operation and replay contract

V2 envelopes carry the same identity and client sequence fields as V1, with `v = 2`.
The `legacy` variant carries a V1 operation as a typed payload; `create_nested_folder`
and `move_folder` add an optional parent. A V1 create produces a top-level folder;
a V1 delete interpreted in V2 promotes directly filed notebooks and child folders to the
deleted folder's parent. Other V1 operations keep their existing meaning.

`LibraryStateV2` reuses the existing content reducer and identity history. Its internal
flat content projection is never exported as V1; the hierarchy is retained separately and
included in every exported V2 snapshot. Canonical V2 replay preserves IDs and tombstones.
A move to an already deleted destination, or a move of a deleted source, is a no-op.
Creation under a missing or deleted parent is refused (never silently created at Home).
Reusing a live or retired folder ID is refused. Unknown targets, cycles and over-depth
subtrees are refused without changing the caller's state. Valid competing moves follow
canonical server order; a later move that would introduce a cycle is refused.

V1-to-V2 envelope conversion is for explicit in-memory replay of the flat history, not a
rewrite of stored or submitted envelopes. The bytes and deduplication identity of a previously
accepted envelope must remain immutable. Server sequencing and durable activation are covered by NF.2b.2a below. Negotiated server API access is covered below; projection integration and materialization remain outstanding.

### NF.2b.2a durable ledger integration

The server store now has an internal `submit_v2` entry point, disabled for new submissions
by default. It shares the V1 submission transaction, original-byte deduplication,
per-replica sequence checks, blob requirements, and existing operation-specific gates.
No command-line flag or production configuration enables the gate.

The first accepted V2 envelope upgrades that library's current state and creates a durable
activation marker in the same transaction as the operation and sequence assignment.
Original V1 genesis and operation bytes remain unchanged. Replay applies the V1 prefix
as V1, transitions at the first V2 envelope, and refuses a V1 suffix. The replay verifier
checks the resulting canonical snapshot, history, sequence and snapshot hash.

The database schema marker stays at 2 until activation commits, at which point it becomes
3 so older server binaries refuse to open the ledger. Activation is sticky, even if the
first V2 operation is a semantic no-op or the gate is later disabled. Disabling the gate
refuses new V2 submissions but permits exact retries of accepted V2 envelopes.

The existing V1 library, genesis, tail, snapshot, bootstrap and submit paths refuse
activated libraries; V1 enumeration refuses rather than hiding them. Internal version-aware
read methods retain original genesis and tail bytes and the actual stored snapshot version.
This is intentionally not a customer-accessible migration path: do not activate a production
library before V2 enumeration, negotiation, backup/restore, authoring and materialization
are implemented. V1 outboxes must be drained before migration, and older clients must be
blocked from the activated library. Rewriting old envelopes into V2 for submission would
violate byte-exact deduplication.

### NF.2b.2b negotiated server API

Clients explicitly opt into V2 semantics with `protocol=2` on existing
`/v1/libraries` routes. Missing `protocol` or `protocol=1` retains the V1 response
contract. Invalid or repeated protocol selectors are refused. Using the existing paths
preserves bearer authentication, cookie authentication, CSRF checks and body limits.

- Library enumeration returns `v: 2` and each library's actual `snapshot_version`.
- Library head returns `protocol_version: 2`, the current `snapshot_version`,
  `nested_folders_active` and `accept_nested_folders`, along with existing operation gates.
  The head and snapshot hash are read in a single transaction.
- Genesis returns the original canonical V1 genesis. Snapshot returns the actual stored
  version. The operation tail returns the original V1 prefix and V2 suffix without rewriting.
- V2 operation submissions use the same canonical ledger transaction and validation as
  the internal V2 entry point. Bootstrap still requires V1.
- New V2 submissions remain disabled by default. No production configuration or CLI
  enables activation. Exact accepted V2 retries remain available after disabling the gate.

This is server-side negotiation, not replica readiness. Clients must support both
snapshot versions, preserve original envelope bytes, drain their V1 outbox before
activation, and use V2 thereafter. Client authoring, pending projection, backup/restore
and local materialization are still required before enabling activation.

### NF.2b.2c.1 shared replica contract

The portable sync engine now supplies explicit V1/V2 authoring selection and byte-preserving
pending projection. Authoring must use a negotiated head matching the confirmed snapshot version.
New V2 bytes require protocol 2, the server gate, and a drained V1 outbox; a flat client stays V1
unless activation was explicitly requested. A client already on V2 cannot fall back to V1.
This helper does not enable activation or allocate client sequences; the caller must obtain a fresh
head, establish replica readiness and persist the original encoded envelope atomically.

Projection accepts one replica's ordered canonical outbox rows and the confirmed server sequence.
Acknowledged rows already included in the confirmed state are skipped; accepted but not yet
displayed rows remain in the overlay. Invalid identity, sequence order, acknowledgement order,
noncanonical bytes, mixed outstanding versions or a reducer refusal abort the projection without
changing the confirmed state or outbox. The caller must surface the conflict and retain the bytes.
The first outstanding V2 envelope may project over a drained flat state, but no subsequent V1
operation can be applied to the V2 projection. No existing envelope is rewritten.

This checkpoint is a shared contract, not live client integration. The Kindle and web outboxes,
negotiation, persistence and materialization remain unchanged. No product feature is enabled.

### NF.2b.2c.2a browser protocol boundary

The Rust/WASM bridge exposes version-aware pending projection and prospective envelope
preparation. Both require the confirmed snapshot and identity history; neither guesses
tombstones from visible content. Pending envelope text and decimal sequence strings cross
the bridge unchanged. The prospective authoring request uses the shared authoring gate,
validates its existing projection, and refuses a new operation if the combined projection
fails. An outstanding V2 projection cannot author a V1 suffix. The caller still owns
transactional sequence allocation and persistence; preparation does not mutate IndexedDB.

The browser API can explicitly negotiate a V2 head and submit a homogeneous V2 batch to
the existing operations route with `protocol=2`. V1 remains the default. These are
integration boundaries for the future durable replica coordinator; the production app
does not select them yet. The existing browser coordinator, Kindle journal, backup and
materialization paths continue to use V1. No activation or feature exposure is enabled.

### NF.2b.2c.2b.1 durable browser outbox

Explicit versioned opening upgrades the existing IndexedDB database to schema 2; older
schema-1 clients cannot reopen it. Existing clients opening normally do not initiate this
upgrade, and current code closes its database on a version-change request. The schema
upgrade does not rewrite existing rows or replica IDs. Flat libraries continue using the
existing V1 path even in schema 2.

Versioned commit locks the replica, accepted and outbox stores in one transaction. Before
the first V2 write it requires explicit activation (or a negotiated active V2 head),
a drained V1 outbox and inclusion of accepted V1 rows in the supplied verified checkpoint.
The caller must provide matching fresh negotiated head, snapshot and identity history.
The existing Rust bridge validates pending operations and the prospective operation.
The sequence, sticky per-library V2 marker and original envelope are persisted atomically;
an aborted preparation consumes no sequence. The marker fences legacy authoring, overlay,
acknowledgement, compaction and conflict mutation for that library. V2 acknowledgement
moves exact rows into the accepted store atomically and rejects mismatched duplicates.
Restart inspection reads the three stores together, without re-encoding any envelope.

This is an opt-in storage boundary, not a running V2 coordinator. Verified checkpoint
acquisition, durable checkpoint/compaction coordination, versioned push-loop selection,
and Kindle journal/materialization migration remain outstanding. Versioned accepted rows
are deliberately retained until checkpoint persistence and compaction can be made safe.
The default production app continues to use V1 and does not call the versioned entry
points. Do not enable the server gate.

### NF.2b.2c.2b.2 Kindle versioned journal

The versioned Kindle journal is a separate, explicit entry point over the existing outbox
filename and sync lock. It requires an already migrated epoch marker (sync-state version 3),
an uploaded genesis and a drained baseline sequence. The V1 runtime refuses version 3.
This checkpoint does not write the epoch marker or migrate existing files; initialization
uses create-new and cannot overwrite a V1 journal. Migration must prove the legacy outbox,
accepted bridge and local materialization are consistent before archiving them and publishing
the new epoch. The version-3 state is an immutable baseline for this journal format.

Version-2 journal records retain the exact canonical envelope text, with explicit
operation, prepare, commit, abort and ACK transitions. A durable ACK moves an operation
from pending to accepted by appending one record, rather than rewriting separate files.
Sequence gaps, foreign identities, noncanonical bytes and conflicting ACKs are refused.
A restart replays complete records and truncates only an incomplete final line after
validating the prefix. Unresolved prepares require explicit local reconciliation; no
automatic commit or abort is inferred. Failed writes poison the open handle until reopen.
The journal retains accepted rows until safe checkpoint compaction is implemented.

Shared authoring and pending projection are available for the versioned journal.
The caller supplies a verified confirmed state and fresh negotiated capabilities, and must
verify actual local materialization before resolving a prepare. The existing V1 notebook
runtime remains unchanged. No production caller initializes a V2 journal, and no
activation is enabled. Negotiated live upload, confirmed-log replay, checkpoint migration,
materialization and web push coordination remain to be integrated.

### NF.2c.1 local folder format and explicit offline migration

The versioned local representation keeps the existing `.scribe-folders/folders.json`
location, creation order, monotonic local ordinals, notebook membership and optional
global sync IDs. V2 adds `parent_id`, a logical local folder identity; no notebook or
folder directory moves. Conversion preserves missing sync IDs and their existing
library-derived UUIDv5 identities. Parent links are validated using the shared
`FolderHierarchy` and exported as global parent IDs for V2 snapshots.

A strict version-dispatched reader accepts V1 or V2; the existing V1 reader refuses
V2. Migration is explicit, offline and compare-before-replace: the caller supplies
the expected V1 state and must stop other processes, sync and authoring beforehand.
A retry after a completed identical migration is idempotent. Versioned writes
validate the complete candidate and require the exact expected current state.
The existing atomic folder writer and mutation invalidation path are reused.
A process-local lock serializes both writer entry points; a stale V1 writer
in the current binary refuses to overwrite V2 or malformed data.

This checkpoint provides the local representation, candidate mutation operations,
migration primitive and snapshot folder projection. It does not automatically
migrate a production library, implement the epoch/checkpoint transaction, switch
Home or the sync runtime, or change backup formats. Older binaries must still be
excluded before migration; the new local file is not safe to expose to them.
No production call site invokes migration. Materialization, backup and restore
are next, followed by coordinated runtime integration.

### NF.2c.2a versioned snapshot export and materialization

The local V2 snapshot reader uses the same notebook/page export as V1 and reads
the validated V2 folder metadata, preserving global parent links and memberships.
It never persists background migrations. V1 snapshot export still refuses V2.
The V2 materializer requires an explicitly migrated local folder file, validates
the target hierarchy before touching notebook files, and reuses the existing
notebook, page and content materialization path. The folder projection allocates
local identities in canonical order, then resolves parent links in a second pass;
existing local IDs and implicit UUIDv5 identities survive moves and reordering.
Unknown memberships, duplicate identities and exhausted ordinals are refused.
The folder file is replaced through the compare-before-replace writer.

The version-aware materializer refuses mismatched local/target versions before
any notebook changes. V2 initially requires full reconciliation and read-only
snapshot verification, not a scoped fast path. It can retry interrupted
materialization without reallocating existing folder IDs. No live V2 caller,
automatic migration or backup format change is included. The caller must hold
the existing exclusive materialization/maintenance authority.

### NF.2c.2b.1 versioned portable backup contract

Backup format 2 explicitly records each library's snapshot version alongside its
existing source metadata. Mixed V1 and V2 libraries retain their original canonical
snapshot bytes, hashes and provenance; no flat library is upgraded merely for export.
The entry paths and content-addressed blob model are unchanged. Format 1 remains
strictly V1 and its public builder/verifier APIs and serialized format are unchanged.
The versioned verifier shares bounds, declared-size reads, SHA-256 verification,
blob streaming, duplicate detection and completeness checks with the V1 verifier.
It additionally checks the declared per-library version and uses the V2 semantic
genesis validator for V2 snapshots. Re-keying changes only LibraryId, never parent
links, folder IDs, notebook membership or page content.

The logical format is opt-in and not yet connected to ZIP export/import or server
publication. Old backup readers refuse format 2; the existing production backup
path stays format 1. Coordinated migration and V2 genesis publication still need
explicit transactional integration before activation.

### NF.2c.2b.2a negotiated archive export and inspection

Explicit versioned export negotiates protocol 2 for enumeration and each snapshot,
uses the exact captured bytes and server hash, and emits format 2 ZIPs through
the existing bounded staging and no-overwrite publication pipeline. The ordinary
export API remains format 1. The strict archive reader provides an explicit
format-2 verification/staging entry point using the same ZIP structure checks,
bounded inflation, CRC checks and logical verifier. It does not publish libraries.
The existing restore API still refuses format 2; the server explicitly refuses
V2 genesis today. Atomic mixed-version genesis publication and coordinated migration
are required before wiring this into production restore or the UI.

### NF.2c.2b.2b atomic mixed-version restore publication

An explicit versioned restore entry point verifies the entire format-2 archive,
re-keys every snapshot and installs verified content-addressed blob files through
the existing private staging pipeline. One SQLite transaction publishes all new
libraries at sequence zero, their canonical genesis and current snapshot,
reconstructed identity history, blob index rows and V2 activation markers.
The nested gate must be enabled for V2 publication; it is checked before blob
installation and again inside the transaction. Failure before commit publishes
no libraries or index rows; already installed blob files may remain unindexed,
as in the V1 restore contract. Replay accepts V2 genesis and continues to refuse
V1 envelopes after activation. V1 bootstrap and public HTTP restore remain
unchanged. The new entry point is not called by the production UI.

Coordinated local metadata/epoch migration and verified client checkpoint and
transport integration remain outstanding.

### NF.2c.2b.2c coordinated drained Kindle epoch migration

The explicitly offline migration primitive takes the existing sync lock and a
caller-verified, authenticated flat server head (same endpoint, server identity,
library, genesis hash, cursor and snapshot hash, with nested authoring enabled).
It refuses unuploaded genesis, outstanding or uncompactable journals, inbox,
accepted bridge, apply/adoption/recovery transactions, torn confirmed log,
identity changes and local/confirmed divergence. The existing V1 confirmed
checkpoint and original genesis are retained intact. No operation bytes are
rewritten. The empty V1 outbox becomes the initial empty versioned journal.

A durable library-local intent blocks ordinary mutation admission and V1
sync startup before folder metadata changes. Once current ordinary writes drain,
the migration rechecks the baseline, converts the folder file losslessly and
publishes epoch 3 last. An interruption can resume only with the original
verified head and exact expected epoch/folder state. The authoring hold remains
on disk after completion until the V2 runtime is wired and can safely release it.
This is a roll-forward primitive, not a downgrade path. Exclude older binaries
and other local processes before invoking it; current code does not call it
automatically. The next runtime phase must authenticate the head, revalidate
server progress, and establish versioned confirmed checkpoints before enabling
authoring. This checkpoint handles a drained flat baseline only; migration of
a replica already behind an active nested server and browser integration remain
outstanding.

### NF.2b.2c.2b.3a verified confirmed replay and browser catch-up

A shared disposable replay candidate starts at exact canonical V1 or V2 genesis
bytes, checks the captured head's genesis hash, and consumes original ledger
envelopes in contiguous server order. It validates replica sequence continuity,
global operation uniqueness within the library, identity, canonical bytes and
semantic application. V1-to-V2 activation is sticky; V1 after activation is
refused. Only an exact target cursor, snapshot version and canonical snapshot
hash can produce a verified checkpoint. History is reconstructed by the reducer,
not inferred from the visible snapshot.

The browser's explicit negotiated catch-up API captures a head and obtains
genesis and bounded tail pages using the existing authenticated GET boundary.
Original response text is passed to Rust/WASM; raw JSON values preserve the
server's canonical bytes, including full-width sequence numbers. A moving server
may be ahead of the captured head, but cannot alter the fixed replay target.
The initial browser full-replay API refuses above 32 MiB or 50,000 operations
rather than attempting an unbounded allocation. Incremental persisted checkpoint
catch-up, ACK provenance, outbox coordination and Kindle runtime integration
remain pending. No production session uses this API yet.

### NF.2b.2c.2b.3b.1 durable browser checkpoint and ACK provenance

The replay bridge can return exact ledger receipts for a requested replica,
including original envelope bytes, client sequence and server sequence. An
explicit browser transaction binds the checkpoint to the negotiated head and
durable replica identity, verifies receipt continuity and the previous
checkpoint's receipt prefix, and removes only byte-identical confirmed
outbox/accepted rows. Lost ACKs can advance the acknowledged sequence only
when their exact durable envelope appears in the verified ledger. Retained
receipts permit late duplicate ACKs without reauthoring or changing sequences.
The flat-to-versioned switch still requires a drained V1 replica. The
checkpoint and sequence/row changes commit atomically across existing stores.
Authoring through the strict verified entry point uses the persisted snapshot
and history and rechecks the checkpoint under the write transaction.

Full-replay receipt storage is bounded by the existing browser replay limits;
incremental replay and compact receipt retention remain future work. The
previous experimental authoring primitive is retained for compatibility with
its isolated tests; the production integration must use the strict entry
point. No existing production session is switched to V2 in this checkpoint.

### NF.2b.2c.2b.3b.2 negotiated browser session

The explicit versioned session serializes authoring and bounded synchronization
passes. Each pass verifies and publishes a captured head before selecting the
next exact V2 batch, recovers lost ACKs before retrying, checks the server gate,
and refreshes verified history after upload. It exposes the reducer's pending
projection and uses the existing transport and optional cross-tab Web Lock.
Definitive refusals are recorded only while the same original row is still
pending, avoiding stale refusal races. Transient failures retain original
bytes; callers schedule retry and close waits for already queued work.
The session requires an explicit successful refresh before authoring and
invalidates its cached head on a failed synchronization pass.

This is the opt-in session boundary, not an application shell or UI switch.
Automatic retry scheduling, offline re-entry, scalable incremental replay and
Kindle runtime integration remain outstanding.

### NF.2b.2c.2b.3b.3a Kindle confirmed checkpoint catch-up

An explicit offline catch-up path acquires the versioned journal lock under
the durable migration hold, binds authenticated requests to the migrated
endpoint and library, and streams bounded raw genesis/tail pages through the
shared verified replay engine. It checks the migrated V1 replica baseline,
matches every confirmed V2 receipt against original journal bytes, recovers
lost ACKs by durable journal append, and publishes a separate versioned
checkpoint with snapshot, history and receipts. The V1 epoch and checkpoint
remain untouched. A restart can re-verify and retry; ACKs are retained in
the original append-only journal. The path refuses cursor/version regression
and changes at an already published cursor.

The migration hold is deliberately retained. This is not yet local snapshot
materialization, runtime upload, or release of ordinary authoring. The next
slice must coordinate those effects and verify local files before release.
The full replay is limited to 32 MiB and 50,000 operations; incremental
checkpointing and device memory qualification are still required.

### NF.2b.2c.2b.3b.3b.1 crash-resumable Kindle materialization

The offline materialization boundary opens the same versioned journal lock
under the migration hold. It reconstructs the exact pending projection from
the published checkpoint and original journal bytes, checks canonical
snapshot/history and receipt provenance, and converts a flat confirmed state
to the V2 local representation without changing its wire version. Before a
new apply, the actual local canonical hash must match the migrated baseline
or the last completed apply. All referenced backgrounds and render profiles
are preflighted; missing blobs may be fetched with the bound authenticated
link and verified by size and hash before any library mutation.

The durable apply marker binds the target digest, checkpoint digest, cursor,
replica and journal watermarks. A crash leaves an exact target to resume
offline; catch-up refuses to replace the checkpoint while apply is pending.
Completion is published only after full local canonical verification. The
migration hold remains active, and neither V1 cursor nor journal records are
rewritten. Upload, local authoring integration and safe hold release remain
separate work.

### NF.2b.2c.2b.3b.3b.2a held Kindle synchronization and folder authoring

An explicit offline session pass holds the existing epoch journal lock across
recovery, verified pull, local apply, bounded V2 upload and verified post-upload
catch-up. It sends original envelope bytes, verifies referenced upload blobs,
and advances ACKs only from exact replay receipts, not the POST response alone.
A failed POST leaves original bytes intact; the next verified pull recovers
a committed-but-unacknowledged batch before selecting another upload. The
server gate pauses upload without discarding pending work.

A held folder authoring entry point uses a freshly verified negotiated head,
validates the operation against the pending projection, appends the exact
envelope durably before local materialization, and distinguishes successful
materialization from a durable operation that needs recovery. This entry point
supports only folder operations. It is not wired to the UI or ordinary pen
capture. The persistent migration hold is intentionally not released. Normal
runtime dispatch, ink capture, scalable checkpointing and qualification remain
separate work.

### NF.2b.2c.2b.3b.3b.2b runtime admission and held maintenance

Normal runtime startup refuses migrated or versioned libraries before opening
the framebuffer or repository, and checks again after adoption recovery.
An explicitly selected standalone `--nested-sync-maintenance` command runs
under the existing process singleton without opening hardware. Its migrate
action obtains a verified, enabled, caught-up flat head using the bound sync
configuration, or resumes a previously persisted migration intent. The sync,
apply and folder-author actions use explicit geometry and existing held
session APIs. This is a developer qualification path, not a release switch.
Ordinary pen capture and V2 UI dispatch remain outstanding. Do not run
migration on a production library until qualification and normal runtime
support are complete.

### NF.2b.2c.2b.3b.3b.2c.1 offline ordinary-operation authoring

Verified catch-up now persists the nested-folder, page-background and lineage
replacement capabilities in a separate record bound to the exact durable
checkpoint bytes. A publication invalidates the old capability record before
changing the checkpoint or ACKs. A missing or mismatched record refuses new
offline authoring until a fresh verified pull.

The held offline authoring entry point accepts canonical V2 folder and legacy
notebook/page/ink/text/link operations against an already confirmed active V2
head; it never activates a flat library offline. It projects and preflights
the prospective target and required local backgrounds before append, then
durably journals the operation before materialization. An exact operation-ID
retry recovers the prior materialization and consumes no additional sequence;
different bytes under the same ID refuse. Online upload still rechecks the
live gate. `author-offline` exposes this path without credentials or network
access. The existing migration hold remains active; this full-library apply
path is not appropriate for the interactive per-stroke hot path. Runtime
capture and safe release remain separate.

### NF.2b.2c.2b.3b.3b.2c.2a page-scoped capture

A held page capture session owns the existing versioned journal lock and a
native page store. Opening it verifies and materializes the baseline once,
then saves a capture intent bound to the checkpoint, journal prefix, page
identity and original stroke count. Completed AddStroke operations append
their exact V2 envelopes before writing the ordinary local stroke journal.
No network call, full library snapshot or replay is performed per stroke.
Only this narrow write is permitted under the still-active migration hold.

Closing or recovering a session checks that the journal suffix consists
only of strokes on that page, and the local state is an exact prefix of that
suffix over the original verified baseline. Unrelated local changes refuse
rather than being overwritten. Recovery finishes missing strokes, verifies
the complete target and updates the apply marker before clearing the intent.
Catch-up cannot replace the checkpoint while capture is unfinished.

This implements the existing PageStore interface for completed strokes;
unsupported undo and replacement methods explicitly refuse. It is not yet
installed by the interactive runtime. Structural changes, erase/undo,
background and other edits must remain fenced until their runtime capture
paths are integrated.

### NF.2b.2c.2b.3b.3b.2c.2b held native stroke edits

Page capture also implements native atomic replacement and deletion. Native
replacement preflight determines the exact before/after lineage membership.
A complete single-lineage removal uses DeleteStrokeLineage; other changes
require the verified replacement capability and a shared reducer result
identical to native geometry and order. This includes compatible fragment
replacement and same-ID movement. If canonical order cannot represent a
native edit, the edit refuses before either journal is changed.

Recovery verifies the original journal-prefix projection, confines the suffix
to the captured page's stroke operations, and accepts only the final or
immediately preceding canonical state before publishing recovery intent.
Once that exact intent is durable, interrupted materialization may resume.
Ordinary stroke append still avoids full replay; replacement preflight
currently replays the verified projection, so erase/move latency remains
unqualified. Interactive dispatch and hold release are not included.

### NF.2b.2c.2b.3b.3b.2c.2c interactive qualification dispatch

A standalone `--nested-capture` session requires existing disjoint disposable
library and sync roots, an explicit write confirmation and a migration hold.
It refuses installed storage roots, hosted launch, pairing and developer
trigger combinations. It recovers held state before opening the read-only
repository, never installs the V1 outbound worker, and binds the native
versioned PageStore directly to the existing pen controller. At that checkpoint Home exited
instead of presenting a misleading flat folder view; NF.3 replaces this.

Completed strokes, undo, replacement and movement use the versioned store.
Existing-page navigation closes the prior capture before opening another.
Page insertion, deletion and reordering finish capture, author the canonical
operation offline, reload durable bindings and rebind. Structural refusal
after a page capture closes fails the session rather than falling back to V1.
Page selection during qualification is replica-local and not persisted.
Unsupported commands (including notebook/folder UI, background and link
changes) refuse. Other notebook/folder operations remain available through
held author-offline maintenance. No production runtime fence is removed.

### NF.3 Kindle nested Home qualification

The isolated `--nested-capture` mode now starts in a hierarchy-aware Home.
Folder tiles show direct children and membership, Back returns to the prior
scope, and the folder title displays a breadcrumb. Global title search
includes nested folders. Creation is offered only below the three-level
limit; the move picker excludes cycles and subtree depth overflow. Folder
deletion promotes immediate children and notebooks. Flat V1 Home stays
unchanged.

Folder and notebook mutations in this mode use the held offline V2 authoring
API. Opening a notebook binds its exact native V2 capture store; returning
Home finalizes capture. Creating a notebook in a folder uses two journaled
operations (create, then file); a crash between them can leave the new
notebook in Home. Background/link editing and production hold release remain
gated. Device qualification is still required.

### NF.4 Web nested folders

Active V2 libraries are discovered using the negotiated library list if the
legacy list returns an upgrade conflict. Flat libraries retain their V1
session. The V2 viewer obtains a verified checkpoint, projects durable local
operations through WASM, and reuses the existing sidebar and page renderer.
Nested folder rows expand recursively, selected descendants expose their
ancestors, and folder creation/move choices enforce the three-level limit.
Notebook filing choices display full paths. Deletion promotes immediate
children and notebooks.

V2 operations are saved in the existing versioned outbox before display and
are uploaded with the explicit Sync action. Retry preserves exact bytes.
No client requests activation of a flat library. Browser text editing and
paper replacement are not yet wired into the V2 viewer; existing text and
links can be viewed. A fresh connection needs a verified checkpoint and
drained legacy outbox before editing. No production server activation is
changed by this work.

### NF.5A Web runtime completion

The activated V2 viewer automatically drains queued operations and checks
for remote changes in read mode. A pending batch is scheduled after a short
delay; idle and transient-error retries use a bounded interval. Ink and text
modes defer automatic synchronization to avoid interrupting pointer capture
or an uncommitted editor. The explicit Sync action remains available.
Unchanged idle heads avoid full ledger replay; changed heads and nonempty
outboxes still use the existing verified synchronization path.

Text add/update/delete use the same whole-object editor and durable V2
envelopes. Page selection, library transitions, structural commands and
manual synchronization finalize the current text editor first. Paper changes
reuse the existing publish-once, prefix-safe per-page pipeline and probe the
live capability before journaling. No activation or production hold change
is included. Physical Kindle qualification, Kindle live synchronization and
remaining Kindle mutation paths are still required.

### NF.5B Kindle runtime completion

The held interactive runtime exposes the Home Sync action. It runs a
bounded verified synchronization pass only with the capture closed, then
reloads durable folder and notebook state even after a failed upload.
There is no network work during handwriting. This qualification path
currently waits synchronously in Home during explicit Sync; automatic
synchronization and responsiveness of longer catch-up remain unqualified.

Paper replacement uses the capability of the verified checkpoint bound to
the open capture. Each accepted page edit closes capture, journals the
canonical operation and materializes it before reopening the current page.
All-pages replacement retains the existing prefix-safe progress/cancel
semantics. Explicit page links use read-only identity resolution and
journaled add/delete; cross-notebook jumps bind the exact versioned page
without legacy writes. Settings permit choosing the side-button action,
but import, restore, software install and other unsupported actions remain
fenced. Production activation is unchanged.

### NF.5C.1 Kindle Home synchronization scheduling

The held runtime schedules periodic Home checks, beginning after a
15-second interval and only at an input-idle safe point. A read-only background head probe compares the published apply
marker, checkpoint and capability binding. It does not acquire the
capture lock or authorize any operation. Matching heads with no eligible
queued work need no full replay or panel refresh. A changed head or enabled
pending queue schedules the existing verified sync pass. Pending batches
are checked again after 1.2 seconds; failures back off for 60 seconds.

A full pass runs on a worker with a non-dismissible progress dialog and
Home input fenced until the repository has been reloaded. No full pass
starts with a bound capture, pen/finger contact, pending command, search
editor or hidden display. A read-only probe already in flight may finish
after leaving Home, but cannot materialize or author. Shutdown joins the
workers before releasing the process singleton. On exit, cancellation is
checked before replay GETs and uploads; a request already in progress
or local materialization must finish safely. Long full passes may still
delay opening a notebook or shutdown. Device responsiveness and memory
have not yet been measured. The production migration hold stays
in place.

## Interface

Kindle: keep the existing folder view, add child folder tiles, a breadcrumb/back path, and a
Notebook/Folder choice when creating inside a folder. At depth three, offer only Notebook.
A move picker excludes the source subtree and destinations that would push any descendant
past the depth limit. Search remains global and displays the containing path. A delete
confirmation describes the promotion behavior rather than implying recursive deletion.

Web: present the same hierarchy, operations, depth limit and deletion semantics. Keep the
existing sort modes applied within each parent, and preserve selection by identity.

## Remaining implementation

- NF.2a: versioned snapshot contract and explicit flat migration (this checkpoint).
- NF.2b.1: versioned envelope, nested reducer, replay and conflict semantics (this checkpoint).
- NF.2b.2a: durable ledger activation, original-byte replay and downgrade fencing.
- NF.2b.2b: negotiated API access (this checkpoint).
- NF.2b.2c.1: shared replica authoring and pending projection contract (this checkpoint).
- NF.2b.2c.2a: browser protocol and WASM integration boundary (this checkpoint).
- NF.2b.2c.2b.1: durable browser outbox and downgrade barrier (this checkpoint).
- NF.2b.2c.2b.2: Kindle versioned journal and restart contract (this checkpoint).
- NF.2b.2c.2b.3a: verified confirmed replay and negotiated browser catch-up (this checkpoint).
- NF.2b.2c.2b.3b.1: durable browser checkpoints and ACK provenance (this checkpoint).
- NF.2b.2c.2b.3b.2: negotiated browser push and explicit session boundary (this checkpoint).
- NF.2b.2c.2b.3b.3a: Kindle verified checkpoint catch-up (this checkpoint).
- NF.2b.2c.2b.3b.3b.1: crash-resumable Kindle materialization (this checkpoint).
- NF.2b.2c.2b.3b.3b.2a: held Kindle synchronization and folder authoring boundary (this checkpoint).
- NF.2b.2c.2b.3b.3b.2b: runtime admission and explicit held maintenance (this checkpoint).
- NF.2b.2c.2b.3b.3b.2c.1: offline ordinary-operation authoring (this checkpoint).
- NF.2b.2c.2b.3b.3b.2c.2a: page-scoped stroke capture (this checkpoint).
- NF.2b.2c.2b.3b.3b.2c.2b: held native stroke edits (this checkpoint).
- NF.2b.2c.2b.3b.3b.2c.2c: interactive held page dispatch (this checkpoint); notebook/folder UI integration and hold release remain gated.
- NF.2c.1: versioned local folder storage and explicit migration primitive (this checkpoint).
- NF.2c.2a: versioned snapshot export and local materialization (this checkpoint).
- NF.2c.2b.1: versioned portable backup contract and re-keying (this checkpoint).
- NF.2c.2b.2a: negotiated archive export and verification (this checkpoint).
- NF.2c.2b.2b: atomic mixed-version restore publication (this checkpoint).
- NF.2c.2b.2c: coordinated drained Kindle local metadata and replica epoch migration (this checkpoint).
- NF.3: Kindle creation, browsing, moves, deletion, search and breadcrumbs.
- NF.4: Web parity, including offline operations and conflict handling.
- NF.5C.1: held automatic Home synchronization and qualification plan (this checkpoint).
- NF.5C.2: execute [the qualification matrix](qa/nested-folders-qualification.md), resolve measured regressions and review production admission.
- NF.5D: explicitly approved activation and release; no automatic migration.

No production feature enablement or release version change is included in this checkpoint.
