# USB drive mode and storage loss (FT.5B.2)

Connecting the Kindle to a computer puts it in USB drive mode: volumd exports the userstore
(`/mnt/us`, which holds Ignite's executables, notebooks, books, reading positions and logs) to the
computer. Before U1, Ignite died with SIGBUS when a code page had to be re-read from `/mnt/us`
(U1A). Two independent layers now handle it.

## Layer 1: crash safety (U1, `c123fd4`)

Independent of any notification:

- `scribe-lifecycle --host` copies both verified executables to `/dev/shm/ignite-runtime/gen-*`
  and re-executes from there (same PID); the child runs from the same generation. No executable
  page is ever faulted from the userstore. Unreadable or unverifiable sources refuse startup;
  environment failures run explicitly `runtime=degraded` from the installed paths.
- Host and child logs go to RAM (`/dev/shm/ignite-logs`, bounded) and reach storage after the
  unload acknowledgment or at the next start. A failed log write never panics either process.

## Layer 2: graceful leave on notice (FT.5B.2b)

The host subscribes to five volumd events. They are advisory and may arrive late, twice or not
at all; Layer 1 does not depend on them.

| Event | Effect |
|---|---|
| `driveModeStateChanged` ≠ 0 (STARTING, ON) | start the leave (once), with a deferral |
| `userstoreUnAvailable` (STARTING missed) | start the leave (once), without a deferral |
| `userstoreIsLikelyToUnMount` | recorded only: volumd retracts it for a charger |
| `userstoreNotUnMountingNevermind`, `userstoreAvailable`, `driveModeStateChanged` = 0 | recorded |
| `driveModeStateChanged` with an unreadable state | recorded; the leave waits for `userstoreUnAvailable` |

The leave, on its own thread (the LIPC thread stays free for `unload`):

1. `userstoreDeferUnmountRequest=1` (best effort, bounded by volumd: 3 × 800 ms configured).
2. SIGTERM to the child: its ordinary shutdown. Input stops, the reader closes its session and
   workers, and pending notebook and reading state is saved through the existing contracts.
   Waits at most 2 s, then SIGKILL, then at most 1 s for the reap; an unreapable child is
   abandoned rather than waited on. The launch is recorded as interrupted, never as an ordinary
   stop.
3. `userstoreReadyToUnMount=1` if a deferral was requested.
4. If a child was running (Ignite in front), the panel is handed to Kindle Home
   (`appmgrd start app://com.lab126.KPPMainApp`), so appmgrd unloads Ignite through the normal
   `pause`/`unload` path. A paused Ignite is left alone.
5. For the rest of that host process, post-shutdown work (qualification, deferred install) is
   skipped: `post_shutdown_skipped reason=storage_transition`.

Each `lipc-set-prop` helper is killed after 1 s. Worst case from notice to a stopped child is
about 3 s plus the helpers.

## Launches and work in progress (FT.5B.3)

- **Launch during storage unavailability.** A `go` is refused (`go_refused reason=…`, no
  `goresult`) instead of starting an app that cannot reach its data, when either:
  - this host has seen drive mode on, storage unavailable, or a leave still in progress
    (`reason=storage_transition`); or
  - the installed app on the userstore cannot be reached (`reason=storage_unavailable`). This
    covers notices that were missed or arrived before the host subscribed. A staged host runs
    from RAM, so it probes the installed path.

  A charger's "likely to unmount" alone never refuses a launch. Before the host starts at all,
  U1 staging already refuses when the installed executables are unreadable.
- **Re-arm.** Once drive mode is off and storage is available again, launches are admitted again
  and the leave re-arms. A paused Ignite brought back in the same host process therefore leaves
  gracefully on the next USB connection as well. Post-shutdown work stays refused for the whole
  process after any transition.
- **Qualification or install already running.** Post-shutdown work re-checks the storage state
  before each irreversible step: before qualification or install starts, before the
  qualification commit, before sealing a deferred install, and immediately before the sealed
  installer is executed. A transition stops it there (`post_shutdown_stopped step=…`); the
  pending-health record and the install intent stay on storage for the next ordinary session.
  Once the sealed installer has been executed it is out of the host's hands. Storage loss then
  fails it like any interrupted install: its activation journal makes the next Install Ignite roll
  back to the previous complete release, and the Kindle app refuses installation authorization
  while that journal is present.

## If storage disappears first

Saving is then impossible, and the contracts make sure nothing pretends otherwise:

- **Strokes**: a stroke counts as durable only after its append is fsynced. A failed append is
  fatal to the session (`persistence_errors`), and a torn trailing record is recovered at the next
  open. Only the stroke in flight can be lost.
- **Notebook metadata**: temporary file and `rename`; the old or the new version survives.
- **Reading positions**: two alternating slots, each written to a temporary file, fsynced, renamed
  and the directory fsynced. A failed save returns an error and never claims `Saved`; the other
  slot keeps the last durable position. A save records only a page that was displayed, so a
  failing or truncated document can never put a fallback position over a valid one. An unreadable
  slot is an error, never "no position".
- **Reader preferences and reading activity**: fsynced temporary file and `rename`.
- **Cover previews**: temporary file and `rename`, validated when read; a torn record is
  regenerated.
- **Open documents** are read through ordinary file reads (not memory-mapped), so storage loss
  gives read errors, not SIGBUS.
- If the child is stuck on storage, the 2 s budget and SIGKILL bound the leave; if it exits on
  its own after a fatal error, the host hands the panel to Kindle Home as for any unrequested exit.

## Memory

With the reader, one staged generation is about 15.5 MiB of tmpfs (14.8 MB `scribe-app` +
0.7 MB `scribe-lifecycle`), not reclaimable while it exists; at most two generations coexist
briefly (≈31 MiB) when an install replaces a running one. A finished session's generation stays
until the next launch prunes it or the uninstaller removes it. RAM logs are bounded at 512 KiB
(host) and 2 MiB (child). Measured on the device so far: reader peak VmHWM 187 MB (FT.5A), and
MemAvailable 340–460 MB (U1B.1). Device measurement of the combined build is deferred to the
consolidated physical acceptance.

## Not covered

- volumd's deferral semantics are inferred from strings and configuration, not tested on the
  device (U1A). Nothing depends on them.
- An installer that the host has already executed is not interrupted (see above).
- After drive mode ends, Ignite is relaunched by the user; it does not resume by itself.

## Tests

- `scribe-lifecycle/src/storage_transition.rs`: event state machine (observed sequence, duplicates,
  missed STARTING, charger retraction, unreadable state) and bounded stop of a cooperative child,
  a SIGTERM-ignoring child and a hung helper.
- `scribe-lifecycle/tests/storage_transition_linux.rs`: the real host binary with a fake liblipc
  (`tests/support/fake_liblipc.c`) and a stand-in child: graceful leave and handoff, a stuck child
  killed within the bound, storage already gone, a charger warning followed by an ordinary Exit
  (post-shutdown work still runs), a notice while Ignite is paused, launches refused during drive
  mode and admitted again after it (with a second graceful leave), and a launch refused when the
  installed app is unreachable without any notice.
- `scribe-lifecycle/src/deferred_install.rs`: a refused deferred install runs no seal helper and
  keeps the intent.
- `scribe-app` reader session: positions directory lost mid-session and a document truncated under
  an open handle, for EPUB, PDF and CBZ.
- Existing: `orch::tests::persist_fail_is_fatal_no_next_stroke`, the position store's interruption
  tests, and the U1 residency and stdio resilience suites.
