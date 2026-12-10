#!/usr/bin/env bash
# Production reader inclusion guard (replaces check_reader_isolation.sh since FT.5B.3).
#
# The official Kindle build includes the Books reader (MuPDF). This fails CI unless:
#   1. the official ARM build enables exactly the production features and builds only the
#      scribe-app executable (no diagnostic or qualification binaries);
#   2. the official host script passes the reader options to the host and the app;
#   3. MuPDF is in the production dependency graph, and stays out of builds without the
#      `reader` feature (developer and host builds, which do not need the C toolchain);
#   4. packaging stages only scribe-app and scribe-lifecycle, and no diagnostic, harness or QA
#      component reaches the payload or the installer;
#   5. the experimental Ignite TV casting feature (FT.4D.2a, `experimental_roku_cast`) is off by
#      default and never enabled by the official build, CI release jobs or packaging.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

fail() { echo "READER PRODUCTION FAIL: $*" >&2; exit 1; }

build=tools/docker_build_armv7hf.sh
host=deployment/kindle/scribe-lifecycle-host.sh
manifest=ignite/kindle/scribe-app/Cargo.toml

# 1) Official ARM build: reader + restore_from_server, scribe-app executable only.
grep -qE -- '--bin scribe-app --locked --release --target "\$TARGET" \\$' "$build" \
  || fail "$build does not build the scribe-app executable alone"
grep -qxE -- '  --features scribe-app/restore_from_server,scribe-app/reader' "$build" \
  || fail "$build does not enable the production features (restore_from_server, reader)"
[ "$(grep -c -- '--features' "$build")" = 1 ] \
  || fail "$build enables features outside the scribe-app production build"
if grep -vE '^\s*#' "$build" \
  | grep -nE 'reader-probe|durable-write-bench|kindle.supervisor.harness|reader_probe|IGNITE_READER_BUILD'; then
  fail "$build references a diagnostic or qualification build"
fi
grep -q 'verify_production_armv7.py' "$build" || fail "$build does not verify its executables"

# 2) Production host script: display-state relay (host) and reader library (app).
host_part="$(sed -n '/^exec \/mnt\/us\/scribe-app\/bin\/scribe-lifecycle --host/,/ -- \\$/p' "$host")"
child_part="$(sed -n '/ -- \\$/,$p' "$host" | tail -n +2)"
grep -qx -- '  --experimental-display-monitor \\' <<<"$host_part" \
  || fail "$host does not pass --experimental-display-monitor to the host"
grep -q -- '--reader-display-library' <<<"$child_part" \
  || fail "$host does not pass --reader-display-library to the app"
if grep -q -- '--reader-display-root\|--reader-root' "$host"; then
  fail "$host overrides the built-in reader root"
fi

# 3) Dependency graphs.
if grep -nE '^default\s*=.*reader' "$manifest"; then
  fail "scribe-app enables reader by default (developer and host builds must not need MuPDF)"
fi
for args in "" "--target armv7-unknown-linux-gnueabihf --features restore_from_server"; do
  # shellcheck disable=SC2086
  if cargo tree -p scribe-app --locked -e normal,build --prefix none $args | grep -E '^mupdf'; then
    fail "mupdf is in scribe-app's dependency graph without the reader feature ($args)"
  fi
done
production="$(cargo tree -p scribe-app --locked -e normal,build --prefix none \
  --target armv7-unknown-linux-gnueabihf --features restore_from_server,reader)"
grep -qE '^mupdf v' <<<"$production" || fail "mupdf is missing from the production graph"
grep -qE '^mupdf-sys v' <<<"$production" || fail "mupdf-sys is missing from the production graph"

# 4) Packaging: two executables, no diagnostic, harness or QA component.
python3 - <<'PY' || fail "the payload contract stages executables other than scribe-app and scribe-lifecycle"
import sys
sys.path.insert(0, "deployment/kindle")
from release_component_profiles import PACKAGE_RELATIVE
bins = sorted(rel for rel in PACKAGE_RELATIVE.values() if rel and rel.startswith("bin/"))
raise SystemExit(0 if bins == ["bin/scribe-app", "bin/scribe-lifecycle"] else 1)
PY
for file in deployment/kindle/package_release.py scripts/kindle/package-release.sh \
  scripts/kindle/package-release.ps1 deployment/kindle/sfx/build_sfx.py \
  deployment/kindle/sfx/Install-Ignite.sfx.sh deployment/kindle/lib/*.sh; do
  if grep -vE '^\s*#' "$file" \
    | grep -nE 'reader-probe|reader_probe|durable-write-bench|kindle-supervisor-harness|ink-probe|deployment/kindle/qa|tools/qa|u1c1'; then
    fail "$file references a diagnostic, harness or QA component"
  fi
done

# 5) Experimental casting stays out of production builds.
if grep -nE '^default\s*=.*experimental_roku_cast' "$manifest"; then
  fail "scribe-app enables experimental_roku_cast by default"
fi
grep -qE '^experimental_roku_cast = \["dep:flate2"\]$' "$manifest" \
  || fail "$manifest must declare experimental_roku_cast as an opt-in feature"
# CI may test the feature (ci.yml), but nothing that builds or publishes a release may enable it.
for file in "$build" .github/workflows/release-promote.yml \
  deployment/kindle/package_release.py scripts/kindle/package-release.sh \
  scripts/kindle/package-release.ps1; do
  if grep -vE '^\s*#' "$file" | grep -n 'experimental_roku_cast'; then
    fail "$file enables the experimental casting feature"
  fi
done
production_symbols="$(cargo tree -p scribe-app --locked -e features --prefix none \
  --target armv7-unknown-linux-gnueabihf --features restore_from_server,reader)"
if grep -q 'experimental_roku_cast' <<<"$production_symbols"; then
  fail "the production feature graph includes experimental_roku_cast"
fi

echo "reader production: ok"
