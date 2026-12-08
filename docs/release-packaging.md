# Ignite public release packaging

This document is the maintainer procedure for a complete GitHub Release
(Kindle installer + Linux server). Every GitHub Release is a normal release
for the Ignite community of users and testers; there is no separate
prerelease or testing channel.

Required before publication: successful CI, verified release artifacts and
SHA-256 checksums, correct version/provenance, and explicit maintainer
approval. Physical Kindle hardware testing is **not** required before
publication: hardware results establish specific device/firmware
compatibility claims, not permission to publish.

## Artifacts (per version `X.Y.Z`)

CI constructs these customer/release build artifacts (plus an associated
Kindle packaging-measurement upload that is **not** a GitHub Release asset;
see [`kindle-ci-packaging-measurement.md`](kindle-ci-packaging-measurement.md)):

| Artifact | Builder |
|----------|---------|
| `Install Ignite vX.Y.Z.sh` | CI `kindle-package` → `scripts/kindle/package-release.sh` |
| `Install Ignite vX.Y.Z.sha256` | Same |
| `ignite-server-X.Y.Z-linux-x86_64.tar.gz` | CI `ignite-server-linux` |
| `ignite-server-X.Y.Z-linux-x86_64.tar.gz.sha256` | Same |

After offline authorization and authenticated promotion, a GitHub Release contains those exact
four files unchanged plus two promotion-created metadata files:

| Additional Release asset | Producer |
|--------------------------|----------|
| `ignite-kindle-vX.Y.Z.manifest` | Promotion, deterministically reconstructed from the CI installer |
| `ignite-kindle-vX.Y.Z.manifest.sig` | Promotion, from the verified offline Ed25519 signature input |

Thus CI artifact payloads contain four files and an authenticated GitHub Release contains six.
Neither metadata file is a new build artifact, and promotion never modifies the original four.

GitHub also attaches source archives. The developer/support ZIP may be produced
locally; it is **not** a Release asset.

**Reader-enabled releases (not yet implemented).** Once the Kindle app links MuPDF (`reader`
feature), GitHub's automatic source archives are no longer complete corresponding source: they
omit the `vendor/mupdf-sys/mupdf` submodule and its recursive third-party submodules, which are
fetched from Artifex's repositories. Before the first reader-enabled public release, the release
must also provide a complete source archive of the tagged commit with all submodules at their
recorded revisions (or an equivalent, maintainer-controlled mirror), and the installer payload
must carry `LICENSE`, `NOTICE` and `THIRD_PARTY_NOTICES.md`. See
[`../ignite/assets/THIRD_PARTY_NOTICES.md`](../ignite/assets/THIRD_PARTY_NOTICES.md).

Authenticated Kindle update metadata and the offline procedure are specified in
[`kindle-release-manifest.md`](kindle-release-manifest.md). The code path is implemented, but the
production public-key pin is still `UNPROVISIONED`; **Promote release is intentionally blocked**
until the maintainer installs the genuine public key. Existing releases therefore still have the
original four assets. No checksum sidecar is an independent publisher signature.

Version authority: `ignite/VERSION`. Synchronize the applicable release-version
fields in the Cargo workspace, `Cargo.lock`, `ignite/web/package.json`, and
`package-lock.json` with the standalone tool (Windows PowerShell and Linux):

```text
python tools/release/ignite_version.py check
python tools/release/ignite_version.py plan X.Y.Z
python tools/release/ignite_version.py set X.Y.Z
```

Do not edit those version fields individually. The tool reuses
`ship_lib.version_sync` and `tools/ci/check_version_sync.py`. It does not
commit, tag, push, publish, sign, or write changelog entries. Changelog content
stays maintainer-authored. The authenticated `ignite_ship.py` workflow still
calls `apply_version()` during a live ship.

## Build ≠ publish (artifact promotion)

CI **builds** Kindle and Linux artifacts on `main`, pull requests, and manual
dispatch (`ignite-kindle-release`, `ignite-server-linux-release`, 30-day
retention). Only a successful run of `.github/workflows/ci.yml` whose
`head_sha` is on `main` and whose `ignite/VERSION` matches the release tag is
eligible to promote. Unmerged PR artifacts, other workflows, tag-push rebuilds,
and commits not on `main` are refused. Tag-push CI must **not** be the source
of published bytes.

Publication is [`.github/workflows/release-promote.yml`](../.github/workflows/release-promote.yml):

1. Freeze the release-candidate commit (docs and authentic screenshots already on it).
2. Download the CI artifacts from that commit’s successful run; record
   `{commit_sha, workflow_run_id, kindle_sha256, linux_sha256}`.
3. Optionally exercise the **exact** Kindle installer bytes on hardware (and sync
   against the **same** Linux artifact if sync is advertised) to inform
   device/firmware compatibility claims. Hardware results are not a
   publication gate.
4. Using the offline private key, run `tools/release/kindle_release_sign.py sign` on the exact CI
   Kindle installer and recorded hash. The helper authenticates its own output against the shared
   public pin. Copy only its non-secret `signature_hex` output.
5. From `main`, dispatch **Promote release** with the recorded values, the signature hex, and
   confirm `publish vX.Y.Z from run <id>`.
6. The workflow refuses missing, expired, mismatched, failed, unauthenticated, or unconfirmed
   artifacts; never replaces an existing Release; never rebuilds. It publishes six assets in one
   operation only after reconstructing and authenticating the manifest.
7. Stable tags then run GHCR against the **published** Linux tarball (existing
   GHCR guards). `ghcr-publish.sh` still downloads only the Linux pair.

**Never** publish first and compare checksums afterward to discover a mismatch.

