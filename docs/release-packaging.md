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
| `ignite-X.Y.Z-source.tar.gz` | CI `kindle-package` → `tools/release/corresponding_source.py build --require-clean` |
| `ignite-X.Y.Z-source.tar.gz.sha256` | Same |

After offline authorization and authenticated promotion, a GitHub Release contains those exact
six files unchanged plus five authenticated metadata files:

| Additional Release asset | Producer |
|--------------------------|----------|
| `ignite-kindle-vX.Y.Z.manifest` | Promotion, deterministically reconstructed from the CI installer |
| `ignite-kindle-vX.Y.Z.manifest.sig` | Promotion, from the verified offline Ed25519 signature input |
| `ignite-kindle-vX.Y.Z.publication-evidence`, `.publication-binding` | Promotion, rebuilt from the CI run's Scriptlet and packaging measurement (byte-identical to what the offline ceremony signed) |
| `ignite-kindle-vX.Y.Z.publication-binding.sig` | Promotion, from the verified offline binding-signature input (see [`kindle-authenticated-release-publication.md`](kindle-authenticated-release-publication.md)) |

Thus CI artifacts carry six release files (CI artifacts `ignite-kindle-release`,
`ignite-server-linux-release`, `ignite-source-release`) and an authenticated GitHub Release
contains eleven. None of the metadata files is a new build artifact, and promotion never modifies
the original six.

GitHub also attaches source archives. The developer/support ZIP may be produced
locally; it is **not** a Release asset.

**Books reader and licensing (FT.5B.3).** The official Kindle app links MuPDF (`reader` feature)
and the official host script enables Books. Because of that:

- GitHub's automatic source archives are not the complete corresponding source (they omit the
  `vendor/mupdf-sys/mupdf` submodule and its recursive third-party submodules). Every release
  therefore publishes `ignite-X.Y.Z-source.tar.gz`: all tracked files of the tagged commit and of
  every submodule at its recorded revision, plus `SOURCE-MANIFEST.sha256` and
  `SOURCE-PROVENANCE.txt`. CI builds it twice (byte-identical), verifies it against the checkout
  and binds it to `GITHUB_SHA`; promotion re-verifies it against the recorded commit and digest.
- **Building from the source archive (FT.5B.3a).** Check the archive against its published
  `.sha256`, extract it into an empty directory and, from `ignite-X.Y.Z-source/`, run the same
  production build:

  ```text
  sha256sum -c ignite-X.Y.Z-source.tar.gz.sha256
  tar -xzf ignite-X.Y.Z-source.tar.gz && cd ignite-X.Y.Z-source
  bash scripts/kindle/package-release.sh --out-root target/package/kindle-from-source
  ```

  (`package-release.sh` runs the pinned ARM build `tools/docker_build_armv7hf.sh`, Dropbear,
  the notices generator and the packager.)

  Without `.git`, the build checks the MuPDF tree against the archive's own
  `SOURCE-PROVENANCE.txt` (recorded MuPDF revision, manifest digest) and
  `SOURCE-MANIFEST.sha256` (every file, mode and symlink; nothing extra) instead of
  `git submodule status`; the notices generator uses the same validated revision. CI checks
  every extracted archive and runs the complete packaging procedure in the separate
  Kindle corresponding-source rebuild job. External prerequisites,
  which are not in the archive and are fetched by digest or checksum: Docker with the
  digest-pinned `rust:1-bullseye` image; the fixed Debian snapshot (`DEBIAN_SNAPSHOT` in
  `tools/ci/mupdf_build_env.sh`) for clang/libclang, the ARM cross GCC/binutils, make and python3;
  crates.io for the Rust crates locked by `Cargo.lock` (checksummed, `--locked`); the upstream
  Dropbear tarball and signing keys named in `tools/dropbear/PINNED.txt` and `verify-source.sh`;
  and, for packaging, Python 3 and `cargo` on the host (`release_notices.py` reads
  `cargo metadata --locked`).
- The installer payload carries `assets/licenses/ignite/LICENSE` (AGPL-3.0) and
  `assets/licenses/ignite/NOTICES.txt`, generated by `deployment/kindle/release_notices.py` from
  the exact build inputs (linked crates per `Cargo.lock`, the pinned MuPDF submodule, Dropbear's
  upstream LICENSE). See [`../ignite/assets/THIRD_PARTY_NOTICES.md`](../ignite/assets/THIRD_PARTY_NOTICES.md).

**Manual installation versus OTA.** `python3 tools/release/release_readiness.py --installer
"<Install Ignite vX.Y.Z.sh>" --tag vX.Y.Z` reports two separate verdicts without touching any key:

