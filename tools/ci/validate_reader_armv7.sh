#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TARGET=armv7-unknown-linux-gnueabihf
ORDINARY_TARGET_DIR="${IGNITE_READER_ORDINARY_TARGET_DIR:-/tmp/ignite-reader-ordinary-target}"
BASELINE_TARGET_DIR="${IGNITE_READER_BASELINE_TARGET_DIR:-/tmp/ignite-reader-baseline-target}"
READER_TARGET_DIR="${IGNITE_READER_TARGET_DIR:-/tmp/ignite-reader-armv7-target}"
DEBIAN_SNAPSHOT=20260824T000000Z
DEBIAN_SNAPSHOT_SOURCES=/tmp/ignite-reader-debian-snapshot.list
DEBIAN_SNAPSHOT_LISTS=/tmp/ignite-reader-debian-snapshot-lists
MUPDF_DIR=vendor/mupdf-sys/mupdf
MUPDF_NATIVE_REVISION=da5f5eb890d7b3fb76903160b5f7f48ba1301492
MUPDF_VERSION=1.28.6
cd "$ROOT"

if [ "$(id -u)" -ne 0 ]; then
  echo "validate_reader_armv7.sh must run as root inside the pinned build container" >&2
  exit 1
fi

git config --global --add safe.directory "$ROOT"
while IFS= read -r repository; do
  git config --global --add safe.directory "$ROOT/$repository"
done < <(find "$MUPDF_DIR" -name .git -type f -printf '%h\n')

if [ ! -d "$MUPDF_DIR/.git" ] && [ ! -f "$MUPDF_DIR/.git" ]; then
  echo "MuPDF native submodule is not initialized; run git submodule update --init --recursive" >&2
  exit 1
fi
ACTUAL_MUPDF_REVISION="$(git -C "$MUPDF_DIR" rev-parse HEAD)"
if [ "$ACTUAL_MUPDF_REVISION" != "$MUPDF_NATIVE_REVISION" ]; then
  echo "MuPDF native revision mismatch: expected $MUPDF_NATIVE_REVISION, got $ACTUAL_MUPDF_REVISION" >&2
  exit 1
fi
MUPDF_SUBMODULE_STATUS="$(git submodule status --recursive "$MUPDF_DIR")"
if grep -E '^[+-U]' <<<"$MUPDF_SUBMODULE_STATUS"; then
  echo "MuPDF native submodule tree is incomplete or does not match its recorded revisions" >&2
  exit 1
fi
if ! grep -Fxq "#define FZ_VERSION \"$MUPDF_VERSION\"" \
  "$MUPDF_DIR/include/mupdf/fitz/version.h"; then
  echo "MuPDF version header does not report $MUPDF_VERSION" >&2
  exit 1
fi
printf 'mupdf_native_revision=%s\nmupdf_version=%s\n' \
  "$ACTUAL_MUPDF_REVISION" "$MUPDF_VERSION"
printf '%s\n' "$MUPDF_SUBMODULE_STATUS"

printf '%s\n' \
  "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/$DEBIAN_SNAPSHOT bullseye main" \
  "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian-security/$DEBIAN_SNAPSHOT bullseye-security main" \
  "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/$DEBIAN_SNAPSHOT bullseye-updates main" \
  >"$DEBIAN_SNAPSHOT_SOURCES"
mkdir -p "$DEBIAN_SNAPSHOT_LISTS/partial"
APT_SNAPSHOT_OPTIONS=(
  -o "Dir::Etc::sourcelist=$DEBIAN_SNAPSHOT_SOURCES"
  -o "Dir::Etc::sourceparts=-"
  -o "Dir::State::lists=$DEBIAN_SNAPSHOT_LISTS"
)
echo "== Debian snapshot provisioning ($DEBIAN_SNAPSHOT)"
if ! apt-get "${APT_SNAPSHOT_OPTIONS[@]}" update -qq; then
  echo "verified Debian snapshot $DEBIAN_SNAPSHOT is unavailable" >&2
  exit 1
