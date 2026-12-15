#!/usr/bin/env python3
"""Verify the official ARMv7 production executables (tools/docker_build_armv7hf.sh).

Production includes the Books reader: scribe-app must link MuPDF. The checks reuse the reviewed
reader ELF policy (tools/ci/verify_reader_armv7_elf.py):

* both shipped executables are ELF32 ARM hard-float and stripped;
* the unstripped inspection copy of scribe-app links MuPDF (``fz_`` text symbols) and contains
  none of the forbidden MuPDF components (MuJS, Tesseract, Brotli, gzip handler, CFF subsetting);
* stripping did not change dynamic dependencies or GLIBC requirements;
* shared libraries are limited to the glibc runtime set, and no executable requires a GLIBC
  version above ``GLIBC_CEILING`` (the accepted Kindle Scribe firmware 5.18.6 baseline).

Runs inside the pinned build container (needs the arm-linux-gnueabihf binutils).
"""

from __future__ import annotations

import argparse
import hashlib
import re
import sys
from pathlib import Path

import verify_reader_armv7_elf as elf

GLIBC_CEILING = "GLIBC_2.30"
ALLOWED_LIBRARIES = frozenset(
    {
        "ld-linux-armhf.so.3",
        "libc.so.6",
        "libdl.so.2",
        "libgcc_s.so.1",
        "libm.so.6",
        "libpthread.so.0",
        "librt.so.1",
        "libutil.so.1",
    }
)
MUPDF_TEXT_SYMBOL = re.compile(r"(?m)^\s*[0-9A-Fa-f]+\s+[Tt]\s+fz_[A-Za-z0-9_]+\s*$")
READER_ENGINE_SYMBOL = re.compile(r"scribe_app(13|::)reader_engine")


def _libraries(binary: Path, label: str) -> set[str]:
    names = {name for name, _ in elf.verify_dynamic_libraries(binary, label)}
    unapproved = names - ALLOWED_LIBRARIES
    if unapproved:
        raise elf.VerificationError(
            f"{label} needs unapproved shared libraries: {','.join(sorted(unapproved))}"
        )
    return names


def _glibc(binary: Path, label: str) -> str:
    _, maximum = elf.glibc_requirements(binary, label)
    if elf.glibc_key(maximum) > elf.glibc_key(GLIBC_CEILING):
        raise elf.VerificationError(f"{label} requires {maximum}, above {GLIBC_CEILING}")
    return maximum


def verify(app_unstripped: Path, app: Path, lifecycle: Path) -> dict[str, str]:
    for path in (app_unstripped, app, lifecycle):
        if not path.is_file():
            raise elf.VerificationError(f"missing ARMv7 executable: {path}")
    if elf.verify_elf(app_unstripped, "unstripped scribe-app")["stripped"]:
        raise elf.VerificationError("scribe-app inspection copy is already stripped")
    if not elf.verify_elf(app, "shipped scribe-app")["stripped"]:
        raise elf.VerificationError("shipped scribe-app must be stripped")
    if not elf.verify_elf(lifecycle, "shipped scribe-lifecycle")["stripped"]:
        raise elf.VerificationError("shipped scribe-lifecycle must be stripped")

    symbols = elf.run("arm-linux-gnueabihf-nm", "--defined-only", str(app_unstripped))
    elf.verify_reader_symbol_policy(symbols)
    if not MUPDF_TEXT_SYMBOL.search(symbols):
        raise elf.VerificationError("production scribe-app does not link MuPDF")
    if not READER_ENGINE_SYMBOL.search(symbols):
        raise elf.VerificationError("production scribe-app does not contain the reader engine")

    app_libs = _libraries(app, "shipped scribe-app")
    if app_libs != _libraries(app_unstripped, "unstripped scribe-app"):
        raise elf.VerificationError("stripping changed scribe-app dynamic dependencies")
    app_glibc = _glibc(app, "shipped scribe-app")
    if app_glibc != _glibc(app_unstripped, "unstripped scribe-app"):
        raise elf.VerificationError("stripping changed scribe-app GLIBC requirements")
    lifecycle_libs = _libraries(lifecycle, "shipped scribe-lifecycle")
    lifecycle_glibc = _glibc(lifecycle, "shipped scribe-lifecycle")

    def digest(path: Path) -> str:
        return hashlib.sha256(path.read_bytes()).hexdigest()

    return {
        "production_app_sha256": digest(app),
        "production_app_bytes": str(app.stat().st_size),
        "production_app_unstripped_sha256": digest(app_unstripped),
        "production_app_linked_mupdf": "present",
        "production_app_reader_engine": "present",
        "production_app_forbidden_symbols": "absent",
        "production_app_needed": ",".join(sorted(app_libs)),
        "production_app_max_glibc": app_glibc,
        "production_lifecycle_sha256": digest(lifecycle),
        "production_lifecycle_bytes": str(lifecycle.stat().st_size),
        "production_lifecycle_needed": ",".join(sorted(lifecycle_libs)),
        "production_lifecycle_max_glibc": lifecycle_glibc,
        "production_glibc_ceiling": GLIBC_CEILING,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app-unstripped", type=Path, required=True)
    parser.add_argument("--app", type=Path, required=True)
    parser.add_argument("--lifecycle", type=Path, required=True)
    args = parser.parse_args()
    for key, value in verify(args.app_unstripped, args.app, args.lifecycle).items():
        print(f"{key}={value}")
    print("PRODUCTION_ARMV7_OK")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except elf.VerificationError as exc:
        print(f"PRODUCTION ARMV7 FAIL: {exc}", file=sys.stderr)
        raise SystemExit(1)