Promote-publish permissions are the minimum that can download another run’s
artifacts and create the Release: job-level `contents: write` and `actions: read`
(`GITHUB_TOKEN` only). GHCR keeps `contents: read` + `packages: write` as today.
Do not add a PAT.

### Promotion record (fill before dispatch)

```text
commit_sha=
workflow_run_id=
kindle_artifact=ignite-kindle-release
linux_artifact=ignite-server-linux-release
kindle_sha256=
kindle_signature=<copy the 128-character lowercase hex from the offline helper>
linux_sha256=
```

CI logs print `kindle_sha256=` and `linux_sha256=` after each successful artifact
job. Retention is 30 days — verify and promote before the artifacts expire.

## Kindle packaging (CI and local)

Shared staging lives in [`deployment/kindle/package_release.py`](../deployment/kindle/package_release.py).
Thin wrappers:

- Linux / CI: `bash scripts/kindle/package-release.sh` (always rebuilds)
- Windows: `.\scripts\kindle\package-release.ps1` (`-SkipBuild` is **not**
  provenance-safe and is forbidden for official artifacts)

Dropbear is built with [`tools/dropbear/docker_build.sh`](../tools/dropbear/docker_build.sh)
using the **same** digest-pinned `rust:1-bullseye` image as the Kindle Rust
build in [`tools/pinned-docker-images.txt`](../tools/pinned-docker-images.txt)
(gcc-10 / glibc 2.31 armhf-cross; `PINNED.txt` `max_glibc=GLIBC_2.28`). Do not
use `debian:bookworm` for this compile: it emits `__libc_start_main@GLIBC_2.34`
and will not match the pin. `signing_key_sources` in
[`tools/dropbear/PINNED.txt`](../tools/dropbear/PINNED.txt) naming Debian
bookworm is GPG-key provenance only, not the compilation environment.
`elf_sha256` and `elf_bytes` in that file are hard checks. **Do not** update
those pins to silence CI; investigate the toolchain image, upstream tarball,
configure flags, and strip step.

Rust ARMv7hf uses that same digest-pinned `rust:1-bullseye` image and
[`tools/docker_build_armv7hf.sh`](../tools/docker_build_armv7hf.sh)
(`scribe-app/restore_from_server`). `ink-probe` is not packaged.
`kindle-supervisor-harness` must never be staged.

## Automated validation vs hardware-verified compatibility

**Automated validation (required before publication):** workspace tests, recovery
isolation, armv7 check, installer pytest, shared packager tests, version sync,
Linux bundle tests, Docker static and GHCR mocks, promote-publish
failure-path tests, full Kindle Scriptlet build.

**Hardware-verified compatibility (not required before publication):** hardware
results establish specific device/firmware compatibility claims, not permission
to publish. When hardware is available, the table below lists exercises that
inform such claims:

| Check | Exercise |
|-------|-------------|
| Fresh install | Clean install of the **CI** Scriptlet on a prepared Scribe |
| Upgrade | Upgrade from an existing Ignite install |
| Notebook preservation | Notebooks survive upgrade (`/mnt/us/scribe-data`) |
| Handwriting + restart | Write strokes; restart app/device; content persists |
| Backup verification | Backup helper produces a usable backup; spot-check |
| Diagnostics | Diagnose Ignite shows basic health |
| Pairing + sync | Pair with Ignite Server from the **same** RC Linux artifact; sync round-trip |

Device class: **Verified** matrix only (Scribe 1st gen, firmware **5.18.6**)
unless new evidence is gathered. Do not claim unverified firmware. See
[`docs/compatibility.md`](compatibility.md).

Back up notebooks before installing or upgrading. Users and testers are
encouraged to report installation/runtime results, including Kindle model
and firmware.

## Maintainer sequence (vX.Y.Z)

1. Finish packaging, promote-publish, docs, Kindle-first README, and authentic
   screenshots on `main`. Any later source change invalidates the candidate.
2. Preview with `python tools/release/ignite_version.py plan X.Y.Z`, then
   `python tools/release/ignite_version.py set X.Y.Z`. CI version-sync must
   pass. Do not invent changelog notes as part of version synchronization.
3. From that commit’s CI run, download both artifacts; record identity.
4. Optionally exercise the hardware table on those exact bytes to inform
   compatibility claims; capture screenshots if not already on the commit
   (if you add files, that is a new commit → new CI run → re-verify).
5. Follow the offline signing steps in
   [`kindle-release-manifest.md`](kindle-release-manifest.md) using the exact downloaded Kindle
   installer, tag, recorded hash, offline private key, and provisioned repository public pin.
6. Dispatch **Promote release** from `main` with recorded identity and the helper's public
   `signature_hex`. The offline signature plus explicit confirmation is the publication approval.
7. Confirm all six Release assets are present and the original four assets’ SHA-256s equal the recorded
   digests (promotion correctness, not a substitute for pre-publish checks).
8. GHCR: `docker pull ghcr.io/markrai/ignite-server:v0.9.13` (example version). First-time package
   visibility may still need a manual Public toggle.
9. Update the compatibility matrix with the published Scriptlet hash.
10. Do **not** replace Release assets. Fix forward with a new version.

## Forbidden

- `-SkipBuild` for official / CI artifacts
- Auto-updating Dropbear or Docker image pins to make a build green
- Uploading the support ZIP as a Release asset
- Replacing assets on an existing GitHub Release
- Tag-push rebuild as the source of published bytes
- Signing or promoting while the production public-key pin is `UNPROVISIONED`
- Sending the production private key or passphrase to GitHub Actions
- Claiming hardware-verified compatibility without hardware evidence
- Generated / AI screenshots in the README