fi
if ! DEBIAN_FRONTEND=noninteractive apt-get "${APT_SNAPSHOT_OPTIONS[@]}" install -y -qq \
  clang file g++-arm-linux-gnueabihf gcc-arm-linux-gnueabihf libclang-dev make python3 time; then
  echo "could not provision ARMv7 validation tools from Debian snapshot $DEBIAN_SNAPSHOT" >&2
  exit 1
fi
rustup target add "$TARGET"

RUSTC_VERSION="$(rustc --version)"
CARGO_VERSION="$(cargo --version)"
ARM_GCC_VERSION="$(arm-linux-gnueabihf-gcc --version | sed -n '1p')"
ARM_LD_VERSION="$(arm-linux-gnueabihf-ld --version | sed -n '1p')"
CLANG_VERSION="$(clang --version | sed -n '1p')"
printf 'rustc=%s\ncargo=%s\narm_gcc=%s\narm_ld=%s\nclang=%s\n' \
  "$RUSTC_VERSION" "$CARGO_VERSION" "$ARM_GCC_VERSION" "$ARM_LD_VERSION" "$CLANG_VERSION"

export CARGO_TERM_COLOR=never
if [ "${IGNITE_READER_RUN_HOST_TESTS:-0}" = 1 ]; then
  echo "== Reader engine tests (Linux host)"
  HOST_TARGET_DIR="${IGNITE_READER_HOST_TARGET_DIR:-/tmp/ignite-reader-host-target}"
  HOST_BUILD_LOG="$(mktemp)"
  HOST_RSS_LOG="$(mktemp)"
  CARGO_TARGET_DIR="$HOST_TARGET_DIR" cargo test \
    -p scribe-app \
    --lib \
    --locked \
    --features reader \
    --no-run \
    reader_engine 2>&1 | tee "$HOST_BUILD_LOG"
  HOST_TEST_BIN="$(
    sed -n 's/^[[:space:]]*Executable unittests src\/lib.rs (\(.*\))$/\1/p' \
      "$HOST_BUILD_LOG" | tail -n 1
  )"
  if [ -z "$HOST_TEST_BIN" ]; then
    echo "could not locate linked Linux reader test executable in Cargo output" >&2
    exit 1
  fi
  case "$HOST_TEST_BIN" in
    /*) ;;
    *) HOST_TEST_BIN="$ROOT/$HOST_TEST_BIN" ;;
  esac
  test -f "$HOST_TEST_BIN"
  timeout --signal=KILL 120s /usr/bin/time -v -o "$HOST_RSS_LOG" \
    "$HOST_TEST_BIN" reader_engine --nocapture
  HOST_PEAK_RSS_KIB="$(
    sed -n 's/^[[:space:]]*Maximum resident set size (kbytes):[[:space:]]*//p' \
      "$HOST_RSS_LOG"
  )"
  if ! [[ "$HOST_PEAK_RSS_KIB" =~ ^[0-9]+$ ]]; then
    echo "could not read Linux reader test peak RSS" >&2
    exit 1
  fi
  printf 'reader_host_peak_rss_kib=%s\nreader_host_native_crash=absent\nreader_host_oom=absent\n' \
    "$HOST_PEAK_RSS_KIB"
  rm -f "$HOST_BUILD_LOG" "$HOST_RSS_LOG"
  echo "reader_host_tests=passed"
fi

export CROSS_COMPILE=arm-linux-gnueabihf-
export CC=arm-linux-gnueabihf-gcc
export CXX=arm-linux-gnueabihf-g++
export LD=arm-linux-gnueabihf-ld
export AR=arm-linux-gnueabihf-ar
export RANLIB=arm-linux-gnueabihf-ranlib
export CC_armv7_unknown_linux_gnueabihf=arm-linux-gnueabihf-gcc
export CXX_armv7_unknown_linux_gnueabihf=arm-linux-gnueabihf-g++
export AR_armv7_unknown_linux_gnueabihf=arm-linux-gnueabihf-ar
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUSTFLAGS="-C link-arg=-static-libstdc++"
export BINDGEN_EXTRA_CLANG_ARGS_armv7_unknown_linux_gnueabihf="--target=arm-linux-gnueabihf --sysroot=/usr/arm-linux-gnueabihf"

