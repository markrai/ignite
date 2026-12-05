# Private reader build (developer-only)

This directory builds a **private, developer-only** Ignite package with the reader (Books, EPUB,
PDF and CBZ) enabled inside the normally launched app. It is never a customer or public release:
customer packaging scripts never reference the reader feature, and
`tools/ci/check_reader_isolation.sh` enforces that.

The package uses the unmodified official packager and installer (`deployment/kindle/package_release.py`).
It differs from a customer package in exactly two inputs:

1. `scribe-app` is the reader-enabled release binary from `tools/ci/validate_reader_armv7.sh`
   (`IGNITE_READER_BUILD_APP_RELEASE=1`). `scribe-lifecycle` is the ordinary customer build.
2. The staged `scribe-lifecycle-host.sh` is derived from the customer script by inserting
   `--experimental-display-monitor` (host) and `--reader-display-library` (child). Every other
   line is preserved. The derivation fails if the customer script's shape changes.

The reader root defaults to `/mnt/us/ignite-reader` (books in `books/`, flat, `.epub`/`.pdf`/`.cbz`,
at most 512 books). It is built into `scribe-app` (`DEFAULT_READER_ROOT`), not configured by the
package.

## Build

Run from the repository root on a Linux host with Docker:

```sh
git submodule update --init --recursive          # MuPDF sources (validated by the reader build)
IMG="$(grep -m1 -oE 'rust_armv7hf=\S+' tools/pinned-docker-images.txt | cut -d= -f2)"

# 1. Customer ARM build: provides target/armv7-unknown-linux-gnueabihf/release/scribe-lifecycle.
docker run --rm -v "$PWD:/src" -w /src "$IMG" bash /src/tools/docker_build_armv7hf.sh

# 2. Reader-enabled release scribe-app (also links and checks the ordinary app).
docker run --rm -e IGNITE_READER_BUILD_APP_RELEASE=1 \
  -e IGNITE_READER_APP_ORDINARY_DIR=/src/target/reader-private/ordinary \
  -e IGNITE_READER_APP_READER_DIR=/src/target/reader-private/reader \
  -e IGNITE_READER_APP_OUTPUT_DIR=/src/target/reader-private/out \
  -v "$PWD:/src" -w /src "$IMG" bash /src/tools/ci/validate_reader_armv7.sh
#    Expect READER_APP_ARMV7_RELEASE_OK at the end of the output.

# 3. target/dropbear-kindle, if not already present (PINNED.txt enforced).
bash tools/dropbear/docker_build.sh

# 4. Package. Pass an explicit version; the default is <ignite/VERSION>-reader.1.
tools/reader-private/build-private.sh 0.9.25-reader.N
```

`build-private.sh` refuses to package when the reader app is older than any `scribe-app` source
file, or `scribe-lifecycle` is older than its `main.rs`. Rebuild (steps 1–2) after source changes.

Output: `target/reader-private/package/Install Ignite v<VERSION>.sh` plus its `.sha256`, component
profiles and packaging measurements. The packaged binaries are in `target/reader-private/bin/`.

## Checks

```sh
python3 -m pytest tools/reader-private/test_package_private.py   # host-script derivation
bash tools/ci/check_reader_isolation.sh                           # customer builds stay reader-free
```

## Install

Install only on a developer device you are prepared to recover:

- Close Ignite (and never connect USB while Ignite runs).
- The installer refuses to run while a `pending-health` record exists. The previous install must
  first qualify through one ordinary session (at least 60 s after ready) ending with Ignite's Exit.
- Copy the installer into `/mnt/us/documents/` and run it from the Kindle Library, or as root:
  `sh "/mnt/us/documents/Install Ignite v<VERSION>.sh"`.
- The installer keeps the previous release as `previous-release`, never touches
  `/mnt/us/scribe-data`, and leaves a `pending-health` record that the next ordinary session
  qualifies.
- To return to a customer build, run that release's installer.

Build artifacts, installers and device evidence are not committed.
