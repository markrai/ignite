# shellcheck shell=bash
# Shared MuPDF build environment for the pinned ARMv7 container (rust_armv7hf in
# tools/pinned-docker-images.txt). Sourced, never executed, by:
#   tools/docker_build_armv7hf.sh       official production build (reader enabled)
#   tools/ci/validate_reader_armv7.sh   reader validation and developer-only artifacts
# so both use one MuPDF revision, one Debian snapshot and one cross toolchain.

MUPDF_DIR=vendor/mupdf-sys/mupdf
MUPDF_NATIVE_REVISION=da5f5eb890d7b3fb76903160b5f7f48ba1301492
MUPDF_VERSION=1.28.6
DEBIAN_SNAPSHOT=20260824T000000Z
DEBIAN_SNAPSHOT_SOURCES=/tmp/ignite-reader-debian-snapshot.list
DEBIAN_SNAPSHOT_LISTS=/tmp/ignite-reader-debian-snapshot-lists

# Refuses an absent, modified or incomplete MuPDF tree. $1 is the repository root (cwd).
mupdf_verify_sources() {
  local root="$1" repository status actual
  git config --global --add safe.directory "$root"
  while IFS= read -r repository; do
    git config --global --add safe.directory "$root/$repository"
  done < <(find "$MUPDF_DIR" -name .git -type f -printf '%h\n')

  if [ ! -d "$MUPDF_DIR/.git" ] && [ ! -f "$MUPDF_DIR/.git" ]; then
    echo "MuPDF native submodule is not initialized; run git submodule update --init --recursive" >&2
    return 1
  fi
  actual="$(git -C "$MUPDF_DIR" rev-parse HEAD)"
  if [ "$actual" != "$MUPDF_NATIVE_REVISION" ]; then
    echo "MuPDF native revision mismatch: expected $MUPDF_NATIVE_REVISION, got $actual" >&2
    return 1
  fi
  status="$(git submodule status --recursive "$MUPDF_DIR")"
  if grep -E '^[+-U]' <<<"$status"; then
    echo "MuPDF native submodule tree is incomplete or does not match its recorded revisions" >&2
    return 1
  fi
  if ! grep -Fxq "#define FZ_VERSION \"$MUPDF_VERSION\"" \
    "$MUPDF_DIR/include/mupdf/fitz/version.h"; then
    echo "MuPDF version header does not report $MUPDF_VERSION" >&2
    return 1
  fi
  printf 'mupdf_native_revision=%s\nmupdf_version=%s\n' "$actual" "$MUPDF_VERSION"
  printf '%s\n' "$status"
}

# Installs the MuPDF/bindgen/cross tools from the fixed Debian snapshot only.
mupdf_provision_toolchain() {
  printf '%s\n' \
    "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/$DEBIAN_SNAPSHOT bullseye main" \
    "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian-security/$DEBIAN_SNAPSHOT bullseye-security main" \
    "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/$DEBIAN_SNAPSHOT bullseye-updates main" \
    >"$DEBIAN_SNAPSHOT_SOURCES"
  mkdir -p "$DEBIAN_SNAPSHOT_LISTS/partial"
  local options=(
    -o "Dir::Etc::sourcelist=$DEBIAN_SNAPSHOT_SOURCES"
    -o "Dir::Etc::sourceparts=-"
    -o "Dir::State::lists=$DEBIAN_SNAPSHOT_LISTS"
  )
  echo "== Debian snapshot provisioning ($DEBIAN_SNAPSHOT)"
  if ! apt-get "${options[@]}" update -qq; then
    echo "verified Debian snapshot $DEBIAN_SNAPSHOT is unavailable" >&2
    return 1
  fi
  if ! DEBIAN_FRONTEND=noninteractive apt-get "${options[@]}" install -y -qq \
    clang file g++-arm-linux-gnueabihf gcc-arm-linux-gnueabihf libclang-dev make python3 time; then
    echo "could not provision ARMv7 validation tools from Debian snapshot $DEBIAN_SNAPSHOT" >&2
    return 1
  fi
}

mupdf_print_toolchain() {
  printf 'rustc=%s\ncargo=%s\narm_gcc=%s\narm_ld=%s\nclang=%s\n' \
    "$(rustc --version)" "$(cargo --version)" \
    "$(arm-linux-gnueabihf-gcc --version | sed -n '1p')" \
    "$(arm-linux-gnueabihf-ld --version | sed -n '1p')" \
    "$(clang --version | sed -n '1p')"
}

# Cross-compilation variables for MuPDF (make), its C++ components and bindgen.
mupdf_export_arm_env() {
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
}
