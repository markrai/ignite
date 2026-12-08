#!/usr/bin/env python3
"""Generate the Kindle payload's third-party notices file (NOTICES.txt).

The official installer ships two licensing files under assets/licenses/ignite/:

* ``LICENSE``      Ignite's AGPL-3.0 text (the repository root LICENSE, unchanged);
* ``NOTICES.txt``  this module's output: Ignite's NOTICE, THIRD_PARTY_NOTICES.md, and the full
                   license texts of every third-party component in the shipped executables.

The texts come from the exact sources of the build:

* Rust crates: the normal (linked, non-proc-macro) dependency closure of ``scribe-app`` (with the
  production features) and ``scribe-lifecycle`` for armv7-unknown-linux-gnueabihf, resolved by
  ``cargo metadata --locked`` (crate sources are checksum-verified against Cargo.lock);
* MuPDF and the components compiled into it: the pinned ``vendor/mupdf-sys/mupdf`` submodule;
* Dropbear: the LICENSE of the verified upstream tarball (tools/dropbear/docker_build.sh).

Output is deterministic. Identical license texts are written once and referenced afterwards.
Generation fails when a linked crate ships no license file, unless it is listed in
``CRATES_WITHOUT_LICENSE_FILE`` with the file that covers it.

  release_notices.py generate --repo-root . --dropbear-dir target/dropbear-kindle \
      --out target/kindle-notices/NOTICES.txt
  release_notices.py check --repo-root . --notices target/kindle-notices/NOTICES.txt
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

HEADER = "IGNITE_KINDLE_NOTICES_V1"
TARGET = "armv7-unknown-linux-gnueabihf"
# Production features of the official ARM build (tools/docker_build_armv7hf.sh).
APP_FEATURES = ("scribe-app/restore_from_server", "scribe-app/reader")
ROOT_PACKAGES = ("scribe-app", "scribe-lifecycle")
MUPDF_DIR = Path("vendor/mupdf-sys/mupdf")
MUPDF_VERSION = "1.28.6"
DROPBEAR_VERSION = "2024.85"

LICENSE_FILE_RE = re.compile(r"(?i)^(licen[cs]e|copying|notice|unlicense|copyright)([-._].*)?$")

# Path crates without their own license file, and the file that licenses them.
CRATES_WITHOUT_LICENSE_FILE = {
    "mupdf-sys": "vendor/mupdf/LICENSE",
}

# Components compiled into MuPDF for Ignite (ignite/assets/THIRD_PARTY_NOTICES.md), with the
# license files of the pinned submodule that must accompany the binary.
MUPDF_COMPONENTS: tuple[tuple[str, str, tuple[str, ...]], ...] = (
    ("MuPDF " + MUPDF_VERSION, "AGPL-3.0-or-later", ("COPYING",)),
    (
        "FreeType",
        "FTL",
        ("thirdparty/freetype/LICENSE.TXT", "thirdparty/freetype/docs/FTL.TXT"),
    ),
    ("HarfBuzz", "Old MIT", ("thirdparty/harfbuzz/COPYING",)),
    ("Gumbo HTML parser", "Apache-2.0", ("thirdparty/gumbo-parser/COPYING",)),
    (
        "jbig2dec",
        "AGPL-3.0-or-later",
        ("thirdparty/jbig2dec/LICENSE", "thirdparty/jbig2dec/COPYING"),
    ),
    ("Little CMS (lcms2mt)", "MIT", ("thirdparty/lcms2/LICENSE",)),
    ("OpenJPEG", "BSD-2-Clause", ("thirdparty/openjpeg/LICENSE",)),
    ("zlib", "Zlib", ("thirdparty/zlib/LICENSE",)),
    ("libjpeg (IJG)", "IJG", ("thirdparty/libjpeg/README",)),
    ("URW base-14 fonts", "OFL-1.1", ("resources/fonts/urw/OFL.txt",)),
)


class NoticesError(RuntimeError):
    pass


@dataclass(frozen=True)
class Crate:
    name: str
    version: str
    license: str
    source: str
    files: tuple[tuple[str, bytes], ...]  # (file name, bytes)


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _read_text_bytes(path: Path) -> bytes:
    data = path.read_bytes()
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        data = data.decode("latin-1").encode("utf-8")
    return data.replace(b"\r\n", b"\n").replace(b"\r", b"\n")


def cargo_metadata(repo: Path, cargo: str = "cargo") -> dict:
    argv = [
        cargo,
        "metadata",
        "--format-version",
        "1",
        "--locked",
        "--filter-platform",
        TARGET,
        "--features",
        ",".join(APP_FEATURES),
    ]
    result = subprocess.run(argv, cwd=repo, capture_output=True)
    if result.returncode != 0:
        raise NoticesError(
            "cargo metadata failed: " + result.stderr.decode("utf-8", "replace").strip()
        )
    return json.loads(result.stdout)


def linked_crates(repo: Path, metadata: dict) -> list[Crate]:
    """Third-party packages linked into the shipped executables (normal, non-proc-macro deps)."""
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    members = set(metadata["workspace_members"])
    roots = [i for i in members if packages[i]["name"] in ROOT_PACKAGES]
    if sorted(packages[i]["name"] for i in roots) != sorted(ROOT_PACKAGES):
        raise NoticesError("cargo metadata does not contain scribe-app and scribe-lifecycle")
    seen: set[str] = set()
    stack = list(roots)
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        for dep in nodes[pid]["deps"]:
            if not any(kind["kind"] is None for kind in dep["dep_kinds"]):
                continue
            package = packages[dep["pkg"]]
            if any("proc-macro" in target["kind"] for target in package["targets"]):
                continue
            stack.append(dep["pkg"])
    crates: list[Crate] = []
    for pid in seen - members:
        package = packages[pid]
        directory = Path(package["manifest_path"]).parent
        names = sorted(
            entry.name
            for entry in directory.iterdir()
            if entry.is_file() and LICENSE_FILE_RE.match(entry.name)
        )
        files = tuple((name, _read_text_bytes(directory / name)) for name in names)
        name = package["name"]
        if not files:
            covering = CRATES_WITHOUT_LICENSE_FILE.get(name)
            if covering is None:
                raise NoticesError(
                    f"linked crate {name} {package['version']} ships no license file"
                )
            files = ((covering, _read_text_bytes(repo / covering)),)
        source = package.get("source") or "path"
        if source != "path":
            source = source.split("+", 1)[0]
        crates.append(
            Crate(
                name=name,
                version=package["version"],
                license=package.get("license") or "(see license file)",
                source=source,
                files=files,
            )
        )
    crates.sort(key=lambda c: (c.name, c.version))
    return crates


def mupdf_revision(repo: Path) -> str:
    if not (repo / ".git").exists():
        try:
            result = subprocess.run(
                ["bash", "-c", '. tools/ci/mupdf_build_env.sh && mupdf_verify_sources "$PWD"'],
                cwd=repo, capture_output=True, text=True,
            )
        except OSError as exc:
            raise NoticesError(f"cannot validate extracted MuPDF sources: {exc}") from exc
        revisions = re.findall(r"^mupdf_native_revision=([0-9a-f]{40})$", result.stdout, re.MULTILINE)
        if (
            result.returncode != 0
            or len(revisions) != 1
            or "mupdf_source=corresponding-source-archive" not in result.stdout.splitlines()
        ):
            raise NoticesError("extracted MuPDF source validation failed: " + result.stderr.strip())
        return revisions[0]
    result = subprocess.run(
        ["git", "-C", str(repo / MUPDF_DIR), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
    )
    revision = result.stdout.strip()
    if result.returncode != 0 or not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise NoticesError("MuPDF submodule is not initialized (git submodule update --init --recursive)")
    return revision


class _Writer:
    def __init__(self) -> None:
        self.parts: list[bytes] = []
        self.texts: dict[str, int] = {}

    def line(self, text: str = "") -> None:
        self.parts.append(text.encode("utf-8") + b"\n")

    def text(self, label: str, data: bytes) -> None:
        digest = sha256_hex(data)
        known = self.texts.get(digest)
        if known is not None:
            self.line(f"--- {label}: identical to text [T{known}] above")
            return
        number = len(self.texts) + 1
        self.texts[digest] = number
        self.line(f"--- {label} [T{number}]")
        self.parts.append(data if data.endswith(b"\n") else data + b"\n")

    def bytes(self) -> bytes:
        return b"".join(self.parts)


def render(
    repo: Path, crates: list[Crate], dropbear_license: bytes, cargo_lock: bytes
) -> bytes:
    revision = mupdf_revision(repo)
    out = _Writer()
    out.line(HEADER)
    out.line("schema=1")
    out.line(f"cargo_lock_sha256={sha256_hex(cargo_lock)}")
    out.line(f"mupdf_revision={revision}")
    out.line(f"dropbear_license_sha256={sha256_hex(dropbear_license)}")
    out.line(f"crate_count={len(crates)}")
    out.line()
    out.line("Ignite third-party notices and license texts")
    out.line("============================================")
    out.line()
    out.line("Ignite is licensed under the GNU Affero General Public License, version 3 only")
    out.line("(LICENSE, next to this file). The complete corresponding source of this release,")
    out.line("including MuPDF and its third-party submodules at their recorded revisions, is")
    out.line("published with the release as ignite-<version>-source.tar.gz.")
    out.line()
    out.line("== Ignite NOTICE")
    out.parts.append(_read_text_bytes(repo / "NOTICE"))
    out.line()
    out.line("== Third-party notices (THIRD_PARTY_NOTICES.md)")
    out.parts.append(_read_text_bytes(repo / "ignite" / "assets" / "THIRD_PARTY_NOTICES.md"))
    out.line()
    out.line(f"== MuPDF {MUPDF_VERSION} and components compiled into it (commit {revision})")
    for component, license_id, files in MUPDF_COMPONENTS:
        out.line()
        out.line(f"-- {component} ({license_id})")
        for rel in files:
            path = repo / MUPDF_DIR / rel
            if not path.is_file():
                raise NoticesError(f"missing MuPDF license file {MUPDF_DIR / rel}")
            out.text(f"{MUPDF_DIR / rel}", _read_text_bytes(path))
    out.line()
    out.line(
        f"== Rust crates linked into scribe-app and scribe-lifecycle ({TARGET}, {len(crates)})"
    )
    for crate in crates:
        out.line()
        out.line(f"-- {crate.name} {crate.version} ({crate.license}) {crate.source}")
        for name, data in crate.files:
            out.text(f"{crate.name} {crate.version} {name}", data)
    out.line()
    out.line(f"== Dropbear SSH client {DROPBEAR_VERSION} (recovery transport)")
    out.text("dropbear LICENSE", dropbear_license)
    out.line()
    out.line("== Fonts")
    out.line("Source Sans 3 and Noto Emoji are licensed under the SIL Open Font License 1.1;")
    out.line("their license texts are installed in ../source-sans-3/ and ../noto-emoji/.")
    return out.bytes()


def generate(repo: Path, dropbear_dir: Path, cargo: str = "cargo") -> bytes:
    license_path = dropbear_dir / "LICENSE"
    if not license_path.is_file():
        raise NoticesError(
            f"missing Dropbear LICENSE at {license_path} (run tools/dropbear/docker_build.sh)"
        )
    crates = linked_crates(repo, cargo_metadata(repo, cargo))
    return render(
        repo,
        crates,
        _read_text_bytes(license_path),
        (repo / "Cargo.lock").read_bytes(),
    )


def header_fields(data: bytes) -> dict[str, str]:
    lines = data.split(b"\n", 7)
    if len(lines) < 7 or lines[0] != HEADER.encode() or lines[1] != b"schema=1":
        raise NoticesError("not an Ignite NOTICES.txt (header)")
    fields: dict[str, str] = {}
    for raw in lines[2:6]:
        key, sep, value = raw.decode("ascii", "replace").partition("=")
        if not sep:
            raise NoticesError("malformed NOTICES.txt header")
        fields[key] = value
    return fields


def check_current(repo: Path, data: bytes) -> dict[str, str]:
    """Refuse a NOTICES.txt generated for another Cargo.lock or MuPDF revision."""
    fields = header_fields(data)
    lock = sha256_hex((repo / "Cargo.lock").read_bytes())
    if fields.get("cargo_lock_sha256") != lock:
        raise NoticesError("NOTICES.txt was generated for a different Cargo.lock; regenerate it")
    if fields.get("mupdf_revision") != mupdf_revision(repo):
        raise NoticesError("NOTICES.txt was generated for a different MuPDF revision; regenerate it")
    for needle in (b"\n== Ignite NOTICE\n", b"\n== Dropbear SSH client", b"\n-- MuPDF "):
        if needle not in data:
            raise NoticesError("NOTICES.txt is missing a required section")
    return fields


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    gen = sub.add_parser("generate")
    gen.add_argument("--repo-root", type=Path, default=Path(__file__).resolve().parents[2])
    gen.add_argument("--dropbear-dir", type=Path, required=True)
    gen.add_argument("--out", type=Path, required=True)
    gen.add_argument("--cargo", default="cargo")
    chk = sub.add_parser("check")
    chk.add_argument("--repo-root", type=Path, default=Path(__file__).resolve().parents[2])
    chk.add_argument("--notices", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        repo = args.repo_root.resolve()
        if args.command == "generate":
            data = generate(repo, args.dropbear_dir.resolve(), args.cargo)
            check_current(repo, data)
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_bytes(data)
            print(
                f"notices={args.out} bytes={len(data)} sha256={sha256_hex(data)} "
                f"crates={header_fields(data)['crate_count']}"
            )
        else:
            fields = check_current(repo, args.notices.read_bytes())
            print("notices_current=true " + " ".join(f"{k}={v}" for k, v in fields.items()))
    except NoticesError as exc:
        print(f"release_notices.py: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
