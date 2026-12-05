#!/usr/bin/env bash
# Developer-only private reader-enabled Ignite package. NOT a customer or public release.
#
# Full, reproducible procedure (prerequisites, pinned image, checks, install): README.md here.
# Prerequisites: customer ARM build (scribe-lifecycle), reader-enabled release scribe-app from
# tools/ci/validate_reader_armv7.sh (IGNITE_READER_BUILD_APP_RELEASE=1) and target/dropbear-kindle.
#
# Usage: tools/reader-private/build-private.sh [VERSION]   (default <ignite/VERSION>-reader.1)
set -euo pipefail
ROOT="$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)"
VERSION="${1:-$(cat "$ROOT/ignite/VERSION")-reader.1}"
OUT="$ROOT/target/reader-private"
APP="$OUT/out/scribe-app-reader"
LIFE="$ROOT/target/armv7-unknown-linux-gnueabihf/release/scribe-lifecycle"
die() { echo "build-private.sh: $*" >&2; exit 1; }
[ -f "$APP" ] || die "missing reader-enabled app $APP (run prerequisite 2)"
[ -f "$LIFE" ] || die "missing customer-build scribe-lifecycle $LIFE (run prerequisite 1)"
[ "$LIFE" -nt "$ROOT/ignite/kindle/scribe-lifecycle/src/main.rs" ] || die "scribe-lifecycle is older than its source; rebuild"
NEWER_SRC="$(find "$ROOT/ignite/kindle/scribe-app/src" "$ROOT/ignite/kindle/scribe-app/Cargo.toml" -type f -newer "$APP" -print -quit)"
[ -z "$NEWER_SRC" ] || die "reader app is older than its source ($NEWER_SRC); rebuild"
rm -rf "${OUT:?}/bin" "${OUT:?}/package"
install -d "$OUT/bin"
install -m 0755 "$APP" "$OUT/bin/scribe-app"
install -m 0755 "$LIFE" "$OUT/bin/scribe-lifecycle"
python3 "$ROOT/tools/reader-private/package_private.py" --repo-root "$ROOT" \
  --version "$VERSION" --release-bin-dir "$OUT/bin" --out-root "$OUT/package" --no-support-zip
echo "== private package (developer-only, do not publish)"
( cd "$OUT/package" && find . -maxdepth 2 -type f | sort | xargs -d '\n' sha256sum )
