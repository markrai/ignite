# U1C.1 namespaced QA tooling (suspended qualification; reusable)

This tooling ran U1C.1a/U1C.1b physical qualification of the runtime-residency work, with production fully isolated. The qualification is **suspended**: S1 passed, S2 cycle 1 was accepted (partial), and S2 cycles 2–4 and A6 are deferred.

## Layout
- **`launcher/`:** the namespaced QA launcher, deployed to `/mnt/us/scribe-qa/bin`.
  - `qa-host.sh` → `su` → `busybox unshare -m --propagation private` → `qa-ns.sh` → exec `scribe-lifecycle`.
  - `qa-ns.sh` self-binds and masks protected mounts, binds `scribe-qa/app-<profile>` over `/mnt/us/scribe-app` and `scribe-qa/data` over `/mnt/us/scribe-data`, remounts the protected mounts read-only, verifies, and fails closed before LIPC.
  - `QA-MANIFEST` selects the profile (baseline|candidate) and the verify mode (hash|size).
- **`host/kr STEP [args]`:** sends `device/dlib.sh` and `device/STEP.sh` to `root@kindle` over SSH stdin, logging to `$IGNITE_QA_EVIDENCE/run/NNN-STEP.log`.
- **`host/kx 'cmd'`:** runs a one-off device command.
- **`host/cycle.sh`, `block*.sh`, `analyze.py`:** the S1 measurement blocks.
- **`host/device/`:** the device steps:
  - D0 preflight, D1 verify, D2 register, D3 launch, D4 gate, D5 snapshot, D6 exit, D8 cleanup;
  - `d0r_resume` (production state vs D0);
  - the S1 timing, CPU, tap, guard and postboot steps;
  - the S2 pre/post hibernation anchors.

## Use
Set `IGNITE_QA_EVIDENCE` to a fresh evidence directory containing `run/`.

**Never run against production paths.** Every step refuses when production Ignite is running, and D8 restores the device: it unregisters the QA handler and removes `/mnt/us/scribe-qa` and `/dev/shm/ignite-qa-*`.

The sealed evidence and the procedure are kept privately under `~/ignite-qa-evidence/u1c1a-*` and `~/ignite-qa-evidence/u1c1b-*`.
