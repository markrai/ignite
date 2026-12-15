# Reader engine (MuPDF)

Status (FT.5B.3): **the Books reader is part of the official Kindle build.** The official ARM
build (`tools/docker_build_armv7hf.sh`) enables the `reader` feature, the official host script
passes `--experimental-display-monitor` and `--reader-display-library`, and the installer creates
`/mnt/us/ignite-reader/books/`. Licensing and corresponding source: `docs/release-packaging.md`.
The sections below are the engineering record of how the engine reached that point; statements
there that the reader is developer-only or off in customer builds describe earlier milestones.
Background and plan: [markrai/ignite#22](https://github.com/markrai/ignite/issues/22).

## What is here

- `scribe-app` has a Cargo feature, `reader`, that is **off by default** for developer and host
  builds and **on in the official Kindle build**. It pulls in Ignite's
  source-pinned `mupdf` 0.8.0 fork, which builds MuPDF 1.28.6 from source.
- `ignite/kindle/scribe-app/src/reader_engine.rs` (compiled only with the feature) opens existing
  PDF, EPUB and CBZ files by path without reading the complete file into a Rust buffer. It retains
  `Book::open_bytes` for generated test fixtures, lays out reflowable formats, and renders a page
  as bounded 8-bit gray output. Its tests exercise generated PDF, EPUB and CBZ files, reflow,
  corrupt inputs, path policy, render limits and repeated open/render/close cycles.
- CI job **Reader engine (MuPDF)** in `.github/workflows/ci.yml`:
  1. `tools/ci/check_reader_production.sh` (replaced `check_reader_isolation.sh` in FT.5B.3): the
     official ARM build enables exactly `restore_from_server,reader` for the `scribe-app`
     executable alone, the official host script enables Books, the production graph contains
     `mupdf` and `mupdf-sys`, builds without the feature do not, and no diagnostic, harness or QA
     component reaches packaging.
  2. The `reader_engine` tests execute MuPDF rendering and reflow on the Linux host.
  3. `tools/ci/validate_reader_armv7.sh` links an ordinary ARM executable without MuPDF, an
     equivalent reader-disabled library test executable, and the feature-enabled library test
     executable in the pinned Kindle Docker image. The ARM executables are inspected but never
     run on the x86 host.

Milestone B adds a separate release-optimized ARMv7 `reader-probe` binary behind the same
feature gate. It is not packaged for customers or activated by the Ignite app. Its pinned
cross-build, ELF verification, read-only corpus boundary and physical QA restrictions are
documented in [reader-probe-milestone-b.md](reader-probe-milestone-b.md). The
original probe has passed one supervised, isolated PDF, EPUB and CBZ smoke test
on firmware 5.18.6; a bounded multipage probe mode is being developed next.
These results do not qualify reader integration into the production app.

An experimental reading-position layer (`reader_engine/location.rs`, milestones C.1 and C.1.1)
turns a page into a layout-independent content location and restores it after relayout or
reopening. See [Reading positions](#reading-positions-experimental) below.

Since then the feature has gained a Books library (D.1), persisted reading positions (C.2), the
reader screens (C.4, D.2, D.3), the immersive EPUB reader (FT.4A) and immersive PDF and comic
reading (FT.4B), all running inside the app
only in the private developer build (E.2B.2). Out of scope for now: interactive book folders,
customer packaging, and licence notices in the release payload.

## Building

Host tests (Linux):

```sh
git submodule update --init --recursive
sudo apt-get install clang libclang-dev make          # bindgen needs libclang
cargo test -p scribe-app --lib --locked --features reader reader_engine
```

Complete ARM link and compatibility validation from the repository root:

```sh
image="$(sed -n 's/^rust_armv7hf=//p' tools/pinned-docker-images.txt | tr -d '\r')"
case "$image" in *@sha256:*) ;; *) exit 1 ;; esac
docker run --rm -v "$PWD:/src" -w /src "$image" \
  bash /src/tools/ci/validate_reader_armv7.sh
```

For a one-shot local run that also executes the Linux host rendering tests inside the disposable
container, add `-e IGNITE_READER_RUN_HOST_TESTS=1` before the volume argument. CI performs a
separate host test and also sets that variable for the pinned validator so the raw validator log
contains bounded host execution and peak-RSS evidence.

The script installs its build-only dependencies inside the disposable pinned Bullseye container:
Clang/libclang for bindgen, `make`, Python 3, and Debian's ARM GNU hard-float GCC, G++, binutils,
and sysroot. Package metadata and files come only from Debian snapshots timestamped
`20260824T000000Z`. That timestamp is the source snapshot recorded in the image built on August
25, 2026; it contains the verified Bullseye packages after the live security repository began
advertising package revisions that returned HTTP 404. Release-file expiration is disabled only on
those historical snapshot source entries. The script uses a private apt list directory, does not
change host package sources, and fails if snapshot update or installation fails.

The script configures target C and C++ compilers, Cargo's linker, `LD`, `AR`, `RANLIB`, and
bindgen's ARM target/sysroot. MuPDF embeds resources with `$(LD) -r -b binary` and archives with
`$(AR)`; host binutils would create incompatible objects. The ARM validation path statically links
the C++ runtime so the reader does not add an unqualified Kindle `libstdc++`/`GLIBCXX` dependency.

The two test-harness link commands inside the script use the same target, debug test profile, and
release feature. The baseline omits only `scribe-app/reader`; the reader command adds it:

```sh
cargo test -p scribe-app --lib --locked --no-run \
  --target armv7-unknown-linux-gnueabihf \
  --features scribe-app/restore_from_server \
  reader_engine

cargo test -p scribe-app --lib --locked --no-run \
  --target armv7-unknown-linux-gnueabihf \
  --features scribe-app/restore_from_server,scribe-app/reader \
  reader_engine
```

`--no-run` is intentional: it produces the real Rust test executable, including MuPDF's native
static libraries, without attempting to execute an ARM binary on x86. The verifier requires the
linked executable to contain both the rendering test and MuPDF implementation symbols.

## Phase 1A engine contracts

### File-backed opening

`Book::open_path` accepts one explicit existing path; it does not scan directories, discover
books, create identities, or copy a document into Ignite storage. The extension must be PDF,
EPUB or CBZ (ASCII case-insensitive), and the input must remain a regular file. Before invoking
MuPDF, the reader checks at most 1024 initial bytes from its already-open file handle: PDF inputs
must start with `%PDF-`, and EPUB/CBZ inputs must start with the ZIP local-file header
`PK\x03\x04`. A mismatch is rejected before native parsing; empty files and gzip streams fail
this guard. These strict signatures intentionally reject some unusual files MuPDF might otherwise
accept, including PDFs with a preamble. Missing files, directories, special files, unsupported or
non-UTF-8 extensions, corrupt content and MuPDF errors are returned as path-specific reader errors.

This guard does not prove that MuPDF will choose the expected parser after sniffing, and it cannot
distinguish EPUB from CBZ because both use ZIP. The native build additionally removes the
unconditional gzip handler registration by a checked source patch and configures `FZ_ENABLE_GZ=0`.
Its original gzip source remains in the upstream tree, but the document dispatcher does not
register it. `Book::open_bytes` remains a test-fixture interface and does not use the path guard.

The path policy rejects a symlink in any component, not only a symlink at the final filename. It
checks the path before opening, opens a read-only file handle, compares that handle with the path,
lets MuPDF open its own stream, then checks the path and identity again. On Unix, including the
Kindle target, the identity comparison includes device, inode, length, modification time and
change time. Other hosts compare the metadata available through the portable Rust API: length and
modification time.

MuPDF Rust 0.8.0 only exposes pathname-backed `Document::open`; it cannot accept the already-open
Rust file descriptor. The checks therefore narrow but cannot eliminate the race between pathname
inspection and MuPDF's native open. They also cannot make a file safe against concurrent in-place
writes or an attacker that can replace and restore a path entirely between checks. Controlled
tests must use a stable, trusted file tree. A future storage design should use a descriptor-backed
native API or a storage-owned immutable snapshot if it needs a stronger guarantee. Phase 1A does
not silently make such a snapshot.

`Book::open_bytes` remains available for small generated fixtures. It still copies the complete
input into MuPDF-owned memory and is not the real-document path.

### Render and layout bounds

The experimental gray output budget is one complete Scribe visible panel:
`1860 * 2480 = 4,612,800` pixels and bytes, about 4.40 MiB. Each requested dimension is also
limited to the Scribe long edge, 2,480 pixels, so a thin request cannot use an extreme dimension
while staying under the byte cap. Landscape requests up to 2480 by 1860 remain possible.

Before `Page::to_pixmap` can allocate the native destination, the engine:

- checks the requested dimensions, pixel multiplication and platform-size conversions;
- requires finite, ordered page bounds and a finite positive fit scale;
- transforms the page bounds and applies MuPDF's own rounding operation;
- reduces the scale when rounded edges would exceed the requested box;
- checks the rounded width, height, Gray8 stride and total sample bytes against the limits; and
- records the expected origin, geometry, component count, alpha state, stride and sample length.

After rendering, every recorded property must match the returned pixmap. The `GrayPage` owns that
native pixmap and exposes a borrowed packed-gray slice, avoiding a second full-size Rust buffer.
Reflow layout accepts width and height from 1 through 4,096 points and an `em` size from 1 through
512 points; non-finite and out-of-range values fail before entering MuPDF. Those layout ceilings
are deliberately generous relative to the measured 418 by 528 point Scribe safe area and normal
font sizes. They are input-sanity limits, not a claim that EPUB layout memory is bounded.

The 4.40 MiB limit bounds only the final Gray8 destination. It does not bound decoded source
images, display lists, fonts, EPUB layout state, transparency groups, masks, MuPDF caches, parser
state or temporary native allocations. A malicious or unusually complex document can still cause
large native allocations, process termination by the kernel, or a native crash. Rust errors are
recoverable where MuPDF returns an error, but the engine does not represent a process crash or
out-of-memory kill as a successful reader result.

## Reading positions (experimental)

Status: **engine API and host tests only.** C.2A defines the bounded JSON record,
C.2B supplies the local two-slot store, and C.2C connects them through a synchronous
`ReaderSession`. None of this is connected to the Kindle application's UI or
production storage. No Kindle files or production notebooks and ebooks are touched by the host tests.

### Why not MuPDF bookmarks

`fz_make_bookmark` cannot be persisted. For EPUB it returns the address of a laid-out text node
(`fz_make_html_bookmark`), and lookup compares addresses while laying out every chapter. It follows
relayout only while the chapter's parsed tree stays in MuPDF's store. After store eviction the
chapter is re-parsed into new nodes and the bookmark is lost. After the document is closed, a reused
address can match an unrelated node. For fixed-layout formats it is a packed page number.

The fork therefore adds only two error-safe wrappers, `mupdf_count_chapters` and
`mupdf_count_chapter_pages`, following the existing `fz_try`/`mupdf_save_error` convention. They
return plain integers, allocate nothing and borrow the document. MuPDF's single-chapter handlers
(PDF, CBZ, images, SVG, plain HTML) ignore the chapter index and return the whole page count, so
the page wrapper checks `0 <= chapter < fz_count_chapters` itself and returns 0 otherwise.

### Model

Three concepts are kept separate:

- `DocumentIdentity { sha256, len }`: which bytes a position belongs to. It is owned by the open
  `Book` (see below), never passed in by the caller of `restore`.
- `ContentLocation`: `FixedPage(page)` for PDF and CBZ, `Text(TextAnchor)` for EPUB.
- The current page index, valid only for the current layout. `Book::restore` returns it; it is
  never part of a saved record.

A `TextAnchor` holds a text-model identifier, the EPUB spine index, an offset and up to 32 units of
context. Units are MuPDF structured-text characters except whitespace and soft hyphens, plus
`U+FFFC` for each image. Line breaks add and remove whitespace, and MuPDF reports a word broken at
a soft hyphen as ending in `U+00AD`, so both are excluded. The source text's own `U+FFFC` is not a
unit, so the image unit cannot be forged by text. No Unicode normalisation is applied.

`SavedPosition { format, document, location }` is the record a future store would hold. All fields
are owned and fixed-size or bounded. `Book::save_position(page)` creates one for the book's own
identity.

### Position serialization (C.2A)

`SavedPosition::to_json_bytes()` and `SavedPosition::from_json_bytes(bytes)` encode and
decode the existing engine location model, without accessing the filesystem or MuPDF.
Records are UTF-8 JSON, with a strict maximum of 4,096 bytes including whitespace.
Version 1 uses this schema:

```json
{
  "format": 1,
  "document": {
    "sha256": "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
    "len": 8765
  },
  "location": {
    "kind": "fixed_page",
    "page": 42
  }
}
```

For EPUB, `location` is
`{"kind":"text","chapter":3,"offset":170,"text_model":"ignite-units-1/mupdf-1.28.6","context":"..."}`.
The JSON document hash is exactly 64 lowercase hexadecimal characters; `len`
is a nonzero unsigned integer. Location and format numbers are checked for their
declared integer widths, and neither page numbers nor offsets are claimed valid
until `Book::restore()` checks the opened document.

Decoding rejects missing or duplicate fields, unknown fields, unknown location
kinds, malformed JSON, invalid UTF-8, invalid hashes and out-of-bounds anchors.
A record with an unrecognized `format` is rejected explicitly as
`UnsupportedFormat`, including when the future schema differs. Text model and
context are validated under the engine's existing anchor rules before a record
can be used. Encoding performs the same checks and emits deterministic compact
JSON with a fixed field order.

C.2A is a data format only, not a persistence guarantee. It does not choose a
storage path, handle atomic writes, migrate legacy records, or decide recovery
from corrupt files. Those are C.2B responsibilities; a rejected record must not
silently replace a previously valid position. The stored record contains
content identity and content location, never current-layout page numbers for
reflowable documents or a trusted file-system stamp.

### Device-local position store (C.2B)

`PositionStore::new(root)` takes an explicit, trusted, app-owned directory; neither
the reader engine nor the store automatically chooses a production path or opens
the Kindle notebook library. The eventual integration should use a reader-only
directory under the existing application state, separate from ebooks and
`/mnt/us/scribe-data`. The parent directory must already exist. `load(identity)`
does not create folders; `save(position)` creates its leaf directory on Unix.

Each document is indexed by its content SHA-256 and byte length, not filename.
There are exactly two recoverable record slots per document:
`<sha256>-<byte-length>.slot0` and `.slot1`. Each slot contains a strict JSON
envelope (version 1) with a monotonically increasing generation, the complete
C.2A `SavedPosition` object and a SHA-256 checksum over the generation and
the exact encoded position JSON, with a fixed domain separator. The slot size
is bounded to 4,608 bytes. The checksum detects accidental corruption; it is
**not** authentication against a malicious local writer.

`save` acquires an advisory Unix `flock` on the persistent `.writer-lock`,
reads both slots and chooses the highest valid generation. It writes the next
generation to the *other* slot using a private, exclusive-create temporary
file in the same directory. The operation writes and syncs that file, renames
it over its target slot and syncs the directory before reporting success.
The first creation of the directory also syncs the parent. It never
overwrites the last valid slot during an update. Lock files remain present;
temporary names left by a process crash are ignored, not promoted or applied.
This design targets the Linux Kindle and host, not Windows atomic-replace
semantics.

`load` verifies bounded size, JSON schema, generation, checksum, C.2A fields
and exact document identity for both slots. It returns the highest-generation
valid record if one exists, even if the other slot is corrupt or missing.
Missing slots mean no position. Existing slots with no valid record produce
an error, not `None`. Equal valid generations are a conflict. An unsupported
envelope format or inner C.2A record version is a hard error rather than a
silent downgrade/overwrite.
Unreadable files and unsafe leaf symlinks also fail closed. Concurrent readers
may observe the old or new committed generation, never a partially written
slot. Concurrent Unix writers serialize through the advisory lock.

**Limitations:** This is a storage component, separate from the reader session.
C.2C composes the store and renderer but does not add application page-turn hooks,
debounce, scheduled retries or autosave. The filesystem's real directory-sync,
replacement and lock behavior on Kindle user storage has not been physically
qualified. A metadata/data loss at the filesystem layer, two independently
corrupted slots, in-place file tampering, and storage-owner path races remain
outside the guarantee. There is no guarantee against hostile local writers,
and the store does not repair corrupted slots automatically or replace a
rejected record with a fallback reading position.

Host-only tests cover two-slot ordering, corruption recovery, ambiguous and
future-format rejection, writer concurrency, interrupted writes at each
durability boundary, symlink refusal and document isolation. Ordinary
production builds still exclude the reader feature and its store.

### Synchronous save and resume session (C.2C)

`reader_engine::session::ReaderSession::open(path, store, layout)` opens an
identified file, lays it out, obtains its page count, loads a saved position
from the supplied `PositionStore` and resolves it with `Book::restore`.
The caller supplies a trusted app-owned storage root to the store; the session
does not choose a Kindle path or modify an ebook. It does not persist data
merely because a book was opened or a page was selected.

`OpenStatus::New` suggests page 0. `OpenStatus::Saved(Restore)` retains the
engine's exact, relocated, fallback, or rejected distinctions. Exact and
relocated resumes select the page and preserve the **content anchor itself**
rather than creating an anchor at the beginning of its newly laid-out page.
Fallback selects the offered page but blocks persistence, and Rejected offers
no page until the caller explicitly navigates. A corrupt or unsupported
position store prevents the session from opening; it is never treated as
an empty store.

The synchronous lifecycle is explicit:

1. `navigate_to(page)` chooses a new page without changing storage.
2. `render_selected(width, height)` produces a Gray8 page and a monotonically
   increasing render token. A failed render is not eligible for acknowledgment.
3. The eventual display owner calls `acknowledge_displayed(token)` **only
   after the corresponding pixels have actually been presented**. Stale
   tokens and acknowledgments after another navigation are rejected.
4. `save_displayed()` persists the most recently acknowledged eligible
   location. It returns `NoDisplayedPage`, `ProtectedPosition`,
   `Unchanged`, or `Saved(generation)`. Failed writes preserve the
   eligible location for retry and do not update the session's last known
   persisted position.

If the user navigates after a restored page, the new page can be anchored
when explicitly saved. Selecting the already-selected page does not turn a
fallback into an implicit user navigation. An offered fallback is never
automatically recorded as a valid position. Choosing a different page and
acknowledging its display is an explicit new reading location. The session
may continue to save the previously acknowledged page when a later
navigation or render fails; it cannot save the not-yet-shown page.

C.2C is intentionally **not** asynchronous, does not acquire display
ownership, and never saves on `Drop`. It has no automatic page-turn
debounce, background worker, cancellation, persistent file-identity cache,
cross-device sync, UI event loop, or handwriting integration. C.3 owns the
dedicated reader thread, request supersession/cancellation, and displayed-page
acknowledgment delivery. Tests exercise PDF/CBZ and EPUB reopen, relayout,
document replacement, stale render tokens, corrupted stores, explicit fallback
recovery, and failed-store retry on a disposable Linux host.

C.2C also corrects `mupdf_layout_document` in the vendored native FFI.
Its previous early returns inside `fz_try` skipped the paired exception-frame
unwind when a fixed-layout PDF/CBZ was laid out or an invalid width was
reported. That left the thread-local MuPDF context in an invalid state and
triggered `fz_drop_context` assertions when the test thread exited.
The wrapper now executes the complete try/catch sequence on every path.
A dedicated native regression test exercises both the fixed-layout no-op
and invalid reflow dimensions.

### Dedicated reader worker (C.3A)

`reader_engine::worker::ReaderWorker::start()` starts a named native Rust thread
without opening a book. The thread creates, uses and drops its own `ReaderSession`,
including the MuPDF document, pixmaps and position store. No native object
crosses the channel; `Reply::Rendered` owns an ordinary boxed Gray8 byte buffer
with the page index, dimensions and an opaque display token. Copying the pixels
temporarily holds both the native buffer and its bounded Rust copy. The caller
owns received buffers and must release them when no longer needed.

The control path is single-flight: `try_submit` admits one command and returns
`Busy` until its response has been taken by `try_response`, even if computation
has already finished. A rejected command is consumed and must be reconstructed
by the caller. Both calls are nonblocking; command and response channels each
have capacity one. No unbounded queue, automatic retry or background autosave
is present. The caller correlates the single response to its admitted command.

Commands explicitly open, navigate, render, acknowledge, save and close. Opening
an already open session is rejected; close it first. Errors leave the worker
available for subsequent commands. A failed open leaves no active session.
Display tokens include a process-unique session generation so an old token
cannot acknowledge a new session, even across separate workers. The session
continues to enforce the C.2C render and persistence rules. Acknowledgment is
an explicit caller assertion that the corresponding pixels were presented;
receiving a render response is not itself acknowledgment.

`shutdown` disconnects both channels and joins the worker. An admitted command
may complete during shutdown, but its reply is discarded. Neither close,
shutdown nor Drop implicitly saves. Drop also joins to ensure native resources
are destroyed on their owner thread. Joining can wait for an in-flight native
operation or store write and must not run in a latency-sensitive UI callback.
C.3A provides no preemption of MuPDF calls or filesystem operations.

The worker remains behind the existing off-by-default reader feature. Host
tests cover single-flight admission, explicit save and reopen, invalid
operations, stale and cross-worker tokens, and shutdown with an unread or
outstanding result. C.3C will integrate display acknowledgment delivery and asynchronous
persistence coordination. No production UI, Kindle paths, notebook state,
device execution or hardware performance qualification is introduced here.

### Latest-page scheduling (C.3B)

For rapid page turns, `request_page(page, width, height)` combines navigation
and rendering into a replaceable request with an opaque, monotonically
increasing worker-local `PageRequestId`. At most one scheduled request is
submitted to the worker and one newer request is retained on the caller side.
Replacing that slot supersedes the previous intent; superseded requests do
not produce individual replies. The caller regularly polls `try_response`
to discard obsolete results and dispatch the latest pending request. Polling
returns `None` during this handoff, not an intermediate page.

A shared atomic generation lets the reader skip obsolete work before
navigation, before native rendering, and before copying native pixels.
Cancellation is cooperative: a native operation already underway may finish.
The caller-side generation check also discards results that completed before
a newer request or cancellation arrived. Neither cancellation nor
supersession rolls back the selected page; callers use an absolute page
request for the next navigation. Cancellation does not change the previously
acknowledged reading location or perform persistence.

The latest result is `Reply::PageFinished { request, result }`, containing
owned grayscale pixels or a typed command error. `cancel_page()` returns
the cancelled ID if scheduled work is pending. After the running operation
has drained, polling yields `Reply::PageCancelled(id)` unless a newer
request has replaced that intent. No obsolete buffer is delivered by the
scheduler. Beginning a scheduled operation invalidates the previous
unacknowledged native render token; receiving the latest result alone is
still not proof of presentation.

Control commands remain single-flight, ordered barriers: no scheduled
request is admitted while a control command is outstanding, and no control
command is admitted while a scheduled request is outstanding or draining.
A caller receiving `Busy` must retry its control command explicitly after
polling. Open, close, acknowledge and save are never coalesced or silently
superseded. Shutdown cancels scheduled work, discards undelivered results,
and joins; an already admitted control command retains its C.3A semantics.
Caller-retained pixel buffers are outside the scheduler's memory bound.

Tests cover rapid requests, cancellation of buffered results, failure
correlation, control barriers, multi-page persistence, cancellation followed
by replacement, and shutdown. C.3C adds the presentation and persistence coordinator described below. There is
no native preemption, UI integration, device activity, or hardware benchmark.

### Presentation and persistence coordination (C.3C)

The experimental `reader_engine::coordinator::ReaderCoordinator` owns the
C.3B worker and provides a nonblocking, caller-driven lifecycle. The caller
supplies the same trusted document path, position-store root and page layout
as before. No Kindle paths, UI callbacks, timers or additional threads are
introduced.

The event loop regularly calls `poll(now)` with monotonically increasing
elapsed `Duration` values from its own clock. Equal timestamps are valid;
a backwards timestamp is rejected. Commands and persistence work execute
on the existing reader thread, not on the polling thread.

The lifecycle is explicit:

1. Submit `open` and wait for `Event::Opened`. Request the suggested page
   (or an explicit page when no suggestion is available).
2. `request_page` retains C.3B latest-request supersession while rendering.
   The coordinator only exposes the matching `Event::PageReady` and its
   owned pixels.
3. The display owner must resolve that offer by calling `presented(token)`
   only after successful presentation, or `discard(token)` if those
   pixels were never presented. Stale tokens are rejected. No further
   navigation or close is admitted while an offer is unresolved.
4. Wait for the worker acknowledgment (`Event::Presented`). Only then
   is a save scheduled. The default debounce is 750 ms from acknowledgment
   observation, configurable in `SavePolicy`. New acknowledged pages
   coalesce into the most recent eligible reading position.
5. Polling dispatches the save once due and idle. `SaveComplete` reports
   the actual session outcome (saved generation, unchanged, or protected
   fallback); a protected fallback is not a successful position write.
   `SaveFailed` leaves a pending save and schedules a retry, default 2 s.
   A newer acknowledged page can replace the pending location without
   resetting the retry deadline. The next retry saves the newest eligible
   location. No write success is inferred from an error.

Control work remains serialized. While a save or acknowledgment is in
flight, navigation returns `Busy`; the caller retains and retries its
latest intent. An already-due idle save takes precedence over new
navigation based on the last supplied clock value. Rendering, unresolved
presentation and native operations may delay dispatch; these timers
are not hard real-time deadlines.

`request_close` stops admission of new pages, cancels pending render
work and waits for an admitted acknowledgment or save. It flushes a
dirty position immediately unless a failed save is awaiting its retry
deadline. A failed flush blocks closing and opening another document;
the caller continues polling and can report the failure. The worker
only closes after the position is saved, unchanged, protected, or
there was no acknowledged position to save. `Event::Closed` is the
barrier before switching books or graceful shutdown.

Graceful `shutdown` refuses to consume an open coordinator (returning
it boxed to the caller); after closing, it joins the reader thread.
Explicit `abort` and dropping the coordinator are unflushed teardown
paths, not substitutes for graceful close. A worker disconnect,
unexpected reply, acknowledgment failure or close failure faults the
coordinator and prevents further operations; no successful save is
invented. An already running native operation may delay shutdown.

Host regressions use actual temporary CBZ documents and position stores,
simulated presentation confirmation, a manually advanced clock, and a
deliberately obstructed store root to verify retry behavior. C.4A begins binding the coordinator to the application lifecycle; C.4B
will connect the real display owner. The physical display acknowledgment contract, storage durability,
latency and memory usage remain unqualified on Kindle.

### Application lifecycle bridge (C.4A)

`reader_engine::app::ReaderMode` is the application-owned boundary around
the coordinator. Its explicit states are Closed, Opening, Active, Leaving
and Faulted. A new document may be entered only from Closed; opening
and leaving are asynchronous. Leaving during open waits for the open
result and closes any successfully opened document before admitting a
new entry. An unresolved presentation offer must be discarded or
confirmed before leaving. Close, save retry and acknowledgment semantics
remain those of C.3C. The worker is joined only after a graceful close,
not by the polling loop.

Reader storage has a proposed dedicated root `/mnt/us/ignite-reader`,
with existing `books/` and separately owned `positions/` (created by
the position store only when a valid position is written). The bridge
accepts a single filename below books, not an absolute path or nested
catalog path. It requires absolute directory roots, rejects symlink
components and refuses a root overlapping any caller-supplied protected
application storage directory in either direction. Root and books must
exist; the bridge never creates them. The positions directory may be
absent. As with the position store, roots must be trusted and must not be
concurrently replaced by another process. No catalog, migration, sync,
installer ownership or backup contract for these paths is established.

The feature-enabled Unix application accepts an exclusive developer check:

```sh
scribe-app --reader-lifecycle-check book.pdf --reader-root /absolute/reader-root
```

The root can be omitted to select the proposed default. Prepare the
directory and its books subdirectory separately, with a controlled file
inside. The check is standalone, refuses mixed notebook options and is
rejected by feature-disabled builds. It acquires the existing application
singleton, then dispatches into a separate reader event loop before the
physical notebook runtime starts. It opens, polls, renders the suggested
page, discards the pixels, closes, and joins. It uses the same mode bridge
that will be consumed by the eventual display owner. It never initializes
the notebook library, framebuffer, stylus, touch, or sync, never confirms
presentation and never writes a reading position. A missing or rejected
suggested page is not silently replaced with a new location. Do not invoke
this check through the customer launcher; it does not claim UI readiness.
This is not a customer-facing mode, release artifact, or authorization
to run on a physical device.

The host CI exercises both the bridge with controlled fixtures and the
actual feature-enabled application entry point with a temporary CBZ. The
pinned ARM validator also links the feature-enabled application without
executing or packaging it. C.4B will add interactive transitions in the
existing Home/notebook event loop, display ownership and real presentation
confirmation. C.4C will harden suspend, restore and exit. Hardware
qualification remains outstanding.

### Reader display integration (C.4B)

The feature-enabled application accepts a developer-only startup selection:

```sh
scribe-app --confirm-write --device-dir /absolute/qa-device --reader-display-book book.pdf --reader-display-root /absolute/reader-root
```

The root defaults to the proposed C.4A root. The selection is validated before
physical initialization, against the configured notebook, sync and device roots
and the protected default roots. Root and books must already exist. Ordinary
builds refuse these flags. This is not a customer launcher option, and hosted
stdin relay mode is refused. Do not run on hardware until supervised device
qualification is arranged.

After ordinary Home initialization, the reader takes exclusive control of the
existing runtime's framebuffer and pen pump while the notebook controller is
idle and disarmed. No second framebuffer, grab or pen-writing path is started.
The regular notebook event loop is not dispatched while reading. The minimal
top bar has PREV, HOME (with page count), and NEXT pen-tap regions; finger
input is deliberately not interpreted in this slice. The reader requests the
restored page only if there is a safe suggestion. Navigation uses absolute
latest intent, bounded to the document's page count.

The compositor validates the Gray8 buffer length, page index, viewport and
framebuffer geometry before writing. It clears only the visible area and centers
the rendered page below the top bar, respecting row stride and visible offsets.
It uses the existing logical framebuffer convention and its platform-owned
physical polarity conversion; pen coordinates use the existing calibrated
rotation mapping. No extra full-frame copy is introduced by the compositor.

The app confirms the display token only after the full GC16 send/wait returns
success without a reported collision, and after checking for observed display
invalidation and stop events before and after refresh. This is a software
presentation contract, not proof of physical panel visibility. A failed or
obsolete offer is discarded, not acknowledged. A later failed refresh does not
replace the previously confirmed saved location. The reader retains a latest
navigation intent while acknowledgment or persistence is in flight.

HOME cancels outstanding renders and waits for the C.3C close barrier,
including saving or retrying the last acknowledged position. Only then does the
runtime join the reader worker, repaint Home and discard queued reader input
before allowing notebook UI dispatch. Signal shutdown closes the reader before
the notebook controller's existing shutdown. In C.4B, a reported display invalidation
or restore event terminated the experimental session after closing; C.4C below
supersedes that behavior. Powerd monitoring must start
successfully for this mode; missed events and watcher liveness are not yet
qualified. C.4B retried failed saves indefinitely; C.4C below adds a close failure limit. A fatal
coordinator error terminates the session rather than allowing unsafe handoff.

Host regressions exercise actual coordinator/worker sessions with simulated
presentation callbacks, padded framebuffer memory, coalesced and superseded
navigation, failed refreshes, and close-before-handoff. The existing feature-on
application link checks compile the physical adapter. No physical tests are
claimed. C.4C must harden suspend/resume, watcher liveness, shutdown policy and
handoff under physical input races. The polished reader library, book discovery,
touch gestures and ordinary interactive entry from Home remain Phase D.

### Reader lifecycle hardening (C.4C)

This supersedes C.4B's terminate-on-invalidation policy. The standalone
reader observes an ordered display generation and the latest awake/asleep
state, separate from the notebook event receiver's existing behavior.
Multiple transitions between polls retain the final state but invalidate
all earlier presentation authority. The powerd output reader marks its
watcher unavailable on EOF or read failure; observed watcher loss closes
the reader and refuses Home handoff.

Suspend cancels scheduled unread work, suppresses display offers and
navigation, and requests immediate persistence of the acknowledged
position (including an acknowledgment already in flight). The save
retry interval still applies after failures. The application continues
polling the same worker while asleep; no reader refresh is issued in
that state. Wake requests the last successfully presented and acknowledged
page, or the initial safe resume suggestion if nothing was presented.
An acknowledgment in flight must finish before that page can be rendered.
Unread navigation intent is not restored. The reader does not retain a
second full-page pixel buffer across sleep.

The physical adapter checks the ordered generation and watcher before
composition, before refresh submission and after refresh completion.
A transition across any of those checks interrupts the offer; it is
discarded without acknowledgment and the screen waits for a new awake
observation. A genuine refresh error or collision still closes the reader
as a failure. These checks are observational, not a kernel display lease.

The pen gate requires a drained queue and observed out-of-proximity state
after a page refresh or stream gap before accepting new taps. Returning to
Home additionally requires the pen to leave proximity within two seconds,
discards queued touch events, cancels the touch arbiter, and verifies the
same awake generation and watcher across the handoff. Touch input was disabled at this stage; D.2 below adds reader-specific
finger navigation.

Shutdown continues to prefer a durable close. Three failed save replies
during a requested close exhaust the developer-mode retry policy. The
adapter explicitly aborts, reports an unconfirmed durable position, exits
nonzero and does not hand off to Home. The previous persisted record is
not intentionally removed. This is an attempt limit, not a wall-clock
deadline: native rendering, storage calls and thread joins cannot be
preempted by this mechanism. While reading normally, failed saves continue
to retry as in C.3C.

Host regressions cover suspend during opening, suspend while a presentation
acknowledgment is pending, interrupted refresh, discarded unread intent,
and exhaustion of close retries. Feature-on CI also tests ordered display
observations and watcher loss. The watcher can only report observed
events and stream termination; a stalled but open watcher or a missed
powerd event is not detectable by this implementation. Physical
suspend/wake, input races, repeated resource cleanup, latency, and panel
visibility still require device qualification. Customer builds remain
unchanged; Phase D owns interactive library entry and richer controls.

### Ebook library entry and discovery (D.1A)

The experimental Unix application now supports a standalone library mode:

```sh
scribe-app --confirm-write --device-dir /absolute/qa-device --reader-display-library --reader-display-root /absolute/reader-root
```

The root defaults to the proposed C.4A reader root. The existing root and
books directory must be present. The existing direct-book developer option
remains available, but cannot be combined with the library option.
Feature-disabled builds reject the reader flags. Hosted mode remains refused
and the powerd watcher is required. This is not a customer release option.

The library opt-in exposes a BOOKS control on the root, unfiltered notebook
Home screen when there is adequate room in the existing search bar. It does
not change ordinary Home layout. BOOKS enters an exclusive pen-operated
browser; NOTEBOOKS returns to the same Home state. The browser lists six
books per page, with PREV, NEXT and REFRESH controls. Selecting a card opens
that exact filename through ReaderMode. The reader's HOME control returns
to the book list, not the notebook library. Each book session is closed
and its worker joined before another can open. A cleanly closed open/render
failure returns to the list with an error message. Display or persistence
authority failures remain fatal rather than silently returning to Home.

Discovery runs only when the Books screen is opened or explicitly refreshed.
It enumerates immediate regular files with case-insensitive PDF, EPUB and CBZ
extensions, skips directories and symlinks, and sorts native filenames.
It examines at most 4096 directory entries and admits at most 512 books;
exceeding either limit fails with a visible error instead of publishing a
partial list. Files are not parsed, hashed or opened during discovery.
Titles are filenames and artwork is a format-labelled placeholder, not
embedded metadata or an extracted cover. Non-UTF-8 filenames are retained
as native paths but rendered lossily. The directory is trusted and must not
be replaced concurrently. This is not a recursive catalog or import tool.

The D.1A browser uses the C.4C display generations, pen quarantine and exclusive
transport ownership. It observes sleep/wake and repaints only on an awake
generation; no notebook command runs in the nested browser/reader loop.
Returning to Notebooks verifies display authority, restores Home and
quarantines queued input. Discovery is bounded by entries, not wall-clock
time, and filesystem enumeration can still block.

Host regressions cover file filtering, symlink exclusion, limits, stable
paging, framebuffer padding and the Home opt-in. Existing feature-on host
and pinned ARM link checks compile the runtime adapter. The full
Home-to-reader-to-Home path, real display behavior and repeated resource
usage require device qualification. D.1B below adds bounded lazy metadata and
first-page cover previews; D.2 and D.3 remain separate navigation and reading
preferences work. No storage migration, dependencies, packaging, or
customer feature activation is introduced.

### Lazy metadata and cover previews (D.1B)

Books initially paints the same filename cards and format placeholders as
D.1A. Entering the visible page starts one optional preview worker. It
opens the exact file through the existing file-backed MuPDF reader without
computing a document identity or touching reading positions. It obtains
embedded title and author through MuPDF's metadata API, sanitizes control
characters and caps each string at 200 characters. Missing metadata leaves
the filename and format in place. Protected documents are not previewed.

The worker renders the first page into a maximum 160 x 224 Gray8 box:
PDF first page, CBZ first image, and EPUB first page after the existing
550 x 720 pt / 12 pt layout. EPUB first-page previews are not necessarily
the publisher's designated cover image; manifest-specific cover extraction
is deferred because the current binding exposes no dedicated EPUB cover
lookup. No new EPUB parser or dependency is introduced.

At most one request/result is outstanding and only the current six
visible cards retain previews (at most 215,040 thumbnail bytes plus
metadata). Request generation, index and native filename must match the
current catalog before the response is applied. Pagination and refresh
discard old generations. No new preview starts during observed sleep or
when a book-open/return-to-Notebooks action is pending. The latter waits
for the single admitted preview to finish, so native preview extraction
does not overlap a reader session. Selection remains bound to the
filename, not metadata or sort changes. The browser refreshes the list
after returning from a book. Preview completion requests a coalesced
repaint no more often than every 750 ms, only while the pen is out of
proximity and its queue is empty; normal navigation retains its existing
paint behavior. No worker or native preview extraction occurs at startup.

The optional disposable cache lives in reader-root/preview-cache-v1.
It is created lazily only for a settled Unix file stamp. It uses 64
deterministic slots by native path hash, schema version, and full file
stamp (device, inode, length, mtime and ctime); both cache hits and
fresh extraction revalidate the file identity afterward. Recently changed
files skip persistent reuse, following the reader's existing three-second
stamp safety window. A changed or removed file cannot retrieve its old
record on the next discovery/request; stale slots are reclaimed by
replacement rather than unbounded deletion scans. Catalog discovery is
not a continuous filesystem watcher. Each slot is capped at 160 KiB and
a single staging file is renamed into place; maximum application-created
cache content is 10 MiB plus one 160 KiB staging record. The cache does
not require durable fsync: missing, corrupt, oversized or stale records
regenerate, and inaccessible or symlinked cache paths fall back to uncached
previews. Cache records never supply reading identity or position authority.
The cache assumes the same trusted non-concurrently-replaced directory
contract as C.4A. Non-Unix builds do not persist stamp-based cache records.

Native MuPDF parsing and decoding may allocate more than the bounded output
pixels; this is not a hard native memory cap, a sandbox, or a preemptible
deadline. An admitted extraction can delay leaving Books or entering a
book, and worker teardown joins the outstanding work. Physical Kindle
memory, latency, repaint frequency, and cache behavior on its filesystem
remain unqualified. Host regressions exercise actual PDF/EPUB/CBZ extraction,
cache validation and replacement, symlink refusal, worker admission and
failure isolation, stale generation handling, and grayscale thumbnail
composition. D.2 and D.3 remain the navigation and typography phases.

FT.4C (below) replaced parts of this section: requests are matched by generation and file name
only (no index), up to 18 previews stay in memory, and the cache has 512 slots of 16-level
thumbnails.

### Reader controls and single-finger navigation (D.2)

Since FT.4B no book opens in this "classic" screen any more: EPUB books open in the
[immersive reader](#immersive-epub-reading-ft4a) and PDF and CBZ books in its
[fixed-layout form](#immersive-pdf-and-comic-reading-ft4b), which keep the same side-third
taps, swipes and gesture gates. The classic viewport remains for the diagnostic.

The experimental reader retains the existing pen-operated top bar and
adds finger navigation through the same ReaderScreen actions. The bar is
up to 130 panel pixels high, with PREV, BACK plus the current/total page
count, and NEXT. Previous and next labels are gray at their respective
document boundaries. BACK returns to Books (or Home for the direct-book
diagnostic). Pen taps remain confined to the bar.

In the reader:

- Finger tap in the left third of page content goes to the previous page;
  the right third goes to the next page. The middle third is inert.
- A leftward horizontal swipe in page content advances one page; a
  rightward swipe goes back one page.
- Finger taps on the top bar use its existing controls. A tap must
  begin and end in the same action zone.
- Swipes must begin and end inside page content and must not originate
  in the outer eight-percent horizontal edge zones.

In Books, finger taps select the same exact cards, REFRESH, NOTEBOOKS,
PREV and NEXT targets as the pen. Horizontal swipes within the card
area move between catalog pages, bounded at both ends. Neither a
metadata repaint nor a delayed preview result changes card identity.
Preview-only repaints additionally require an empty touch backlog and
no observed active finger contact.

The reader-specific classifier consumes the existing read-only touch
pump and rotation-aware mapping, not the notebook lasso or pen state
machines. A gesture is admitted only on a matching slot/tracking-id
lift. Taps are at most 700 ms with travel bounded per axis to roughly
one thirty-sixth of the viewport width (maximum 50 pixels).
Swipes are at most 1200 ms with horizontal displacement of at least
one fifth of the viewport width and at least twice the vertical travel.
A substantial reverse excursion invalidates a swipe. Long holds,
vertical/diagonal drags, palms, malformed coordinates, slot/id changes,
and multi-contact sequences do not navigate. Two, three and four-finger
gestures are deliberately unassigned, preserving Phase F's associated
notebook/page gesture space.

The touch pump publishes the latest observed contact state (unknown,
all-up, or active) without changing existing notebook input routing.
Entry, refresh, display-generation change, and input gaps establish
quarantine boundaries. A known active or unknown contact state
requires an observed all-up frame before a new finger gesture can
start; this can consume the first contact if no prior all-up frame
exists. Pre-boundary frames and frames more than 250 ms old are
blocked. Pen events and observed proximity transitions suppress touch
for the existing 700 ms quiet interval. Unknown pen proximity also
blocks finger actions; queued pen events take priority. A blocked
gesture remains poisoned until all contacts lift. Display authority
and pen quietness are checked again before admission. Touch EOF
disables finger actions for that screen without disabling pen controls.

These are observed-event safety gates, not a hardware synchronization
lease or proof of palm rejection. The thresholds and unknown-contact
policy are provisional pending physical Kindle qualification. There
is no new touch grab, input worker, gesture dependency, persisted
preference, release activation, or notebook behavior change.
Host regressions cover lift correlation, thresholds, poison/reset,
malformed input, multi-finger suppression, reader and library action
mapping and page boundaries. Existing reader persistence and worker
tests remain required. D.3 covers typography and reading preferences;
E covers real-device gesture traces, latency, sleep/wake and resource
qualification.

### Reading preferences and EPUB typography (D.3, extended in FT.4A)

The Books library exposes SETTINGS (labelled "Aa SETTINGS" before FT.3) in its centre header;
since FT.4A the same panel also opens inside a book (see the
[immersive reader](#immersive-epub-reading-ft4a)). The panel (`app/settings.rs`) is a full-screen
modal operated by the same pen and single-finger tap gates as the library. One row per setting:

| Setting | Options | Default |
|---|---|---|
| Font size | 9, 10, 12, 14, 16, 20, 24, 30 pt | 12 |
| Font | BOOK (publisher), SERIF, SANS | BOOK |
| Line spacing | BOOK, 1.2, 1.45, 1.75 | BOOK |
| Alignment | BOOK, LEFT, JUSTIFY | BOOK |
| Margins | NARROW, NORMAL, WIDE, WIDEST | NORMAL |
| Book styles | OFF, ON (publisher CSS) | ON |
| Invert comics | OFF, ON (CBZ only, FT.3) | OFF |

Selected values are highlighted. RESET restores the draft defaults, CANCEL discards the draft,
and APPLY commits all values. An unsuccessful write keeps the prior active settings and leaves
the draft open with an error. Catalog swipes and new background preview requests are disabled in
this screen.

Preferences are library-wide and local to the reader root. They are loaded only when entering
Books or opening the direct-book diagnostic, never by the ordinary notebook startup path. Missing
records use defaults. Unreadable, malformed, oversized, or unknown-version records are not
rewritten on read: the library uses defaults and reports an error, while the diagnostic logs the
failure. Explicit Apply may replace an invalid regular record but refuses unsafe file types and
symlinks. The versioned `reading-preferences-v1.json` record is capped at 1024 bytes on read.
FT.4A fields are additive (`#[serde(default)]`), so records written by earlier builds load with
the book's own typography; the original font-size and margin names keep their meaning as names
(`small`, `normal`, `large`, `extra_large`; `default`, `medium`, `wide`). A separate regular
staging file is written, synced and renamed over the committed file. This is atomic replacement
under the trusted single-owner filesystem contract, not a qualified power-loss durability
guarantee (the directory is not fsynced). Preference writes happen synchronously on Apply, not
during rendering.

Typography applies to EPUB only (the preference gate uses the validated file extension). PDF
and CBZ keep their rendering, except the CBZ-only comic inversion. Thumbnail generation keeps its
independent fixed layout. How the settings become a layout and a stylesheet is described under
[Typography](#typography-and-layout).

The preference file contains no page number or reading identity. A changed layout can change
page numbers; exact or relocated anchors restore according to the existing location policy, and
unresolved fallbacks stay protected and never overwrite the saved position.

### Immersive EPUB reading (FT.4A)

FT.4A refines reading EPUB books for comfortable daily use in the private build. At FT.4A, PDF
and CBZ kept the classic D.2 screen; FT.4B (below) moved them to the same immersive screen.

#### Design choices

- **Immersive screen, EPUB only.** EPUB pages fill the panel inside Ignite's margins, above a
  one-line status (chapter on the left; "page of total · percent" on the right). There is no
  permanent bar. *Alternative considered:* one interface for every format. Rejected for now
  because the brief requires PDF and CBZ behaviour to stay intact, and a full-height page changes
  their scale.
- **Controls on a centre tap, drawn over the page.** Showing or hiding them never re-lays out or
  re-renders the book: the panel rows under the controls are saved and restored, and only the
  covered areas are refreshed. *Alternative:* shrinking the text area while controls are shown,
  which would re-lay out the book on every toggle.
- **Settings re-lay out the open book in place.** APPLY inside a book saves the preferences, then
  the reader thread re-lays out the same document and restores the reading position. *Alternative:*
  closing and reopening (the D.3 approach), which hashes the whole file again and loses the
  in-book context.
- **Ignite owns the outer margins.** MuPDF's default page margins (3em by 2em) grow with the font
  size and its letterboxing left unused bands. The immersive layout is sized to the actual text area
  at 3.25 px/pt, the pre-FT.4A scale, so every size keeps its physical size and the page fills the
  area exactly. The margin presets are 3, 6, 9 and 12% of the panel width per side.
- **Partial page turns.** Page turns use a partial GC16 update of the whole panel (only changed
  pixels transition, no full-screen flash). Every eighth presentation, the first page, and the
  first page after a relayout or wake use a full GC16 refresh to clear ghosting. Fixed layouts
  use a more conservative policy (FT.4B).

#### Typography and layout

`reader_engine/typography.rs` turns the settings into a `TextStyle`, carried by `PageLayout`
together with the page size and base font size. Before every layout the session applies it with
MuPDF's per-document styling (`fz_style_document`, exposed by Ignite's fork as
`Document::style`). Unlike the deprecated process-wide user CSS, per-document styling never
affects a document the cover-preview worker lays out on another thread.

The user stylesheet is applied after the book's stylesheets, and every rule is `!important`:

- managed margins: `@page` margins and the body's left and right margin and padding are zeroed;
- SERIF and SANS set `font-family` on every element (code keeps a monospace face). They use
  MuPDF's built-in faces; no font files were added;
- line spacing sets `line-height`;
- LEFT and JUSTIFY align `p`, `li`, `dd` and `blockquote`; headings and centred blocks keep their
  own alignment;
- BOOK STYLES OFF drops the publisher's stylesheets, keeping MuPDF's defaults and these rules.

No rule adds or removes text or requests hyphenation, so the content units behind reading
positions are unchanged. A host test restores an anchor saved under the book's own style exactly
under every override.

#### Controls and navigation

While reading, a tap (finger or pen) in the left or right third turns the page, as before, and
horizontal swipes turn pages with the D.2 gates. The pen now navigates anywhere on the page with
the same zones, because there is no bar to aim for. A tap in the middle third shows the controls:

- top: **BOOKS** (close the book and return to the library), the book title, **SETTINGS**;
- bottom: the chapter, "page of total · percent · pages left in chapter", a **scrubber** with
  chapter ticks (tap anywhere on it to jump to that point of the book), **< CHAPTER**,
  **CONTENTS**, **GO TO** and **CHAPTER >**, and, after any jump, **RETURN TO PAGE n**.

Tapping the page between the controls closes them. Press and release must hit the same target.
CONTENTS lists the EPUB table of contents with page numbers for the current layout. It is
indented by level, opens at the page holding the current chapter, highlights it, and pages with
PREV/NEXT or swipes. A book without a usable outline gets one "Section n" entry per spine item.
Entries are bounded (1,024 entries, 6 levels, 160 characters). GO TO is a keypad that accepts
only pages of the book. Every jump remembers the page left, offered as RETURN until the next jump
or relayout.

The controls describe the *displayed* page: the page whose presentation last completed. Chapter,
progress, chapter jumps and the RETURN target all use it, so a page still rendering is never
remembered as "the page left". Page turns step from the latest *requested* page instead, so quick
taps are not lost while a page renders (FT.4A.1).

Contents are read with an iterative, bounded walk of MuPDF's outline (Ignite's
`Document::walk_outline`): it never descends below the kept depth, visits at most 8,192 entries
(kept or skipped, such as external links), reads at most 4 KiB of each title, and stops at 1,024
kept entries. No outline tree is materialized on the Rust side. MuPDF's native `fz_load_outline`
still parses the book's complete outline first, with the native document handler's own recursion
and allocation; that part is not bounded by Ignite.

#### Positions

Jumps and chapter moves are ordinary navigation: the new page is saved only after it is shown and
acknowledged. A relayout is accepted only when the coordinator is idle with no unsaved position;
the reader first cancels outstanding page work and flushes the debounced save. The session anchors
the displayed page (or, before anything was shown, the selected one) under the old layout and
restores it under the new one. Nothing counts as displayed until the new layout's page is
acknowledged, and a protected fallback stays protected. A failed relayout closes the book with an
error instead of continuing in an unknown state.

FT.4A.1 tightened the lifecycle:

- A full-screen panel (settings, contents, go-to) hides the page. A page that finishes rendering
  while one is open is discarded, never presented or acknowledged, and is requested again when
  the panel closes. The controls bands leave the page visible and do not block presentation.
- A relayout is not dispatched while display authority is away (suspended); it waits for resume.
- Only one relayout can be requested or running. The controls are inert while one is pending,
  and a second APPLY cannot replace it.
- If the position save keeps failing while a relayout waits for it, the relayout is abandoned
  after three consecutive failures. The book stays in its current layout and its page is shown
  again; the save keeps retrying. The preferences were already saved, so they apply at the next
  open, and applying the same settings again retries the relayout.

#### Performance

- Opening lays out the book once; the table of contents is resolved in the same step. Showing,
  hiding or switching the controls re-lays out and re-renders nothing. APPLY without a layout
  change (for example only INVERT COMICS) re-lays out nothing.
- Controls are painted and restored under the same display-authority checks as page
  presentation, with partial refreshes of the covered rectangles only. Authority is revalidated
  before each rectangle's refresh is submitted and after it completes. A reported refresh
  collision is treated like a page-presentation collision: the reader leaves with a display
  error instead of assuming the panel shows the controls. Ordinary notebook refreshes
  (`refresh_rect`, keyboard typing) are unchanged; the reader uses a separate reporting variant.
- The saved panel rows (one screen, 4.6 MB on the Scribe) exist only while controls are open.
- The reader loop polls every 2 ms while anything happens, and every 12 ms after a quiet second
  with empty input queues and the pen out of proximity. Previously it always polled every 2 ms.
  No thread or worker was added.

#### Tests

Host tests cover:
- stylesheet generation, and rendered evidence that each override wins over a publisher rule;
- margin ownership, and fixed layouts ignoring styles;
- table-of-contents resolution, nesting, external-link skipping, layout tracking and the spine
  fallback;
- in-place relayout keeping the exact position, an unconfirmed selection and a protected fallback;
- the coordinator refusing relayout until the position is durable, and failure reporting;
- the screen's jump, return and relayout flow, and immersive viewport and composition;
- FT.4A.1: displayed versus requested page; no acknowledgment of a page finished under a
  full-screen panel (and its later presentation); no relayout dispatch while suspended; a second
  relayout refused; relayout abandonment after persistent save failures; per-rectangle authority
  and collision handling of control refreshes; the bounded contents walk (depth, entries, visits);
- control hit-testing for every target, finger and pen zones, the scrubber, chapter bounds, the
  contents paging, the keypad bounds and settings apply or failure;
- the shared settings panel;
- the refresh and poll-pacing policies, and preference compatibility with records from earlier
  builds.

#### Not established

- No physical qualification of FT.4A yet: gesture comfort, partial-refresh ghosting on the panel,
  page-turn latency and memory were not measured on the device.
- Fonts are limited to MuPDF's built-in base-14 faces. There are no per-book settings.
- The bitmap UI font is ASCII plus a few symbols: titles with other characters show replacement
  boxes in the controls, status line and contents.
- A relayout of a very long book takes as long as opening it. The settings panel shows "Applying
  settings..." until the new page appears.

### Immersive PDF and comic reading (FT.4B)

FT.4B brings PDF and CBZ books to the immersive screen while keeping fixed-layout rendering
separate from EPUB reflow. It reuses the FT.4A controls, worker, coordinator, screen and display
code; there is no second reader. Every FT.4A.1 safeguard applies unchanged: per-rectangle
display-authority checks and collision handling, requested versus displayed page, presentation
acknowledgment, the full-screen modal barrier, suspension on sleep and wake, and position
persistence.

#### Design choices

- **The page may use the whole panel.** A fixed-layout page is centred in the full screen with
  no margins and no permanent bar. The one-line status ("title or PDF chapter", "page of total ·
  percent") is drawn only into blank space the page leaves below itself, never over it. Progress
  is always in the controls. *Alternative:* a reserved status footer, which shrinks every comic
  page for a line of text.
- **One framed render, bounded by the screen.** A `Frame` (fit, zoom step, crop, reading
  direction, window position) travels with each page request. `Book::render_page_framed` scales
  the page and draws only the visible window into a pixmap of at most the screen
  (`Device::from_pixmap` with a translated matrix), so zooming never allocates more than one
  screen. A plain frame (whole page, 100%, no crop) is exactly the earlier whole-page render.
  *Alternative:* rendering the whole zoomed page and panning over it, which at 300% fit-width
  needs tens of megabytes per page.
- **Zoom and pan as reading-order windows.** Zoom steps are 100, 150, 200 and 300% of the fitted
  size. A page larger than the screen is walked window by window with 10% overlap: along a row
  in the reading direction, then down. A turn at the last window opens the next page at its
  start, and a turn back at the first window opens the previous page at its end. FIT WIDTH is
  the same walk with one column. *Alternative:* free drag panning, which needs continuous
  partial refreshes that e-ink handles badly, and pinch zoom, which the single-finger gesture
  tracker does not provide.
- **Crop by thumbnail.** CROP renders the page once at a 240-pixel thumbnail, finds the rows and
  columns with at least 1% dark pixels, and frames that area. Crops that would keep less than a
  fifth of a side, or trim under about 2%, are ignored. The session remembers the crops of the
  last 16 pages. *Alternative:* MuPDF's bbox device, which reports a scanned page's whole image
  and so cannot crop scans.
- **Reading direction.** R TO L (manga) mirrors the page-turn zones, swipes and scrubber, and
  walks windows from the top right. Pages still advance in document order.
- **Conservative refreshes.** Every new page uses a full GC16 refresh, because partial updates of
  image-heavy pages ghost badly. Moving the window on the same page (zoom, pan, fit, crop) is
  partial, with a full refresh every fourth time.

#### Controls

The controls are those of FT.4A: BOOKS, the title and SETTINGS on top, and chapter and progress,
the scrubber, CHAPTER < and >, CONTENTS, GO TO and RETURN at the bottom. Contents and chapter
buttons use the PDF outline, now resolved for PDFs too. Comics have no outline, so those buttons
are disabled. Fixed layouts add a view row:

| Button | Effect | Remembered |
|---|---|---|
| FIT PAGE / FIT WIDTH | whole page, or width filling the screen | yes |
| `-`, zoom %, `+` | zoom out, back to 100%, zoom in | no (each book opens fitted) |
| CROP ON / OFF | crop blank margins | yes |
| L TO R / R TO L | reading direction | yes |
| INVERT ON / OFF (comics only) | the existing comic inversion | yes, same setting as before |

Changes apply at once, with the controls staying open. The page is requested again under them,
with acknowledgment and persistence as for any page. Remembered values are saved with the reading
preferences (new fields default to the previous behaviour, so earlier records load unchanged).
They are library-wide, not per book. INVERT is the same `invert_comics` setting as in SETTINGS,
so covers in Books follow it as before.

#### Positions

Reading positions remain whole pages (`FixedPage`). The window position and zoom are not saved:
a book reopens at its saved page, fitted, at the start of the page. A pan is a new request for
the same page; it is presented and acknowledged like any page. Its stale renders are discarded
by request identity, and a pan rendered under a full-screen panel is never presented.

#### Performance and memory

- Each render allocates at most one screen of gray pixels (4.6 MB on the Scribe), whatever the zoom.
  The described page is capped at 65,536 pixels per side to keep coordinates exact.
- No page cache: one render at a time, as before. The crop memory is 16 rectangles. A crop costs
  one thumbnail render per page the first time.
- No threads, workers or dependencies were added; the documents stay open for the whole session.

#### Tests

Host tests cover:
- windows matching the same region of a full render at the same scale (fit width, every zoom
  window, RTL start);
- the full-screen allocation at the deepest zoom, and plain frames equalling the old render;
- crop detection, refusals and the bounded crop memory;
- PDF outlines as contents, and EPUB ignoring framing;
- the reading-order walk (LTR, RTL, backward, clamping);
- the screen's walk with latest-intent taps, jumps to a page start, and backward turns to the
  previous page's end;
- the modal barrier and suspension during reframes, and that the saved position is the page;
- mirrored zones, swipes and scrubber, the view row's targets, bounds and painting;
- the fixed refresh policy;
- preference scoping and compatibility.

#### Not established

- No physical qualification: refresh quality of the full-refresh policy, tap comfort, render
  latency at 300% and crop accuracy on real scans were not measured on the device.
- Framing settings are library-wide; a manga and a western comic need the direction switched.
- Zoom levels are fixed steps. There is no pinch or drag panning, and no double-page spreads.
- Crop is per page, so consecutive cropped pages may differ slightly in scale.
- View-row labels are scaled to fit each button separately, so their sizes differ.

### Books library refinement (FT.4C)

FT.4C makes the Books library usable for a collection of hundreds of books. It reuses D.1's
discovery, the D.1B preview worker and cache, the D.3 settings panel and the Home screen's search
keyboard. The EPUB, PDF and CBZ readers are unchanged apart from reporting a finished session.

#### What the library shows

- **Top bar:** NOTEBOOKS (back to Home), SEARCH (or the applied search in quotes), SETTINGS.
- **Filter row:** ALL, EPUB, PDF, CBZ; the sort order (tap to cycle TITLE, READ, ADDED);
  REFRESH, or CLEAR while a search is applied.
- **CONTINUE READING:** a card for the most recently read book in the folder, with its cover,
  title, author and progress. It is hidden while searching and when there is no history.
- **Books:** five rows with the card, six without. Each shows the cover, the title, the author
  and format, and a progress bar with a percentage when progress is known.
- **Pager:** PREV, "page/pages · N BOOKS", NEXT. Swipes also page.
- **States:**
  - an empty folder says where books go;
  - a search or filter with no results says so;
  - a book that vanished since the list was read is refused with "That book is no longer in the
    Books folder." and the list is refreshed;
  - a book whose preview failed shows UNREADABLE on its placeholder;
  - a book whose preview succeeded without a cover shows NO COVER.

#### Design decisions

- **Reading activity is a separate, advisory record.**
  - What it is: `reading-activity-v1.json` in the reader root
    (`library/activity.rs`). Each entry holds the book's content identity (SHA-256 and length,
    the position store's key), the file stamp that identity was computed for, the last file
    name, the time it was read, and optional progress.
  - How the library uses it: it matches files by stamp, so entering the library only `stat`s
    files. Nothing is opened, hashed or rendered.
  - When it is written: once, after a clean close, best-effort. The position store and its
    anchors are untouched.
  - Limits: at most 512 books (least recently read dropped) and 256 KB, written atomically.
    Symlinks are refused.
  - *Alternative:* hashing every book on entry to look up the position store. That is too slow
    for hundreds of books, and the position store holds anchors, not percentages.
- **Progress is never invented.**
  - What is recorded: the page the reader saved, out of the page total under the layout the
    book was read in. For EPUB that is what the reader's own status line showed. It is never
    recomputed for another layout.
  - When nothing new is recorded:
    - the close did not confirm a durable save;
    - the position was a protected fallback;
    - no page was shown.

    In those cases the earlier value stands, or there is none.
  - When nothing is shown: a file whose stamp changed (rewritten, or renamed where the file
    system updates the change time) shows no progress until it is opened again. Opening it
    restores its position through the content-keyed store, as before.
- **Identity is content, not file name.** A renamed book keeps one entry, which moves to the new
  stamp when it is next read. File names are only for display.
- **Sorting uses metadata every book has.**
  - TITLE: the file name, case-insensitive, with numbers in natural order (Vol 2 before Vol 10).
    Embedded titles arrive lazily, so ordering by them would reshuffle the list while browsing.
  - READ: the activity record; unread books follow by title.
  - ADDED: the file's status-change time, which reflects when it arrived on the device.
- **Search.**
  - Matching: the query matches the file name and any known embedded title or author, all
    terms, case-insensitive.
  - How titles become known: while searching, the preview worker also answers "text-only"
    requests from the preview cache, reading our cache records and never a book. So titles of
    books previewed before become searchable; never-previewed books match by file name.
  - Input: the Home search keyboard (`TitleEditor`, `KeyboardLayout::docked`) is reused.
    Results update as you type, DONE keeps the search, CANCEL clears it.
- **Previews are keyed by file name.**
  - Matching: results carry the generation and the file name, not a list position. A result
    that arrives after sorting, filtering or paging lands on the same book, and a refresh
    rejects anything in flight.
  - Memory: at most 18 previews (the least recently used off-screen one goes first), plus the
    text of books seen this session.
  - Failures: a failed preview is remembered and not retried until REFRESH.
- **The preview cache holds the whole library.**
  - Size: one slot per book the library can admit (512, by a 16-bit path hash). Thumbnails are
    stored at the panel's 16 gray levels, one hex digit per pixel, about 36 KB per book
    instead of about 130 KB.
  - Compatibility: the schema moved to 2, so older records are ignored and overwritten in place
    (slots 0 to 63 keep their names).
  - Why: with 64 single-record slots a large library rendered most covers again on every visit.
- **Non-ASCII titles.**
  - Text the 5x7 bitmap font can show uses it, consistent with the rest of Ignite.
  - Other text uses the Source Sans 3 face already embedded for notebook text, rasterised by
    `fontdue` (`app/label.rs`). That covers Latin, Greek and Cyrillic; CJK and other scripts
    still show replacement marks.
  - No font file or dependency was added; the face is parsed once, on first use.
- **Quieter refreshes and idle loop.**
  - Refreshes: page and mode changes use a full refresh. Typing, filter and sort changes, and
    arriving covers use a partial one.
  - Polling: the library loop uses the reader's adaptive polling (2 ms while active, 12 ms after
    a quiet second) instead of a constant 2 ms.
  - No new thread: the preview worker is the D.1B worker, alive only while Books is open.

#### Tests

Host tests cover:
- activity records: round trip by stamp, identity across renames, progress kept when not
  re-saved, the size bound, corrupt and oversized files, and symlink refusal;
- the screen's reading record after a clean close, and none before a page is confirmed;
- format filters, every sort order, natural order, the CONTINUE READING card and progress
  from activity, and progress disappearing for a rewritten file;
- search through the docked keyboard, DONE and CANCEL, CLEAR, and titles learned from cached
  text;
- previews attached by name across sorting and paging, rejection after refresh, bounded memory,
  and unreadable books not retried;
- vanished books, the empty-folder state, thumbnail scaling and inversion;
- cache encoding at 16 levels, text-only lookups that never open books, and slot capacity;
- non-ASCII titles drawn inside their box, and ellipsis fitting.

#### Not established

- No physical qualification: library entry time with hundreds of books, preview cache behaviour
  on the Kindle file system, refresh quality and the TTF titles were not measured on the device.
- The device clock orders READ; a wrong clock orders recent books wrongly but changes no
  progress.
- Duplicate copies of the same content share one activity entry, so only the copy read most
  recently shows progress.
- Search covers embedded titles only for books previewed before; others match by file name.
- CJK and other scripts outside Source Sans 3 still show replacement marks.

### In-book links (FT.5A)

Found during personal acceptance: tapping a chapter link on a contents page (Project Gutenberg's
War & Peace has twelve pages of them) turned the page instead. EPUB pages now follow internal links.

- **Links win, taps stay.** On the reading page a tap (finger or pen) on a link jumps to its page,
  remembering the page left for RETURN like any contents jump. A tap within 24 px of a link
  follows the nearest one, for finger-sized taps on small text. Every other tap keeps the
  thirds: previous, controls, next. Swipes always turn pages. While the controls or a panel are
  open, links are inert. A link to the page already shown consumes the tap.
- **Only internal links.** Links to another page of the current layout are kept. Web addresses
  and links MuPDF cannot resolve are dropped, so a tap there turns the page as before. An unknown
  `#fragment` resolves to the start of its chapter (MuPDF's behaviour).
- **Collected with the render.** The worker reads the page's links (`Book::page_links`) right
  after rendering it and returns them in the page's pixels. At most 256 are kept per page, out of
  at most 1,024 examined, in reading order. A failure to read links shows the page without them.
  The screen keeps the links of the presented page mapped to the panel and offers them only while
  that page is the displayed one: not while suspended, during a relayout, or before the first page.
- **Reflowable only.** PDFs and comics have no link targets yet: zoom, crop and panning would need
  the frame's mapping, and their taps keep the FT.4B behaviour.
- **Fork fix.** The vendored `Page::links` iterator panicked when a destination could not be
  resolved; it now yields such links without a destination (see `vendor/README.md`).
- **Log.** `reader_link_followed from=<page> to=<page>`.

Tests: link resolution, order, scaling, relayout and dropping (engine); hit priority, slop,
nearest link, same-page taps, gestures, swipes and open controls (UI); placement on the panel and
lifetime with the displayed page (display). Checked against War & Peace on the host: every
contents line leads to its chapter.

### Physical baseline and follow-up (E.1 / E.1A)

The operator reported `E1_PHYSICAL_BASELINE_PASS` for a supervised first-generation
Kindle Scribe (firmware 5.18.6) experiment. The normal production-device preflight
remained blocked; this was an explicitly authorized exception using an isolated
mount namespace with a fail-closed write gate. The operator reported that the
production file manifest (1,753 files), launcher and application registration
matched before relaunch and that ordinary Ignite returned to Home. Private
backups and evidence remain off-device and outside the repository.

Reported measurements for the release-optimized comparison pair:

| Metric | Ordinary | Reader enabled |
| --- | ---: | ---: |
| Home RSS / PSS | 25.8 / 19.8 MB | 25.5 / 19.8 MB |
| Warm start to ready | 0.86–0.89 s | 0.87–0.88 s |
| Executable size | 8.6 MB | 14.6 MB |
| Books RSS | — | 29.5 MB |
| Reading process high-water RSS | — | 40.9 MB |

Reported page-turn latency was 360 ms for PDF, 360 ms for EPUB and 700 ms
for CBZ; 300 injected page turns, 15 opens and 17 returns to Books succeeded.
Memory grew about 0.8 MB over five cycles; thread and descriptor counts returned
to their starting values. Retained RSS after book close is not proof of a leak
or proof of its absence. No OOM, watchdog stop or refresh collision was reported.
Xorg retained passive framebuffer/input handles; exclusive hardware ownership
and physical finger behavior are not qualified by this experiment.

E.1A addresses the missing presentation-stage instrumentation and truncated
Home Books label. The existing `reader_presented page=N marker=M` log line
remains unchanged. An additional line, emitted only after a successful,
non-colliding refresh and unchanged observed display generation, has the form:

```text
reader_presentation_timing page=N marker=M render_us=R copy_us=C compose_us=P refresh_us=F
```

All durations are monotonic elapsed microseconds. Render measures
`ReaderSession::render_selected` (not just a native decoder), copy measures
the owned pixel allocation/copy, compose measures framebuffer composition,
and refresh measures the blocking full refresh call. These stages exclude
open/layout, request scheduling, worker-to-UI delivery, input handling,
and position acknowledgment/persistence; their sum is not end-to-end
page-turn latency. No timings are emitted for discarded or interrupted
presentations. The Books control retains its existing geometry and hit area;
its label uses scale 6 to fit without ellipsis.

The optional `IGNITE_READER_BUILD_APP_RELEASE=1` validator produces ordinary
and reader-enabled release artifacts with matched flags. E.1A normalizes the
output directory to an absolute path before invoking the verifier, additionally
checks the stripped ordinary executable against its inspectable counterpart,
and lists hashes for exactly the four current artifacts. It remains a
developer-only build path, not customer release packaging.

#### Idle CPU investigation (D5), not a runtime optimization

The operator reported about 28% CPU at notebook Home (including production)
and 7% in Books/reader. The notebook runtime's WouldBlock path sleeps 1 ms;
the nested reader/library loops sleep 2 ms. The outer runtime also repeatedly
checks display authority, control/job state, touch arbitration and input.
This is a source-level lead, not attribution of the measured CPU difference.

Before changing polling cadence or input behavior, capture matched, bounded
idle samples of ordinary and reader-enabled Home, Books and an open book
on the isolated device. Record CPU normalization (one core vs system-wide),
per-thread user/system CPU deltas, context-switch rates, runnable state and
available memory. Where supported, capture a short sampling profile with
symbols matching the exact binary; otherwise report profiling unavailable.
Separate the main runtime thread from input pumps, display watcher and
sync workers. Keep equivalent firmware, screen state, pen proximity,
touch activity, sync configuration and background workloads. Compare
repeated samples and preserve the raw evidence. Only then propose a targeted
change, with pen latency, touch arbitration, lifecycle and notebook
regression tests. E.1A does not alter the idle cadence.

#### E.1B.1 attribution and E.1B.2 trigger opt-in

The operator reported `E1B1_CPU_ATTRIBUTED` from three 60-second windows
per state on the isolated Kindle, again under an authorized production-device
exception rather than normal preflight approval. CPU values are normalized
to one logical CPU.

| State | Ignite CPU | Main thread | FUSE daemon (fsp) |
| --- | ---: | ---: | ---: |
| Ordinary Home | 28.1% | 23.2% | 29.0% |
| Reader-enabled Home | 28.3% | 23.5% | 29.1% |
| Reader-enabled notebook | 31.8% | 27.2% | 35.0% |
| Settled Books | 6.6% | 1.8% | 0.3% |
| PDF / EPUB | 6.8% | 2.0% | 0.3% |
| Ordinary Home, disposable tmpfs data | 15.9% | 11.8% | 0.3% |
| Production Home reference | 27.6% | 23.0% | 28.9% |

The reported Home trace contained 2,602 failed `fstatat64` calls per
second for absent developer trigger files (six per loop, ten in a notebook),
with two unsupported `statx` attempts per check. Moving disposable data
to tmpfs removed almost all FUSE daemon load without changing the binary.
The main thread accounted for almost all of the app CPU difference.
Home actually woke less frequently than Books; changing the 1 ms idle
sleep alone is not the first corrective action. Kernel symbols were
unavailable, so kernel attribution is at syscall level. Pen/touch pumps
accounted for approximately 4.8% CPU across states.

E.1B.2 disables both developer trigger-file probes by default, independently
of the reader feature, through an explicit runtime option:

```text
scribe-app --confirm-write --data-dir /absolute/disposable-library --enable-dev-triggers
```

Existing developer harnesses that use `.scribe-dev-*` files must opt in at
launch and should inspect/remove stale trigger files before enabling the
option. Without it, neither trigger lookup is invoked and trigger files
are not consumed or removed by this mechanism. The normal customer
launcher need not change. Existing trigger priorities and safe-point
eligibility are unchanged when explicitly enabled. This does not gate
ordinary product UI commands, synchronization, ink or display handling.

The reported post-removal CPU estimate (9–15% app CPU at Home, near-zero
FUSE overhead from trigger polling) is a hypothesis, not a measured
result. E.1B.3 must compare equivalent ordinary and reader-enabled Home
and notebook samples against the E.1B.1 baseline, verify no trigger-file
probes in a default trace, verify developer opt-in behavior on disposable
data, and check normal UI/input/lifecycle behavior and production restoration.
No polling cadence, input-pump, clock, or event-loop changes are included.
Investigate residual costs only after the isolated comparison.

The operator also recovered the earlier findings: D1 is hosted reader
launch incompatibility with `--display-events-stdin`; D2 is the production
preferences fallback when an isolated run omits `--device-dir`; D4 is
the QA SSH username (use `root@kindle` for this operator's device).
D1 and D2 require separate corrective work before supported reader
deployment; D4 is an operator configuration issue. The reported temporary
production RSS rise during sync catch-up also remains a separate
unqualified observation, not evidence of a reader memory regression.

#### E.1B.3 measured qualification and E.1B.4 input readiness

The operator reported E.1B.3 PASS under the supervised production-device
exception. The old build was rerun in the same session, and explicit
trigger opt-in on the new build reproduced the old CPU/FUSE cost.

| Metric | Before | After |
| --- | ---: | ---: |
| Ordinary Home app CPU | 28.1% | 7.1% |
| Notebook app CPU | 31.8% | 7.35% |
| fsp CPU | 29–35% | 0.28% |
| Home app + fsp CPU | 57% | 7.4% |
| System context switches/s | 15,100 | 5,000 |
| Books/PDF/EPUB app CPU | ~6.7% | unchanged |

Default mode made zero trigger-file probes, even with all ten files
present; opt-in retained one-shot, priority and idle-only behavior.
Injected notebook, ink persistence, undo, eraser, touch suppression,
reader position restore and shutdown regressions passed. Reported pen
latency was unchanged (30 ms typical, 50 ms p95). Production was restored
with data unchanged. Physical gestures and sleep/wake remain unqualified.
The reported production RSS of 131 MB after three hours is a separate
memory investigation.

The residual Home load was attributed to input pumps (4.0 CPU points)
and the main runtime loop (3.1 points, roughly one third clock reads).
Consequently input readiness precedes main-loop scheduling work.

E.1B.4 keeps the evdev sources nonblocking and drains their buffered
records and kernel queue as before. Only after WouldBlock do Linux
input pumps wait for descriptor readiness via poll(2), with a bounded
100 ms timeout to recheck the existing shutdown flag. A readable
descriptor wakes the wait immediately, not after the timeout. EINTR
returns to the pump loop; terminal poll errors flow through the existing
error/end-of-stream paths. Pen wait failure invalidates proximity.
Generic stylus sources retain the prior 1 ms fallback wait. No change
to decoder, FIFO ordering, touch observation versus pen grab ownership,
main-loop cadence, display authority, or persistence is intended.

Host tests cover idle timeout, readiness after input, non-consuming
readiness and invalid descriptor failure, plus stylus pump readiness
failure. The new timeout limits idle wait, not total join duration
under a busy source or scheduler stall. Host CI is not physical evidence.

Next: repeat matched E.1B.3 measurements on the new binaries, record
per-pump CPU and idle read/poll syscall counts, verify FIFO delivery,
pen proximity including silent exit, gap recovery, touch arbitration,
shutdown without input, and input dispatch latency. Exercise device
loss/error using a safe disposable host fixture, not by interfering
with production Kindle devices. Verify actual pen/touch and suspend/
resume where possible; do not claim these passed from injected input.
Only then decide whether event-driven main-loop scheduling or clock
consolidation is worthwhile.

#### E.1B.5 measured qualification and E.1B.6 idle clock consolidation

The operator reported `E1B5_OPTIMIZATION_PASS` under the supervised
production-device exception. Three 60-second windows per state were
compared, with the old binary rerun in the same session. CPU is
normalized to one logical CPU.

| State | App CPU before | App CPU after | Input pumps after |
| --- | ---: | ---: | ---: |
| Ordinary Home | 7.13% | 3.73% | 0.17% combined |
| Reader-enabled Home | 7.19% | 3.69% | 0.17% combined |
| Notebook | 7.35% | 3.81% | 0.18% combined |
| Books/PDF/EPUB | 6.5–6.9% | 5.0–5.5% | 0.27–0.28% combined |

The reported fsp CPU was 0.32%, context switches and interrupts roughly
halved, and memory was unchanged. All three provisional CPU targets
were met. Idle pumps performed approximately 20 syscalls/s each,
with poll timeouts 100.2 ms apart. Typical pen delivery to the pump
improved from 0.65 ms to 0.17 ms; worst observed delivery improved from
2.6 ms to 1.0 ms. Injected pen, eraser, ordering, persistence, palm
arbitration, silent proximity exit, reader and backlog checks passed.
Injected pen contact-to-first-screen-change p95 was 50 ms versus 51 ms.
Artificial extreme bursts overflowed the kernel queue on both builds;
stroke cancellation was clean. This does not establish physical input
or suspend/resume qualification. D1 remains a deployment blocker.

Shutdown was safe, without input, and took 0.30–0.36 s versus 0.17 s
before. The bounded pump wait is retained. Production was restored
with an identical 1,835-file manifest. The operator reported deletion
of redundant interim evidence copies; complete verified device logs
were retained, but the evidence handling rule was violated and the
report records the incident.

The remaining Home cost is primarily the runtime loop, with estimated
clock-read cost of 1.5–2.0 CPU points. The Books/reader main thread
unexpectedly increased from about 1.9% to 5.2%; CPU frequency and
idle-state changes are a hypothesis, not established attribution.

E.1B.6 makes three limited changes in the ordinary runtime:

- Skip the launch diagnostics clock once the one-shot statistics
  record has been emitted.
- Skip inbound quiet-time and apply timing checks when sync is not
  configured. Preserve the existing sync-enabled guard, readiness,
  apply start/end measurement and materialization behavior.
- Reuse the proximity sample for the subsequent touch timer tick
  only when the touch queue produced no item. After any dequeued
  item, take a fresh timestamp. Existing input-event, display,
  persistence and active-operation timestamps remain fresh.

This does not cache time across an input drain or a blocking
operation, change clock domains, alter polling cadence, introduce
new synchronization, or modify reader-loop scheduling. The effect
in a sync-enabled production configuration may be smaller than in
an isolated no-sync run.

E.1B.7 must compare the previous and new release builds under
matched conditions, including disposable sync-off and sync-enabled
configurations where feasible. Measure per-thread CPU, actual
clock syscall counts, dispatch latency, context switches and
read-only CPU frequency/idle-state statistics where available.
Verify touch timers, stationary long press, pen quiet windows,
inbound sync quiet-time and apply timing, reader handoff, and safe
shutdown. Do not infer battery runtime directly from CPU percentages
or claim physical pen/touch or sleep/wake passed from injection.
Determine the next optimization from the measured residual cost.

Existing production memory readings (121–131 MB plateau, variable
startup and approximately 55 MB allocation) are a separate lead,
not a confirmed leak or reader regression. No additional production
memory tests were performed in E.1B.5.

#### E.1B.7 qualification of the v0.9.25 source candidate

The operator reported `E1B7_QUALIFICATION_PASS` for source candidate
`1989504` (still versioned 0.9.24 at the time) under the supervised
production-device exception. The candidate was not installed over production.
The 77551a7 baseline was rerun in the same session; its results reproduced
E.1B.5 within 0.02 CPU points. The values below are means of three 60-second
idle windows, normalized to one logical CPU.

| State | 77551a7 | 1989504 | Change |
| --- | ---: | ---: | ---: |
| Ordinary Home | 3.73% | 3.19% | −15% |
| Ordinary Home, official customer binary | — | 3.19% | — |
| Reader-enabled Home | 3.69% | 3.16% | −14% |
| Notebook | 3.81% | 3.25% | −15% |
| Books / PDF / EPUB | 5.00 / 5.46 / 5.47% | 4.98 / 5.48 / 5.41% | unchanged |
| Ordinary Home, sync enabled | 4.03% | 3.83% | −5% |

fsp stayed at 0.2–0.4%. RSS, PSS and thread counts were unchanged.

Clock reads were measured on the main thread. Each read on this kernel costs
two syscalls: `clock_gettime64` fails with ENOSYS, then `clock_gettime` runs.

| State | Reads per loop before | after | App syscalls/s before → after |
| --- | ---: | ---: | ---: |
| Home | 5 | 1 | 9,236 → 2,631 |
| Notebook | 6 | 2 | 10,812 → 4,331 |
| Home, sync enabled | 5 | 3 | 9,242 → 6,033 |
| Books / PDF / EPUB | 2 | 2 | ≈1,935 (unchanged) |

The sync-enabled runs used a disposable development ledger and token
(developer `config.json`, so pairing and discovery were not exercised).
The operator reported:

- Outbound capture, upload and acknowledgement worked.
- A remote stroke from a second disposable replica was staged while the pen
  hovered, held, and applied 1.56 s after proximity exit (the quiet window is
  1.5 s). With no pen present, it was applied 70 ms after staging.
- Strokes persisted across relaunch and matched the server snapshot.
- Without `--sync-dir`, the inbound quiet-time check no longer runs.

Injected tests on the official customer binary passed:

- ordering, rapid strokes, eraser, undo and side-button navigation;
- silent proximity exit, finger after withdrawal, hover and palm arbitration;
- chrome auto-hide at 3,000 ms;
- stationary long press: 600 ms and 1,000 ms holds entered lasso, a 300 ms
  hold remained a tap.

There were 52 durable strokes. Pen contact-to-first-framebuffer-change was
40/50 ms (p50/p95), against 40/51 ms on 77551a7. Pump delivery and
Down-to-display timings were equivalent.

In an operator-assisted physical session on the customer binary, the operator
reported that all ten pen and touch steps behaved as expected, and a repeated
finger-after-withdrawal step confirmed the 700 ms window and toolbar timer.
The app recorded 27/27 durable strokes, including fast scribbling, with no
input-stream gaps. One unexplained 9 ms finger contact before pen arrival
produced no action, consistent with palm reclassification but unconfirmed.

The Books/reader main-thread increase observed in E.1B.5 was attributed with
read-only cpuidle and cpufreq data. The governor is `ondemand` (600 MHz–2 GHz);
the idle states are WFI, mcdi-cpu, mcdi-cluster and dpidle.

| PDF idle | ae7b54c | 77551a7 / 1989504 |
| --- | ---: | ---: |
| App (main) CPU | 6.69% (1.94%) | 5.44–5.48% (5.17–5.20%) |
| dpidle residency | 1% | 38–39% |
| WFI residency | 49% | 5% |
| Interrupts/s | 2,392 | 879–888 |
| Frequency median | 1,702 MHz | 1,588 MHz |

Without 1–2 ms pump wakeups, CPUs reach the deepest idle state between the
reader loop's ~389 wakeups/s, and each wakeup bears the exit and cold-cache
cost. Frequency differences (≈4% mean) do not explain the increase. Total app
CPU and interrupts still fell. This is residency attribution, not an energy
measurement.

Lifecycle results are reported separately because they qualify different
things:

- **Harness:** passed on the customer binary and matched 77551a7. A lifecycle
  harness drove the app side of the hosted protocol through
  `--display-events-stdin` from a private FIFO; no system events were sent.
  Invalidate drew the sleep screen and made pen input inert, restore
  re-presented the UI, and host EOF ended the session cleanly in 0.26 s with
  the grab released. This does not qualify genuine Kindle suspend/resume.
- **Production sleep/wake:** an attempt on the installed v0.9.24 was
  `NOT_OBSERVED`, because powerd never entered the screensaver.
- **Customer lifecycle host:** the `scribe-lifecycle` binary is
  byte-identical to the v0.9.24 host, and all display-event additions since
  v0.9.24 are behind the `reader` feature.
- **Genuine suspend/resume of the new version:** remains unqualified until
  checked immediately after a supervised OTA, with rollback available.

Shutdown was safe in every run: 0.20–0.35 s without sync, and 0.45–0.54 s
with sync enabled. The operator reported that production was restored with
an identical 1,835-file manifest and the unchanged v0.9.24 executable. The
production memory plateau remains a separate investigation and was not
retested.

Evidence handling had limitations. The raw 1 Hz power-state samples from the
production sleep attempt were deleted on the device after only a summary was
retained, and E.1B.5 interim copies were deleted earlier. The conclusions do
not depend on them, but the evidence rule was again not met.

The official customer build contains no MuPDF or reader-engine symbols. Its
package contains no reader components, and `validate_stage.py` passes.

The E.1A fixes from PR #48 are implemented in source:

- **D3:** `reader_presentation_timing` lines appeared on hardware in E.1B.3
  through E.1B.7, for example render 16–32 ms, compose about 4.5 ms and
  refresh about 369 ms.
- **D6:** the scale-6 Books label rendered untruncated in a device
  framebuffer capture.

Neither has been physically qualified by an operator.

Experimental reader blockers remain:

- D1: the standalone reader requires the Amazon GUI to be stopped, so there
  is no hosted lifecycle or sleep/wake path.
- Physical qualification of reader navigation, D3 and D6.
- Reader-state idle cost (≈5% at about 389 loop wakeups/s).
- The MuPDF distribution and licensing items listed under Remaining
  limitations.

The reader stays disabled in customer builds.

#### Post-v0.9.25 reader integration: isolation prerequisite and hosted lifecycle

The ordinary v0.9.25 release excludes the reader. Resume experimental
reader work without changing the customer launch path.

The first prerequisite is QA preferences isolation (physical finding D2).
The notebook runtime also runs during an experimental reader session.
Its replica-local preferences resolve to the sync directory if configured,
then the device directory, otherwise the production app state directory.
Reader display startup now requires an explicit, existing absolute
`--device-dir` distinct from notebook data and protected production
roots. If configured, the sync directory must also exist, be absolute
and separate from those roots and the device directory. Existing
ReaderPaths validation rejects overlap with the reader root. Directory
symlinks are refused by the existing directory validator. Prepare trusted
disposable directories before launch. This prevents the known default
preferences fallback; it is not a replacement for supervised device
isolation and does not establish safety against concurrent directory
replacement or arbitrary contents of caller-owned directories. Ordinary
non-reader startup and the read-only reader lifecycle check are unchanged.

The next integration prerequisite is the hosted lifecycle (physical
finding D1). The existing lifecycle host relays invalidation and restore
lines over stdin; EOF requests child shutdown. Subscription failures
are currently logged but nonfatal for ordinary notebook mode. A live
stdin pipe is therefore insufficient proof that both powerd subscriptions
succeeded, or that the panel is awake. Do not enable hosted reader entry
by simply removing the standalone restriction.

Plan the hosted reader contract in small independently tested slices:
explicit monitoring readiness and initial display state from the host,
ordered generation and liveness through relay retargeting and EOF,
then opt-in hosted reader admission and safe ownership handoff. Unknown
initial state or missing subscription authority must refuse reader
entry. Retain ordinary notebook behavior and avoid a second framebuffer
owner or input grab. Verify suspension during open/render/save, invalidation
during refresh, wake restoration, host loss, input draining and shutdown
in a host harness before supervised physical testing. Do not equate a
harness pass with genuine Kindle suspend/resume. Reader remains off in
customer builds; no public enablement until physical and distribution
gates are satisfied.

##### E.2A: experimental hosted display-monitor contract

The lifecycle host accepts an explicit `--experimental-display-monitor`
option in host mode, before the child argument delimiter. Ordinary host
launches do not emit the new snapshot. This option does not enable
hosted reader entry, change customer packaging or start another watcher.

After attempting both powerd subscriptions the host records whether both
succeeded. A new child receives exactly one newline-terminated snapshot
before any subsequent relayed display event:

| Relay snapshot | Interpretation |
| --- | --- |
| `display-monitor-v1 ready unknown` | Both subscriptions succeeded; no proven display transition observed |
| `display-monitor-v1 ready awake` | Both succeeded; last observed transition was restore |
| `display-monitor-v1 ready asleep` | Both succeeded; last observed transition was invalidate |
| `display-monitor-v1 unavailable unknown` | At least one subscription failed |

Initial state is unknown rather than assuming an awake panel. Events
observed after subscription setup are retained even without a child.
The existing child-supervisor lock serializes snapshot delivery with
event relay and child replacement. The two existing event lines and
ordinary notebook counters remain compatible with older peers.

The reader-feature child records a separate hosted observation containing
monitor status, display state and a monotonic generation. Missing,
unsupported, malformed or duplicate snapshots cannot authorize reader
entry; legacy events alone cannot establish monitoring readiness.
Only a valid ready snapshot and an observed awake state satisfy the
new readiness predicate. Subsequent invalidate/restore transitions
advance the generation, including multiple transitions between polls.
In-process relay retargeting transfers the current observation and
revokes the previous session's observation. EOF/read error revokes
authority and requests the existing hosted shutdown; a truncated line
cannot establish authority.

This is a setup-readiness and observed-state contract, not a proof
that the powerd provider remains healthy indefinitely. A successful
subscription and an open pipe do not detect silent loss of callbacks,
and no unverified power-state property or value is treated as initial
awake evidence. A host with no observed transition remains unknown
until a proven restore/invalidate arrives. Before enabling hosted
reader admission, review provider-loss detection, initial-state
acquisition and the handoff with the existing notebook display
authority; verify them against real Kindle lifecycle behavior.
The existing standalone reader observation and hosted reader
restriction remain unchanged.

Host tests cover subscription failure combinations, initial unknown
state, proven transitions, malformed/duplicate/legacy snapshots,
incomplete framing, generation changes, retargeting and EOF.
The snapshot delivery path and actual Kindle powerd subscription
semantics still require integrated harness and supervised device
qualification. No physical qualification is claimed by this slice.

##### E.2B.1: source-bound reader authority and handoff checks

The reader display loops now select a display observation source explicitly
and pass that same source through nested book sessions and the return to
Home. An observation carries its source identity, generation, awake state
and watcher status. A presentation or action remains eligible only while
the original observation is awake, monitored, equal to a freshly sampled
observation from the same source, and shutdown has not been requested.

The hosted adapter maps the E.2A monitor state into this common observation
without consulting the standalone watcher. Unknown, asleep, unavailable
or lost monitoring cannot authorize a presentation. The adapter represents
observed relay readiness only; it does not establish ongoing provider
health or initial display authority. The runtime still explicitly selects
the standalone source, and the existing refusal of hosted reader launch
options remains in force.

The following boundaries now revalidate the observation:

- Pen-up and touch actions in the page reader.
- Deferred Books actions after a preview worker settles.
- Books composition, refresh submission and refresh completion.
- Preview scheduling and Books navigation or preferences actions.
- Return to Home before presentation, after presentation and after draining
  the existing input queues.

After a nested reader returns, Books resamples on a fresh iteration rather
than composing using the observation from before the book was opened.
Existing disarmed/idle controller checks, position acknowledgement rules,
input drain bounds, touch barriers and ownership of framebuffer and input
devices are retained. An already-requested stop returns before starting
new reader/library work.

These comparisons narrow stale-observation windows; they are not atomic
exclusion against the system acquiring the panel between a check and a
framebuffer write or ioctl. A real hosted handoff still needs the initial
state, monitor-health and notebook display-authority contract described
in E.2A, including handling invalidate/restore races and provider loss.
Do not lift the hosted launch restriction based on the adapter alone.

Host regression coverage checks source separation, unknown and asleep
states, shutdown, loss of authority, and an invalidate/restore cycle
between observations even when the final state is again awake.
Integrated harness and physical regression checks remain required.

Next, obtain narrowly scoped, read-only device evidence about the initial
powerd state and available provider-loss indications; observe actual
sleep/wake event ordering in an explicitly authorized session. Do not guess
property values or infer successful monitoring merely from a live host
pipe. Use that evidence for E.2B.2 hosted admission, then qualify ownership
handoff and lifecycle on hardware in E.2C. Keep the experimental device
directory protections and the ordinary release feature gate intact.

E.2 must requalify the changed binary and visual/latency behavior on hardware.
E.4 retains the physical gesture gate and E.6 the extended memory/lifecycle
soak. The reader remains off by default.

##### E.2B.2: hosted Books admission (private developer build)

This slice uses the E.2B.2a device evidence. It applies on FW 5.18.6:
- powerd exposes a readable string `state` with the values `active`, `screenSaver`, `readyToSuspend`, `suspended` and `activeCoveron`;
- `state` becomes `active` before `exitingScreenSaver` is delivered.

**Lifecycle host** (only with `--experimental-display-monitor`):
- Installs the monitor *before* subscribing, so a transition delivered between subscription and the property read is observed, not lost.
- After both powerd subscriptions succeed, it reads `com.lab126.powerd state` once via `LipcGetStringProperty`.
  - Only `active` seeds `awake`.
  - `screenSaver`, `readyToSuspend` and `suspended` seed `asleep`.
  - Anything else stays `unknown`: `activeCoveron`, an unexpected value, a failed read, or a library without the optional symbols.
- A transition observed before the seed wins, and later events override the seed.
- Missing subscription authority is never upgraded by the property read.
- The seed is taken under the child-supervisor lock, which orders it with relay and snapshot delivery.
- Ordinary launches without the option are unchanged.

**Child** (`reader` feature only):
- Accepts `--reader-display-library` in hosted (`--display-events-stdin`) mode and selects the hosted observation source.
- The direct-book diagnostic remains standalone-only.
- Books entry is refused (`books_refused`) unless the observation is monitored and awake. Loss or invalidation after entry keeps the existing fatal or interrupt behaviour.
- Hosted mode is the installed app, so the standalone D2 rule does not apply to its own `--device-dir`/`--sync-dir`. That rule requires disposable state separate from production.
- The reader root is still validated against notebook data and every protected application root.
- If the reader root is missing or unusable in hosted mode, the session starts **without Books** (`reader_library_unavailable`) rather than refusing notebooks.
- Ordinary builds still reject every reader option.

**Not established:**
- No provider-loss detection: a powerd restart is not observed, as before.
- No atomic exclusion between an authority check and a framebuffer write.
- Sustained-use, memory and hibernation qualification of the hosted reader (see the physical
  record below for what was checked).

**Private build:**
- `tools/reader-private/build-private.sh` wraps the unmodified official packager with:
  - a reader-enabled release `scribe-app`, from the validator's `IGNITE_READER_BUILD_APP_RELEASE=1` path;
  - the customer-build `scribe-lifecycle`;
  - a host script derived from the customer script by inserting only the two opt-in options.
- The result is a normal recoverable install with LKG retention, pending-health qualification and an untouched notebook tree.
- It is developer-only, never published, and customer packaging is unchanged. `check_reader_isolation.sh` remains in force.
- The reproducible build procedure is in [`tools/reader-private/README.md`](../tools/reader-private/README.md).
  `build-private.sh` refuses a reader app older than any `scribe-app` source file (it previously
  checked only `runtime.rs`, which let an unrelated edit go unnoticed).

##### Comic inversion for a system-inverted panel (FT.3)

On the FT.3 device, Kindle Dark Mode inverts the whole panel after Ignite writes the framebuffer.
A framebuffer capture showed Ignite's own pixels correct (black text on white, comic captions
white) while the panel showed their negative. Text-only content reads as an ordinary dark mode,
but comic artwork appears as a photographic negative. Ignite cannot read or change that system
setting, so the reader offers an explicit, user-controlled compensation:

- `ReadingPreferences::invert_comics` (default off; `#[serde(default)]`, so records written before
  it existed still load with it off, and the record version stays 1).
- SETTINGS shows an INVERT COMICS OFF/ON toggle in row 4; Apply persists it with the other values.
- `for_book` applies it to `.cbz` only: EPUB and PDF are never inverted.
- `Viewport::with_inverted_pages` inverts only the rendered page pixels during composition; the
  reader bar and the rest of the screen are unchanged. CBZ cover thumbnails in Books follow the
  committed setting.
- The panel waveform and refresh flags are unchanged (GC16, flags 0).

Host tests cover defaults, legacy-record loading, CBZ-only application, the toggle hit target and
Apply, negative page composition with untouched chrome, and inverted thumbnails.

##### Physical record (FT.1–FT.3, one Kindle Scribe, FW 5.18.6, 2026-12-05)

Completed (operator-supervised, log- and framebuffer-confirmed):
- Off-device backup of notebook data and app state, verified against the reference tree hash.
- v0.9.25 health qualification through an ordinary session, then `0.9.25-reader.1` installed over
  SSH: `install_ok`, notebook data untouched, v0.9.25 retained as `previous-release`.
- First hosted launch started under the screensaver: the host logged
  `display_monitor_initial power_state=screenSaver` and `display-monitor-v1 ready asleep`; on wake
  the child restored Home. Exit via Home committed the pending-health record
  (`qualify_committed pending_health_retired`).
- Books discovered six user files (EPUB, and CBZ up to 955 MB, mixed-case extensions). EPUB and CBZ
  opened, paginated and turned pages; positions saved (`reader_save status=Saved`). CBZ page turns
  measured 0.59–0.87 s render plus about 0.37 s GC16 refresh.
- The Dark Mode inversion above was diagnosed from a framebuffer capture; `0.9.25-reader.2`
  (comic inversion) was installed: `install_ok`, installed `scribe-app` hash matches the build.

Deferred (not yet observed or reported; not passed):
- `0.9.25-reader.2` health qualification session and physical confirmation of the toggle.
- PDF on the device (no PDF was loaded), font-size change and reopen, position restore after
  relaunch, Books↔Notebooks round trip with a stroke, sleep/wake while reading, and Exit from the
  reader.
- Deferred findings F-1 (first finger tap after wake may be dropped), F-2 (suspected pen-proximity
  suppression) and F-3 (stuck "Opening" tile after an interrupted launch).
- USB resilience (U1, on `feat/u1-runtime-residency`): close Ignite before USB data connections.
- Benchmarks, hibernation cycles and soak: out of scope for the private build.

### Document identity ownership

`Book::open_path_identified(path, known)` binds the identity while opening. The existing path
checks already open one read-only handle and compare its device, inode, length and modification
and change times with the path before and after MuPDF opens the file. The identity is hashed from
that same handle, after the signature check and before MuPDF opens the path, and the handle is
compared with its original metadata again after hashing. The resulting guarantees:

- **Replacement before or during opening** (rename over the path, a write, truncation) changes the
  inode or timestamps and fails the open. A file replaced after opening does not affect the open
  `Book`: on Linux MuPDF keeps reading the inode it opened, which is the one that was hashed.
- **Concurrent in-place writes** after the final check remain possible, as already documented for
  the path policy. They can make MuPDF read bytes other than the hashed ones. Storage that needs a
  stronger guarantee must give the reader an immutable file.
- **Reopening** always produces a fresh identity. Nothing is carried over from an earlier `Book`.
- **Avoiding repeated hashing:** `Book::known_identity()` returns the identity together with the
  file's `FileStamp` (device, inode, length, modification and change times). A later open that
  receives this `KnownIdentity` skips hashing only if the newly opened handle has exactly the same
  stamp. Otherwise it hashes again. That shortcut trusts the filesystem to change the stamp
  whenever content changes. A stamp whose change time is less than 3 seconds old when it is read is
  never offered for reuse, because a rewrite within the same timestamp tick (coarse kernel clocks,
  2-second FAT times) might not change it; the next open simply hashes again. Clock changes on the
  device and filesystems with unstable inode numbers can only cause extra hashing, except for the
  theoretical case of a same-length rewrite landing on an identical earlier timestamp.
  Non-Unix hosts have no stamp and always hash.
- `Book::open_path` and `Book::open_bytes` have no identity. `save_position` fails for them and
  `restore` returns `Rejected(DocumentUnidentified)`.

Hashing reads the whole file once per uncached open in 64 KiB blocks (constant memory). On the
Dragonfly host SHA-256 (the `sha2` crate as configured) hashed 64 MiB in 0.32 s, about 200 MiB/s.
The Kindle's ARMv7 CPU will be slower, so a large book may take seconds to hash; device throughput
must be measured before deciding when the reader hashes, and stamp reuse is what keeps reopening
cheap.

### Restoration policy

`Book::restore(saved)` returns:

| Outcome | When | Position |
|---|---|---|
| `Exact { page, position }` | Same identity and text model, and the context is at the stored offset. Also a chapter start (offset 0, empty context) under any text model, and a fixed page in range. | The saved record, unchanged. |
| `Relocated { page, position }` | The offset is untrusted (another text model) or did not hold, and the context (at least 12 units) occurs exactly once in the chapter. | A corrected record (current text model and offset) that restores exactly. |
| `Fallback { page, target, cause }` | The content could not be placed. `cause` is `Ambiguous { candidates }` or `Stale(reason)`; `target` is the chapter start, or the document start when the chapter is missing or a fixed page is out of range. | None. |
| `Rejected(reason)` | Unknown record format, no identity, a different identity, a fixed-page record for a reflowable document (or the reverse), or a malformed anchor. | None, and no page. |

`Restore::restored()` returns `Some((page, position))` only for `Exact` and `Relocated`. That is
the only way a restore yields a position, so a fallback page cannot be stored as the reading
position or used as an annotation anchor without the caller explicitly anchoring a page. A caller
that falls back should keep the saved record until the user navigates, and should not autosave the
fallback page as if it were the restored location.

A different document fails closed even when its text would relocate cleanly. Migrating positions
between editions is a separate, explicit future operation. Repeated text is never resolved by
proximity: more than one match is `Ambiguous`.

### Cost and execution model

No operation caches text. Costs per call:

| Operation | Work |
|---|---|
| `layout`, then the first page count | MuPDF parses and lays out every chapter once per layout (cached in its accelerator). |
| `save_position(page)` (EPUB) | Text of the chapter's pages up to `page`, plus following pages until 32 units are collected. |
| `restore`: `Exact` | Text of the chapter's pages up to the anchor's page. |
| `restore`: `Relocated` and every unresolved `Fallback` | Text of the whole chapter. |
| `restore`: `Rejected`, missing chapter, fixed layout | No text extraction. |
| `open_path_identified` without a reusable stamp | One SHA-256 pass over the file. |

Host measurements (release build, Dragonfly, C.1.2 run): about 0.55–0.65 ms per page of extraction
up to 348-page chapters and 0.95 ms per page at 1,392 pages (an earlier C.1.1 run measured
0.7–1.5 ms per page), with no measurable memory above the laid-out document.
Raw output and configuration are preserved in
`~/ignite-qa-evidence/c1.2-anchor-benchmark-*` on the measurement host.

A `Book` is not `Send`: MuPDF state belongs to the thread that created it. The future UI should
therefore:

1. Own each `Book` on one dedicated reader thread, created there, that performs layout, rendering,
   `save_position` and `restore`. The UI thread sends requests over a channel and receives results
   tagged with a request generation, discarding replies older than the current page or layout.
2. Keep pen input, stroke capture and panel refresh off that thread so they never wait for MuPDF.
   Strokes are buffered with their page and attached to an anchor when the reader thread delivers
   one.
3. On open, render a placeholder (or the last rendered page image) while `restore` runs, then render
   the restored page. A `Fallback` is shown as such.
4. Debounce `save_position` after page turns. It runs on the reader thread after the visible page is
   rendered, never before it.
5. Before any of this ships, add cooperative cancellation between pages to the chapter loops (they
   already proceed one page at a time) so a superseded restore stops early; and measure whole-chapter
   extraction on the device.

### Bounds

Stored fields are validated before any document work: the context is limited by byte length
before it is decoded, then to 32 units of the allowed set, and the text-model identifier to 64
bytes without control characters. Resolution streams the chapter one page at a time, using memory
for one page's units plus a 32-unit window and a page-start table. Time is proportional to the pages
read. The chapter's length is a property of the document, not of the record.

### Limitations

- Offsets depend on MuPDF's text extraction. `TEXT_MODEL` names the unit rules and the MuPDF
  release; changing either must change it, which turns exact restores into context relocation.
- Chapters are identified by spine index only. Within one document identity that is stable; chapter
  file names would only matter for edition migration, and need an EPUB package reader.
- Anchors are page starts. A page without units anchors to the next unit in its chapter, and
  restores to the page that unit is on.
- Context matching is per chapter. Text repeated within a chapter can only be restored exactly
  through a trusted offset.
- Canonically equivalent spellings (NFC and NFD) are different content. This only matters across
  documents, which are rejected anyway.
- Right-to-left text was observed in logical order and layout-invariant for the tested fixture only.
- Stamp-based identity reuse depends on the filesystem; the Kindle user-storage filesystem's
  timestamp and inode behaviour has not been characterised.
- Kindle runtime cost (extraction and hashing) is not measured.

## ARM ELF compatibility checks

`tools/ci/verify_reader_armv7_elf.py` reuses the release ELF parser in `tools/qa/elf.py` and the
cross-toolchain's `readelf`, `objdump`, and `nm`. It fails unless all of the following hold:

- the executable is little-endian ELF32 for ARM with the hard-float EABI flag and VFP-register
  calling convention;
- the interpreter is `/lib/ld-linux-armhf.so.3`;
- every `DT_NEEDED` library resolves in the ARM sysroot and is itself ELF32 ARM hard-float;
- the reader test introduces no shared-library dependency beyond the equivalent reader-disabled
  test harness built with the same profile and features; the separate ordinary application remains
  the feature-isolation artifact;
- the reader test introduces no higher GLIBC requirement than the reader-disabled test baseline;
  the verifier also reports the maximum for the ordinary application and both test harnesses;
- the linked file contains the reader rendering test and defined MuPDF `fz_*` symbols;
- the linked file excludes the CVE-2026-7233 CFF subsetting routine and symbols from disabled
  MuJS, Brotli, cmark-gfm, Tesseract and zxing-cpp components; and
- every native archive/object in the ARM Cargo build, including MuPDF's libraries, reports
  `elf32-littlearm`, preventing host objects from passing unnoticed.

The measured maximum is `GLIBC_2.30` for all three artifacts. This is build-comparison evidence,
not a universal Kindle runtime policy. Dropbear's `GLIBC_2.28` pin describes that specific binary
and is not used as a `scribe-app` ceiling. Device-runtime compatibility remains explicitly
unqualified until a dedicated requirement is established from supported Kindle hardware.

The script also links an ordinary ARM `scribe-app` with only the official
`scribe-app/restore_from_server` feature and requires its target output and symbol table to remain
free of MuPDF and the reader module. Validation outputs live outside the customer release target
and are never packaged or uploaded as customer artifacts.

## Validation record

The initial Phase 1B.2 Windows-local validation on 2026-11-19 was incomplete:

- the source is pinned to MuPDF 1.28.6 commit
  `da5f5eb890d7b3fb76903160b5f7f48ba1301492` with all recursive third-party revisions;
- the deterministic font fallback, store-lifetime and CVE-2026-112036 patches matched their
  expected source exactly once;
- the ordinary `scribe-app` library suite passed outside the restricted sandbox: 1,583 passed and
  29 explicitly ignored, with no reader feature enabled;
- host and ARM dependency-graph isolation passed in both directions, including the release and
  packaging activation scan;
- the Python validator suite passed, including negative cases for a linked CFF-subsetting routine
  and disabled optional-component symbols;
- the Windows native build then stopped with Visual Studio error
  `C1902 Program database manager mismatch`, before any reader test could execute; and
- Docker Desktop was unavailable and WSL enumeration timed out, so Linux host tests, peak RSS and
  the complete ARMv7 link and inspection did not run.

Those Windows-local results alone were not sufficient. The subsequent 2026-11-19 pinned-container
run on Dragonfly against `feat/reader-mupdf-upgrade` commit `c2abb4c` passed:

- `mupdf_version=1.28.6` and `reader_host_tests=passed`;
- `reader_host_peak_rss_kib=40176` (39.2 MiB, Linux host test process);
- `reader_needed_added=none` and `reader_max_glibc=GLIBC_2.30`;
- `reader_cve_2026_7233_subsetting_symbol=absent` and `READER_ARMV7_ELF_OK`;
- reader isolation passed and Python QA passed 35 tests.

The validator exited with code 0. Raw log: `/home/dragonfly/ignite-reader-phase1b2-qualified.log`.
SHA-256: `1512c16c3289b954a570584a6b838db3cafb84d569f4cac7d9b93aafb9f9476c`.
This is host/ARM build evidence, not physical Kindle runtime qualification.

On 2026-11-16, the corrected validation was executed on Linux against the hardening working tree:

- `tools/ci/check_reader_isolation.sh`: passed for host and ARM dependency graphs, disabled and
  enabled directions.
- Linux `reader_engine` tests: 7 passed, including MuPDF PDF rendering and reflow pagination.
- The digest-pinned Bullseye validator completed with Rust 1.98.0, ARM GCC 10.2.1, GNU ld 2.35.2,
  and Clang 11.0.1. The ordinary application and both ARM test harnesses linked successfully.
- All three linked files were little-endian ELF32 ARM hard-float with VFP-register arguments and
  interpreter `/lib/ld-linux-armhf.so.3`.
- The reader-enabled and reader-disabled test harnesses had identical `DT_NEEDED` entries:
  `libgcc_s.so.1`, `libpthread.so.0`, `libm.so.6`, `libdl.so.2`, `libc.so.6`, and
  `ld-linux-armhf.so.3`. The ordinary application omitted only `libm.so.6`. Every library resolved
  to an ELF32 ARM hard-float file in the cross sysroot.
- The maximum required GLIBC version was `GLIBC_2.30` for the ordinary application and both test
  harnesses. The reader added no higher GLIBC requirement than its equivalent baseline.
- The linked reader test and MuPDF implementation symbols were present. The ordinary executable
  contained no reader or MuPDF symbols or outputs.
- The reader target contained 467 inspected native archives/objects, including `libmupdf.a`; every
  reported format was `elf32-littlearm`.
- `python tools/qa/test_ignite_qa.py`: 32 tests passed, including negative cases for a reader-only
  shared library, a higher reader GLIBC requirement, and Rust v0 linked-symbol detection.
- Python compilation, Ruff 0.14.3 lint and format checks, ShellCheck 0.7.1, Bash syntax, and
  `git diff --check`: passed.
- Windows host `reader_engine` test build: not qualified. MuPDF's MSBuild step stopped with local
  Visual Studio error `C1902 Program database manager mismatch` before Rust tests ran.

The historical validation above qualified the pinned Linux build path and differential ABI
checks only. Subsequent supervised Kindle testing on 2026-11-24 established one successful
open/render/close cycle for each of PDF, EPUB and CBZ using the separate standalone probe.
The operator-reported results and remaining qualification gaps are recorded in
[reader-probe-milestone-b.md](reader-probe-milestone-b.md). They do not imply
that the full reader, production integration or sustained runtime is qualified.

Phase 1A validation on 2026-11-17 is incomplete on the available Windows host:

- the ordinary `scribe-app` library suite passed: 1,583 passed and 29 explicitly ignored;
- host and ARM dependency-graph checks passed in both disabled and enabled directions, and the
  release/packaging scan found no reader feature activation;
- Cargo formatting, ShellCheck and `git diff --check` passed;
- both debug and release reader builds stopped in MuPDF's unchanged MSBuild step with the local
  Visual Studio PDB-version failures `C1902` and `LNK1101`, before Rust reader tests could run; and
- Docker Desktop reported that it could not start, so the pinned Linux reader tests, Python QA,
  ARMv7 link, ELF, shared-library, GLIBC and native-object checks have not been rerun for Phase 1A.

This partial record does not qualify Phase 1A or a device runtime. It must be replaced with the
complete pinned-container results before review readiness is claimed.

## Dependencies

All of these are compiled from source and linked statically, and only with `--features reader`.

| Component | Version | Licence | Notes |
|---|---|---|---|
| `mupdf` crate | 0.8.0 (exact API pin, in-repository fork) | AGPL-3.0 | Safe Rust wrapper; source lineage `deaacc87c4cea6a2146e90e00e0d5658c911277b` |
| `mupdf-sys` crate | 0.8.0 (in-repository fork) | AGPL-3.0 | Build script and bindings; build-time `bindgen`, `cc` |
| MuPDF | 1.28.6 | AGPL-3.0 | Submodule `da5f5eb890d7b3fb76903160b5f7f48ba1301492`; PDF, EPUB, HTML, images, SVG, CBZ, base-14 fonts |
| FreeType | 2.14.3 | FreeType Licence (FTL) | `0a0221a1347e2f1e07c395263540026e9a0aa7c7` |
| HarfBuzz | 13.0.1 | MIT ("Old MIT") | `c28ba35a1e6dc4b6b32e2b1d11fd2a408f6c86bb` |
| jbig2dec | 0.20 | AGPL-3.0 | Bundled by MuPDF |
| Little CMS (`lcms2mt`, Artifex fork) | 2.19.1.art | MIT | `d69c64417c4a33a4629957fc0e08f4f4c5abcc3d` |
| libjpeg (IJG) | 10 | IJG licence | `627faae398468d5d11e3d694dc325432f734b5c4` |
| OpenJPEG | 2.5.3 declared | BSD-2-Clause | `957029eb875eee1118743f200cb86da9d8289de2` |
| zlib | 1.3.2 | zlib | `da607da739fa6047df13e66a2af6b8bec7c2a498` |
| Gumbo HTML parser | 0.10.1 lineage | Apache-2.0 | `61bd4e736c3b342e592f65be0d65ec6a0acd8dcb`; EPUB and HTML |

Not built with this feature set: MuJS (JavaScript), Tesseract, Leptonica, Brotli, cmark-gfm,
`extract` (DOCX output), zxing-cpp, libarchive, curl, FB2, Markdown, MOBI, Office, text, OCR/ODT
output, or X11/GLUT viewers. MuPDF's own fonts are limited to the base-14 set.

The exact recursive source revisions and crates.io provenance checksums are recorded in
`vendor/README.md` and the Phase 1B assessment. Ignite is AGPL-3.0-only, so the AGPL components
add no new headline licence; release notices, corresponding source and a final component inventory
still need review before any build containing the reader ships.

## Remaining limitations

- **Milestone A follow-up validation.** Format-signature gating, gzip handler registration
  hardening, FFI blocklisting and broader defined-symbol inspection are changes on the stacked
  hardening branch; rerun the complete pinned host/ARMv7 validator after applying them. The
  November 19 baseline log covers commit `c2abb4c`, not this subsequent hardening.
- **Kindle runtime qualification.** The MuPDF 1.28.6 build, fail-closed CVE-2026-112036 backport
  and exclusion of the CVE-2026-7233 subsetting symbol passed pinned Linux/ARMv7 validation.
  The exact standalone probe binary loaded on one Kindle 5.18.6 device and rendered
  one small fixture per format under an isolated, bounded test. Loader compatibility
  and memory observations are established for those cases only; broader runtime
  stability and error behavior remain unqualified.
- **Native memory is not globally bounded.** The destination pixmap has a hard limit, but parsing,
  image decoding, layout, caches, masks and transparency groups do not. Hardware tests need RSS
  and failure measurements with adversarial and image-heavy documents before customer use.
- **Path races remain.** The safe Rust API accepts a pathname rather than an open descriptor.
  Symlink rejection and identity checks are fail-closed but cannot make a concurrently writable
  source immutable.
- **Production distribution and licensing notices:** component inventory, provenance, and notices
  in the release pipeline remain unresolved. Reader artifacts are experimental validation output.
- **EPUB anchors:** content anchors (C.1) are saved on the Kindle in the private build (FT.3).
  Restoration after relaunch and across layout changes is host-tested; physical restore after
  relaunch is still a deferred FT.3 check.
- **Book catalog and stable identity:** the Books library (D.1) lists files; positions are keyed
  by content hash. There is no catalog that relates editions or copies of the same book.
- **Reading-position persistence:** the device-local two-slot store (C.2B) syncs each record and
  its directory, but the Kindle user-storage filesystem's real sync, rename and lock behaviour has
  not been physically qualified.
- **Reader UI:** the Books library and reader run inside the installed app only in the private
  developer build (E.2B.2); customer builds keep the reader disabled.
- **Hardware acceptance:** E.1 and the FT.1–FT.3 private-build checks cover functional use on one
  device (see the E.2B.2 physical record). Retained-memory trends, sustained use, hibernation
  and USB resilience are not qualified.