echo "== Ordinary ARMv7 scribe-app link without reader"
CARGO_TARGET_DIR="$ORDINARY_TARGET_DIR" cargo build \
  -p scribe-app \
  --locked \
  --target "$TARGET" \
  --features scribe-app/restore_from_server \
  --bin scribe-app

ORDINARY_BIN="$ORDINARY_TARGET_DIR/$TARGET/debug/scribe-app"
test -f "$ORDINARY_BIN"
ORDINARY_MUPDF_OUTPUT="$(find "$ORDINARY_TARGET_DIR" -iname '*mupdf*' -print -quit)"
if [ -n "$ORDINARY_MUPDF_OUTPUT" ]; then
  echo "ordinary ARM target directory contains MuPDF output" >&2
  exit 1
fi
ORDINARY_SYMBOLS="$(arm-linux-gnueabihf-nm --defined-only "$ORDINARY_BIN")"
if grep -E 'scribe_app(13|::)reader_engine|mupdf|[[:space:]][Tt][[:space:]]+fz_' \
  <<<"$ORDINARY_SYMBOLS"; then
  echo "ordinary ARM scribe-app contains reader or MuPDF symbols" >&2
  exit 1
fi
echo "ordinary_arm_reader_symbols=absent"
echo "ordinary_arm_mupdf_outputs=absent"

BASELINE_BUILD_LOG="$(mktemp)"
READER_BUILD_LOG="$(mktemp)"
trap 'rm -f "$BASELINE_BUILD_LOG" "$READER_BUILD_LOG"' EXIT

echo "== Reader-disabled ARMv7 linked test executable"
CARGO_TARGET_DIR="$BASELINE_TARGET_DIR" cargo test \
  -p scribe-app \
  --lib \
  --locked \
  --no-run \
  --target "$TARGET" \
  --features scribe-app/restore_from_server \
  reader_engine 2>&1 | tee "$BASELINE_BUILD_LOG"

BASELINE_TEST_BIN="$(
  sed -n 's/^[[:space:]]*Executable unittests src\/lib.rs (\(.*\))$/\1/p' \
    "$BASELINE_BUILD_LOG" | tail -n 1
)"
if [ -z "$BASELINE_TEST_BIN" ]; then
  echo "could not locate linked reader-disabled scribe-app test executable in Cargo output" >&2
  exit 1
