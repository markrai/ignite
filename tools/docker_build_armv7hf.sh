#!/usr/bin/env bash
# Official ARMv7hf production build, run inside the digest-pinned rust_armv7hf image
# (tools/pinned-docker-images.txt) with the repository mounted at /src.
#
# Output: target/kindle-release/{scribe-app,scribe-lifecycle}, the two shipped executables
# (stripped), plus target/kindle-release/evidence/ (unstripped scribe-app for inspection and the
# verification report). The packager reads only target/kindle-release.
set -euo pipefail

TARGET=armv7-unknown-linux-gnueabihf
# Ignite workspace Cargo.toml lives at the repository root (mounted at /src).
cd /src

# MuPDF revision, Debian snapshot and cross toolchain: shared with tools/ci/validate_reader_armv7.sh.
# shellcheck source=tools/ci/mupdf_build_env.sh
. /src/tools/ci/mupdf_build_env.sh
mupdf_verify_sources /src
mupdf_provision_toolchain
rustup target add "$TARGET"
mupdf_print_toolchain
mupdf_export_arm_env
export CARGO_TERM_COLOR=never

# Remap container paths so panic locations cannot embed the Docker mount or cargo home.
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=/src=. --remap-path-prefix=/usr/local/cargo/registry=deps --remap-path-prefix=/usr/local/cargo/git=deps"

echo "== scribe-lifecycle and ink-probe (no optional features)"
cargo build -p ink-probe -p scribe-lifecycle --locked --release --target "$TARGET"

# Production app: Books reader (MuPDF) and Restore from Server (its Vega-sized hardware memory
# test passed). Only the scribe-app executable is built: diagnostic and qualification binaries
# (reader-probe, durable-write-bench, kindle-supervisor-harness) never come from this build.
# RUSTFLAGS replaces the target rustflags, so MuPDF's static libstdc++ link argument is repeated.
# The release profile strips; an unstripped copy is kept for symbol inspection, then stripped
# with the cross binutils.
echo "== scribe-app (features: restore_from_server, reader)"
RUSTFLAGS="$RUSTFLAGS -C link-arg=-static-libstdc++" CARGO_PROFILE_RELEASE_STRIP=none \
  cargo build -p scribe-app --bin scribe-app --locked --release --target "$TARGET" \
  --features scribe-app/restore_from_server,scribe-app/reader

BUILT=target/$TARGET/release
OUT=target/kindle-release
rm -rf "$OUT"
mkdir -p "$OUT/evidence"
install -m 0755 "$BUILT/scribe-app" "$OUT/evidence/scribe-app-unstripped"
install -m 0755 "$BUILT/scribe-app" "$OUT/scribe-app"
arm-linux-gnueabihf-strip --strip-all "$OUT/scribe-app"
install -m 0755 "$BUILT/scribe-lifecycle" "$OUT/scribe-lifecycle"

for BIN in "$OUT/scribe-app" "$OUT/scribe-lifecycle" "$BUILT/ink-probe"; do
  file "$BIN"
  arm-linux-gnueabihf-readelf -h "$BIN" | sed -n '1,20p'
  echo '--- interpreter ---'
  arm-linux-gnueabihf-readelf -l "$BIN" | grep -E 'INTERP|Requesting'
  echo '--- glibc needed ---'
  arm-linux-gnueabihf-objdump -T "$BIN" 2>/dev/null | grep -oE 'GLIBC_[0-9.]+' | sort -u
  echo "binary=$BIN"
  ls -la "$BIN"
  if file "$BIN" | grep -q 'not stripped'; then
    echo "refusing unstripped release binary: $BIN" >&2
    exit 1
  fi
done

(cd tools/ci && python3 verify_production_armv7.py \
  --app-unstripped "/src/$OUT/evidence/scribe-app-unstripped" \
  --app "/src/$OUT/scribe-app" \
  --lifecycle "/src/$OUT/scribe-lifecycle") | tee "$OUT/evidence/production-armv7.txt"
grep -qx PRODUCTION_ARMV7_OK "$OUT/evidence/production-armv7.txt"