- *Manual installation* (copy the installer to the Kindle and run it) needs only the installer and
  its checksum: validate_stage, the component contract and the payload checks.
- *OTA / authenticated updates* additionally need the production public-key pin (provisioned in
  0.9.15 and embedded in the Kindle app), the maintainer's offline private key and signing
  ceremony, and the two offline signatures as **Promote release** inputs (`kindle_signature`,
  `kindle_binding_signature`). Since FT.5B.3a no files are handed to the workflow: promotion
  rebuilds the publication evidence and binding from the CI run's own Scriptlet and packaging
  measurement (which must name the promoted commit and run), attaches the signatures and verifies
  the whole chain against the repository pin. The remaining OTA prerequisite is the maintainer's
  offline proof of key possession ([below](#verify-production-key-possession-offline)). No
  checksum sidecar is an independent publisher signature.

Authenticated Kindle update metadata and the offline procedure are specified in
[`kindle-release-manifest.md`](kindle-release-manifest.md).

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
   `{commit_sha, workflow_run_id, kindle_sha256, linux_sha256, source_sha256}`.
3. Optionally exercise the **exact** Kindle installer bytes on hardware (and sync
   against the **same** Linux artifact if sync is advertised) to inform
   device/firmware compatibility claims. Hardware results are not a
   publication gate.
4. Offline, with the production private key, run the signing ceremony on the exact CI bytes:
   put the downloaded `ignite-kindle-release` and `ignite-kindle-packaging-measurements` artifacts
   under one directory (or use `release_acquire.py`), then

   ```text
   python tools/release/ignite_kindle_offline_sign.py sign --tag vX.Y.Z \
     --ci-artifacts <dir> --private-key <offline.pem> \
     --public-key tools/release/kindle-release-public-key.hex \
     --output <new-dir> --expected-source-revision <commit_sha>
   ```

   It signs the release-v1 manifest and the publication binding, verifies both under the
   repository pin before finishing, and prints `promote_input_kindle_signature=` and
   `promote_input_kindle_binding_signature=`. Copy only those two public hex values; the evidence
   and binding files stay local (promotion rebuilds identical bytes from the CI run).
5. From `main`, dispatch **Promote release** with the recorded values, both signature hex values,
   and confirm `publish vX.Y.Z from run <id>`.
6. The workflow refuses missing, expired, mismatched, failed, unauthenticated, or unconfirmed
   artifacts; never replaces an existing Release; never rebuilds. It rebuilds the evidence and
   binding from the run's measurement (refusing a measurement that names another commit or run),
   and publishes eleven assets in one operation only after reconstructing and authenticating the
   manifest, binding and evidence under the repository pin and re-verifying the corresponding
   source against the recorded commit. A missing, malformed, tampered, swapped or stale signature
   (one made for different Kindle content) refuses. The existing Kindle signatures
   authenticate installer bytes, version/tag, component profile and publication evidence;
   they do not sign the CI commit, run ID, Linux archive or source archive. The authenticated
   GitHub CI lookup, explicit dispatch inputs, measurement/association checks and recorded
   hashes separately establish the selected run and its artifacts. Identical Kindle content
   may reuse the same signatures across runs. No stronger cryptographic CI identity claim is made.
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
source_artifact=ignite-source-release
kindle_sha256=
kindle_signature=<promote_input_kindle_signature from the offline ceremony>
kindle_binding_signature=<promote_input_kindle_binding_signature from the offline ceremony>
linux_sha256=
source_sha256=
```

CI logs print `kindle_sha256=`, `linux_sha256=` and `source_sha256=` after each successful artifact
job. Retention is 30 days — verify and promote before the artifacts expire.

## Kindle packaging (CI and local)

Shared staging lives in [`deployment/kindle/package_release.py`](../deployment/kindle/package_release.py).
Thin wrappers:

- Linux / CI: `bash scripts/kindle/package-release.sh` (always rebuilds)
- Windows: `.\scripts\kindle\package-release.ps1` (`-SkipBuild` is **not**
  provenance-safe and is forbidden for official artifacts)

**Output directory (FT.5B.3a).** The package directory (default `target/package/kindle`;
`--out-root DIR`, `-OutRoot DIR` on Windows, `--out-root DIR` for the `.bat`) must not exist or must
be empty. Both wrappers check it before the Docker build, and the packager refuses a non-empty
directory, a symbolic link or a file before writing anything. It builds in a private sibling
directory (`.<name>.partial-*`) and moves that into place only after every validation, profile,
equivalence and measurement step has passed; a failed run removes only its own partial directory.
Earlier package artifacts are therefore never overwritten or cleared. To rebuild, choose a new
`--out-root` (for example `target/package/kindle-X.Y.Z-label`) or move the old directory aside.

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
[`tools/docker_build_armv7hf.sh`](../tools/docker_build_armv7hf.sh): `scribe-lifecycle` without
optional features, and the `scribe-app` executable alone with `restore_from_server` and `reader`.
MuPDF's C toolchain (clang, libclang, the ARM cross g++) comes from the fixed Debian snapshot in
[`tools/ci/mupdf_build_env.sh`](../tools/ci/mupdf_build_env.sh), shared with the reader validation,
and the build refuses an uninitialized or moved MuPDF submodule (`git submodule update --init
--recursive`). `tools/ci/verify_production_armv7.py` checks the shipped executables (MuPDF
linked, forbidden components absent, GLIBC ≤ 2.30). The packager reads only
`target/kindle-release/`. `ink-probe`, `reader-probe`, `durable-write-bench` and QA tooling are not
packaged; `kindle-supervisor-harness` must never be staged (`tools/ci/check_reader_production.sh`,
`tools/ci/check_recovery_isolation.sh`).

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
3. From that commit’s CI run, download the Kindle, Linux and source artifacts; record identity.
4. Optionally exercise the hardware table on those exact bytes to inform
   compatibility claims; capture screenshots if not already on the commit
   (if you add files, that is a new commit → new CI run → re-verify).
5. Run the offline signing ceremony (step 4 of *Build ≠ publish*) on the exact downloaded Kindle
   installer and packaging measurements, with the offline private key and the provisioned
   repository public pin.
6. Dispatch **Promote release** from `main` with recorded identity and both public signature hex
   values. The offline signatures plus explicit confirmation are the publication approval.
7. Confirm all eleven Release assets are present and the original six assets’ SHA-256s equal the recorded
   digests (promotion correctness, not a substitute for pre-publish checks).
8. GHCR: `docker pull ghcr.io/markrai/ignite-server:v0.9.13` (example version). First-time package
   visibility may still need a manual Public toggle.
9. Update the compatibility matrix with the published Scriptlet hash.
10. Do **not** replace Release assets. Fix forward with a new version.

## Verify production key possession (offline)

Run on the offline machine that holds the production key, from a checkout of `main`. Nothing
leaves that machine, nothing is uploaded, and no key material is printed: only the public half
is derived and a random challenge is signed and checked against the repository pin. An
encrypted PEM prompts for its passphrase.

```bash
KEY=/path/to/offline-production.pem          # never copy it into the repository
PIN="$(tr -d '[:space:]' < tools/release/kindle-release-public-key.hex)"
DERIVED="$(openssl pkey -in "$KEY" -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \n')"
[ "$DERIVED" = "$PIN" ] && echo "public half matches pin" || echo "MISMATCH: wrong key"
W="$(mktemp -d)"
head -c 32 /dev/urandom > "$W/challenge"
openssl pkeyutl -sign -rawin -inkey "$KEY" -in "$W/challenge" -out "$W/challenge.sig"
printf '302a300506032b6570032100%s' "$PIN" | xxd -r -p > "$W/pin.der"
openssl pkeyutl -verify -pubin -keyform DER -inkey "$W/pin.der" -rawin \
  -in "$W/challenge" -sigfile "$W/challenge.sig" && echo KEY_POSSESSION_VERIFIED
rm -rf "$W"
```

Both lines `public half matches pin` and `KEY_POSSESSION_VERIFIED` are required (the pin is
`0a0bb4e1…7dc8`). Requires OpenSSL 3 (`-rawin`). Record only the date and the result; do not
replace the pin. The signing ceremony repeats the same check on every release, because it
verifies its own signatures under the repository pin before finishing.

## Forbidden

- `-SkipBuild` for official / CI artifacts
- Auto-updating Dropbear or Docker image pins to make a build green
- Uploading the support ZIP as a Release asset
- Replacing assets on an existing GitHub Release
- Tag-push rebuild as the source of published bytes
- Signing or promoting while the production public-key pin is `UNPROVISIONED`
- Publishing a reader-enabled installer without its `ignite-X.Y.Z-source.tar.gz`
- Reusing or clearing an existing package output directory (choose a new `--out-root`)
- Uploading signing evidence files, a private key, or a passphrase to GitHub (the workflow takes
  only the two public signature hex values)
- Sending the production private key or passphrase to GitHub Actions
- Claiming hardware-verified compatibility without hardware evidence
- Generated / AI screenshots in the README