fi
case "$BASELINE_TEST_BIN" in
  /*) ;;
  *) BASELINE_TEST_BIN="$ROOT/$BASELINE_TEST_BIN" ;;
esac
test -f "$BASELINE_TEST_BIN"

echo "== Reader-enabled ARMv7 linked test executable"
CARGO_TARGET_DIR="$READER_TARGET_DIR" cargo test \
  -p scribe-app \
  --lib \
  --locked \
  --no-run \
  --target "$TARGET" \
  --features scribe-app/restore_from_server,scribe-app/reader \
  reader_engine 2>&1 | tee "$READER_BUILD_LOG"

READER_TEST_BIN="$(
  sed -n 's/^[[:space:]]*Executable unittests src\/lib.rs (\(.*\))$/\1/p' \
    "$READER_BUILD_LOG" | tail -n 1
)"
if [ -z "$READER_TEST_BIN" ]; then
  echo "could not locate linked scribe-app test executable in Cargo output" >&2
  exit 1
fi
case "$READER_TEST_BIN" in
  /*) ;;
  *) READER_TEST_BIN="$ROOT/$READER_TEST_BIN" ;;
esac
test -f "$READER_TEST_BIN"

python3 tools/ci/verify_reader_armv7_elf.py \
  "$READER_TEST_BIN" \
  --baseline-binary "$BASELINE_TEST_BIN" \
  --ordinary-binary "$ORDINARY_BIN" \
  --target-dir "$READER_TARGET_DIR" \
  --target "$TARGET"

echo "== Reader-enabled ARMv7 application lifecycle link"
CARGO_TARGET_DIR="$READER_TARGET_DIR" cargo build \
  -p scribe-app --locked --target "$TARGET" \
  --features scribe-app/restore_from_server,scribe-app/reader --bin scribe-app
test -f "$READER_TARGET_DIR/$TARGET/debug/scribe-app"
echo "reader_app_armv7_link=pass"

if [ "${IGNITE_READER_BUILD_PROBE:-0}" = 1 ]; then
  echo "== Release-profile ordinary ARMv7 executable"
  PROBE_TARGET_DIR="${IGNITE_READER_PROBE_TARGET_DIR:-/tmp/ignite-reader-probe-target}"
  RELEASE_BASELINE_DIR="${IGNITE_READER_RELEASE_BASELINE_DIR:-/tmp/ignite-reader-release-baseline}"
  PROBE_OUTPUT_DIR="${IGNITE_READER_PROBE_OUTPUT_DIR:-/tmp/ignite-reader-probe-output}"
  export CARGO_PROFILE_RELEASE_STRIP=none

  CARGO_TARGET_DIR="$RELEASE_BASELINE_DIR" cargo build \
    -p scribe-app --locked --release --target "$TARGET" \
    --features scribe-app/restore_from_server --bin scribe-app

  CARGO_TARGET_DIR="$PROBE_TARGET_DIR" cargo build \
    -p scribe-app --locked --release --target "$TARGET" \
    --features scribe-app/restore_from_server,scribe-app/reader --bin reader-probe

  ORDINARY_RELEASE="$RELEASE_BASELINE_DIR/$TARGET/release/scribe-app"
  PROBE_UNSTRIPPED="$PROBE_TARGET_DIR/$TARGET/release/reader-probe"
  test -f "$ORDINARY_RELEASE"
  test -f "$PROBE_UNSTRIPPED"

  mkdir -p "$PROBE_OUTPUT_DIR"
  PROBE_STRIPPED="$PROBE_OUTPUT_DIR/reader-probe-armv7hf"
  install -m 0755 "$PROBE_UNSTRIPPED" "$PROBE_STRIPPED"
  arm-linux-gnueabihf-strip --strip-all "$PROBE_STRIPPED"

  python3 tools/ci/verify_reader_probe_armv7.py \
    --unstripped "$PROBE_UNSTRIPPED" \
    --stripped "$PROBE_STRIPPED" \
    --ordinary "$ORDINARY_RELEASE"

  echo "reader_probe_artifact=$PROBE_STRIPPED"
  echo "reader_probe_distribution=developer_only_not_published"
fi

if [ "${IGNITE_READER_BUILD_APP_RELEASE:-0}" = 1 ]; then
  # Developer-only physical-QA comparison pair. Both variants share the release profile,
  # compiler, path remapping and customer feature set (tools/docker_build_armv7hf.sh); only
  # `reader` differs. RUSTFLAGS replaces the target rustflags, so the libstdc++ link argument
  # is repeated here and applied to both variants. Neither output is packaged or published.
  echo "== Release-optimized ordinary and reader-enabled ARMv7 applications"
  APP_ORDINARY_DIR="${IGNITE_READER_APP_ORDINARY_DIR:-/tmp/ignite-reader-app-ordinary}"
  APP_READER_DIR="${IGNITE_READER_APP_READER_DIR:-/tmp/ignite-reader-app-reader}"
  APP_OUTPUT_DIR="${IGNITE_READER_APP_OUTPUT_DIR:-/tmp/ignite-reader-app-output}"
  APP_RUSTFLAGS="--remap-path-prefix=$ROOT=. --remap-path-prefix=/usr/local/cargo/registry=deps --remap-path-prefix=/usr/local/cargo/git=deps -C link-arg=-static-libstdc++"
  printf 'reader_app_release_rustflags=%s\n' "$APP_RUSTFLAGS"

  RUSTFLAGS="$APP_RUSTFLAGS" CARGO_PROFILE_RELEASE_STRIP=none CARGO_TARGET_DIR="$APP_ORDINARY_DIR" \
    cargo build -p scribe-app --locked --release --target "$TARGET" \
    --features scribe-app/restore_from_server --bin scribe-app
  RUSTFLAGS="$APP_RUSTFLAGS" CARGO_PROFILE_RELEASE_STRIP=none CARGO_TARGET_DIR="$APP_READER_DIR" \
    cargo build -p scribe-app --locked --release --target "$TARGET" \
    --features scribe-app/restore_from_server,scribe-app/reader --bin scribe-app

  mkdir -p "$APP_OUTPUT_DIR"
  APP_OUTPUT_DIR="$(cd "$APP_OUTPUT_DIR" && pwd -P)"
  for variant in ordinary reader; do
    case "$variant" in
      ordinary) built="$APP_ORDINARY_DIR/$TARGET/release/scribe-app" ;;
      reader) built="$APP_READER_DIR/$TARGET/release/scribe-app" ;;
    esac
    test -f "$built"
    install -m 0755 "$built" "$APP_OUTPUT_DIR/scribe-app-$variant-unstripped"
    install -m 0755 "$built" "$APP_OUTPUT_DIR/scribe-app-$variant"
    arm-linux-gnueabihf-strip --strip-all "$APP_OUTPUT_DIR/scribe-app-$variant"
  done

  if arm-linux-gnueabihf-nm --defined-only "$APP_OUTPUT_DIR/scribe-app-ordinary-unstripped" \
    | grep -E 'scribe_app(13|::)reader_engine|mupdf|[[:space:]][Tt][[:space:]]+fz_'; then
    echo "ordinary release scribe-app contains reader or MuPDF symbols" >&2
    exit 1
  fi
  echo "reader_app_release_ordinary_reader_symbols=absent"

  # Reuse the reviewed release-artifact checks: ELF32 ARM hard-float, stripped/unstripped roles,
  # forbidden symbols, linked MuPDF, approved added libraries and no higher GLIBC requirement.
  (cd tools/ci && python3 - "$APP_OUTPUT_DIR" <<'PY'
import sys
from pathlib import Path

import verify_reader_armv7_elf as elf
import verify_reader_probe_armv7 as release

out = Path(sys.argv[1])
ordinary = out / "scribe-app-ordinary"
ordinary_full = out / "scribe-app-ordinary-unstripped"
if not elf.verify_elf(ordinary, "stripped ordinary release app")["stripped"]:
    raise elf.VerificationError("ordinary deployment copy must be stripped")
ordinary_libs = elf.verify_dynamic_libraries(ordinary, "stripped ordinary release app")
ordinary_full_libs = elf.verify_dynamic_libraries(ordinary_full, "ordinary release app")
if {name for name, _ in ordinary_libs} != {name for name, _ in ordinary_full_libs}:
    raise elf.VerificationError("stripping changed ordinary dynamic dependencies")
_, ordinary_max = elf.glibc_requirements(ordinary, "stripped ordinary release app")
_, ordinary_full_max = elf.glibc_requirements(ordinary_full, "ordinary release app")
if ordinary_max != ordinary_full_max:
    raise elf.VerificationError("stripping changed ordinary GLIBC requirements")
report = release.verify_release_probe(
    out / "scribe-app-reader-unstripped",
    out / "scribe-app-reader",
    ordinary_full,
)
for key, value in report.items():
    print(f"{key.replace('reader_probe_', 'reader_app_release_')}={value}")
PY
  )

  for name in scribe-app-ordinary scribe-app-ordinary-unstripped scribe-app-reader scribe-app-reader-unstripped; do
    artifact="$APP_OUTPUT_DIR/$name"
    printf '%s sha256=%s bytes=%s\n' "$(basename "$artifact")" \
      "$(sha256sum "$artifact" | cut -d' ' -f1)" "$(stat -c %s "$artifact")"
  done
  echo "reader_app_release_output=$APP_OUTPUT_DIR"
  echo "reader_app_release_distribution=developer_only_not_published"
  echo "READER_APP_ARMV7_RELEASE_OK"
fi
