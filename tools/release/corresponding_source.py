#!/usr/bin/env python3
"""Complete corresponding-source archive for a reader-enabled Ignite release.

GitHub's automatic source archives omit git submodules, so they are not the complete
corresponding source of an installer that links MuPDF (AGPL-3.0). This tool writes
``ignite-<version>-source.tar.gz``: every tracked file of the repository and of every submodule,
recursively (vendor/mupdf-sys/mupdf and its thirdparty/ submodules at their recorded revisions),
which includes the build scripts, the pinned toolchain references and the build-time MuPDF
patches (vendor/mupdf-sys/build.rs). Two files are added at the archive root:

* ``SOURCE-MANIFEST.sha256``  ``<sha256>  <mode>  <path>`` for every member, sorted;
* ``SOURCE-PROVENANCE.txt``   version, commit, source state, submodule revisions, manifest digest.

The archive is deterministic: sorted members, fixed owner and mtime (the commit time), gzip
without timestamp. ``--require-clean`` (CI and releases) refuses a working tree that differs
from its commit, so the archive equals the tagged sources; without it the working tree is
archived and recorded as ``source_state=worktree`` (local candidates only).

  corresponding_source.py build  --version X.Y.Z --out-dir DIR [--require-clean]
  corresponding_source.py verify --archive A [--repo-root R] [--version X.Y.Z] [--require-clean]
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import os
import re
import stat
import subprocess
import sys
import tarfile
from dataclasses import dataclass
from pathlib import Path

PROVENANCE_HEADER = "IGNITE_CORRESPONDING_SOURCE_V1"
MANIFEST_NAME = "SOURCE-MANIFEST.sha256"
PROVENANCE_NAME = "SOURCE-PROVENANCE.txt"
MUPDF_PATH = "vendor/mupdf-sys/mupdf"
MUPDF_VERSION_HEADER = f"{MUPDF_PATH}/include/mupdf/fitz/version.h"

# Members a reader-enabled release's source must contain (build entry points, toolchain pins,
# MuPDF patches and license files). Paths relative to the source root.
REQUIRED_MEMBERS = (
    "LICENSE",
    "NOTICE",
    "Cargo.toml",
    "Cargo.lock",
    ".gitmodules",
    "ignite/VERSION",
    "ignite/assets/THIRD_PARTY_NOTICES.md",
    "ignite/kindle/scribe-app/Cargo.toml",
    "ignite/kindle/scribe-lifecycle/Cargo.toml",
    "vendor/README.md",
    "vendor/mupdf/LICENSE",
    "vendor/mupdf-sys/build.rs",
    "vendor/mupdf-sys/Cargo.toml",
    MUPDF_VERSION_HEADER,
    f"{MUPDF_PATH}/COPYING",
    f"{MUPDF_PATH}/Makefile",
    "tools/pinned-docker-images.txt",
    "tools/docker_build_armv7hf.sh",
    "tools/ci/mupdf_build_env.sh",
    "tools/ci/verify_production_armv7.py",
    "tools/dropbear/PINNED.txt",
    "tools/dropbear/build-armv7hf-client.sh",
    "tools/dropbear/docker_build.sh",
    "scripts/kindle/package-release.sh",
    "deployment/kindle/package_release.py",
    "deployment/kindle/release_notices.py",
    "deployment/kindle/scribe-lifecycle-host.sh",
)


class SourceError(RuntimeError):
    pass


@dataclass(frozen=True)
class Member:
    path: str  # relative to the source root, POSIX
    kind: str  # "file" | "symlink"
    mode: int  # 0o644 / 0o755 for files, 0o777 for symlinks
    data: bytes  # file bytes, or the link target for symlinks

    @property
    def sha256(self) -> str:
        return hashlib.sha256(self.data).hexdigest()


def _git(repo: Path, *args: str) -> bytes:
    result = subprocess.run(["git", "-C", str(repo), *args], capture_output=True)
    if result.returncode != 0:
        raise SourceError(
            f"git {' '.join(args)} in {repo} failed: "
            + result.stderr.decode("utf-8", "replace").strip()
        )
    return result.stdout


def _submodules(repo: Path, prefix: str = "") -> list[tuple[str, str]]:
    """(path, recorded commit) for every submodule, recursively, from the index gitlinks."""
    found: list[tuple[str, str]] = []
    for entry in _git(repo, "ls-files", "-z", "-s").split(b"\0"):
        if not entry:
            continue
        info, _, path = entry.partition(b"\t")
        mode, sha, _stage = info.decode().split()
        if mode != "160000":
            continue
        rel = prefix + path.decode("utf-8")
        found.append((rel, sha))
        sub = repo / path.decode("utf-8")
        if not (sub / ".git").exists():
            raise SourceError(f"submodule {rel} is not initialized (git submodule update --init --recursive)")
        head = _git(sub, "rev-parse", "HEAD").decode().strip()
        if head != sha:
            raise SourceError(f"submodule {rel} is at {head}, not its recorded {sha}")
        found.extend(_submodules(sub, rel + "/"))
    return found


def _members(repo: Path, prefix: str = "") -> list[Member]:
    members: list[Member] = []
    for entry in _git(repo, "ls-files", "-z", "-s").split(b"\0"):
        if not entry:
            continue
        info, _, raw = entry.partition(b"\t")
        mode = info.decode().split()[0]
        path = raw.decode("utf-8")
        full = repo / path
        if mode == "160000":
            members.extend(_members(full, f"{prefix}{path}/"))
            continue
        if not os.path.lexists(full):
            continue  # deleted in the working tree (refused by --require-clean)
        members.append(_member(full, prefix + path, executable=(mode == "100755")))
    for raw in _git(repo, "ls-files", "-z", "--others", "--exclude-standard").split(b"\0"):
        if raw:
            full = repo / raw.decode("utf-8")
            info = full.lstat()
            members.append(
                _member(full, prefix + raw.decode("utf-8"), executable=bool(info.st_mode & 0o111))
            )
    return members


def _member(full: Path, rel: str, executable: bool) -> Member:
    info = full.lstat()
    if stat.S_ISLNK(info.st_mode):
        return Member(rel, "symlink", 0o777, os.readlink(full).encode("utf-8"))
    if not stat.S_ISREG(info.st_mode):
        raise SourceError(f"not a regular file or symlink: {rel}")
    return Member(rel, "file", 0o755 if executable else 0o644, full.read_bytes())


def _dirty(repo: Path) -> bool:
    status = _git(repo, "status", "--porcelain=v1", "--ignore-submodules=none", "--untracked-files=all")
    return bool(status.strip())


def collect(repo: Path, require_clean: bool) -> tuple[list[Member], dict[str, str], list[tuple[str, str]]]:
    submodules = _submodules(repo)
    dirty = _dirty(repo) or any(_dirty(repo / path) for path, _ in submodules)
    if dirty and require_clean:
        raise SourceError("working tree differs from its commit (--require-clean)")
    members = sorted(_members(repo), key=lambda m: m.path)
    seen: set[str] = set()
    for member in members:
        if member.path in seen:
            raise SourceError(f"duplicate member {member.path}")
        seen.add(member.path)
    info = {
        "git_head": _git(repo, "rev-parse", "HEAD").decode().strip(),
        "commit_time": _git(repo, "log", "-1", "--format=%ct").decode().strip(),
        "source_state": "worktree" if dirty else "clean",
    }
    return members, info, submodules


def manifest_bytes(members: list[Member]) -> bytes:
    return "".join(
        f"{m.sha256}  {m.mode:04o}{'l' if m.kind == 'symlink' else ''}  {m.path}\n"
        for m in members
    ).encode("utf-8")


def provenance_bytes(
    version: str, info: dict[str, str], submodules: list[tuple[str, str]], manifest: bytes, count: int
) -> bytes:
    lines = [
        PROVENANCE_HEADER,
        "schema=1",
        f"version={version}",
        f"git_head={info['git_head']}",
        f"source_state={info['source_state']}",
        f"file_count={count}",
        f"manifest_sha256={hashlib.sha256(manifest).hexdigest()}",
        f"submodule_count={len(submodules)}",
        *(f"submodule={path} {sha}" for path, sha in submodules),
        "build=tools/docker_build_armv7hf.sh (pinned rust_armv7hf image, tools/pinned-docker-images.txt)",
        "package=scripts/kindle/package-release.sh",
        "",
    ]
    return "\n".join(lines).encode("utf-8")


def archive_name(version: str) -> str:
    return f"ignite-{version}-source.tar.gz"


def build(repo: Path, version: str, out_dir: Path, require_clean: bool) -> Path:
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+([.-][A-Za-z0-9.-]+)?", version):
        raise SourceError(f"invalid version {version!r}")
    members, info, submodules = collect(repo, require_clean)
    if not submodules:
        raise SourceError("no submodules found; the MuPDF sources are required")
    return write_archive(out_dir, version, members, info, submodules)


def write_archive(
    out_dir: Path,
    version: str,
    members: list[Member],
    info: dict[str, str],
    submodules: list[tuple[str, str]],
) -> Path:
    """Write the archive and its .sha256 sidecar from already collected members."""
    members = sorted(members, key=lambda m: m.path)
    manifest = manifest_bytes(members)
    provenance = provenance_bytes(version, info, submodules, manifest, len(members))
    root = f"ignite-{version}-source"
    mtime = int(info["commit_time"])
    out_dir.mkdir(parents=True, exist_ok=True)
    target = out_dir / archive_name(version)
    with target.open("wb") as handle, gzip.GzipFile(
        filename="", mode="wb", fileobj=handle, mtime=0, compresslevel=9
    ) as gz, tarfile.open(fileobj=gz, mode="w", format=tarfile.PAX_FORMAT) as tar:

        def add(path: str, kind: str, mode: int, data: bytes) -> None:
            entry = tarfile.TarInfo(f"{root}/{path}")
            entry.mtime = mtime
            entry.uid = entry.gid = 0
            entry.uname = entry.gname = ""
            entry.mode = mode
            if kind == "symlink":
                entry.type = tarfile.SYMTYPE
                entry.linkname = data.decode("utf-8")
                tar.addfile(entry)
            else:
                entry.size = len(data)
                tar.addfile(entry, io.BytesIO(data))

        add(PROVENANCE_NAME, "file", 0o644, provenance)
        add(MANIFEST_NAME, "file", 0o644, manifest)
        for member in members:
            add(member.path, member.kind, member.mode, member.data)
    digest = hashlib.sha256(target.read_bytes()).hexdigest()
    (out_dir / f"{target.name}.sha256").write_text(f"{digest}  {target.name}\n", encoding="utf-8")
    return target


def _read_archive(archive: Path) -> tuple[str, dict[str, Member], bytes, bytes]:
    members: dict[str, Member] = {}
    root = ""
    provenance = manifest = b""
    with tarfile.open(archive, mode="r:gz") as tar:
        for entry in tar:
            top, _, rel = entry.name.partition("/")
            if not root:
                root = top
            if top != root or not rel or rel.startswith("/") or ".." in rel.split("/"):
                raise SourceError(f"unsafe or foreign member {entry.name}")
            if entry.isreg():
                data = tar.extractfile(entry).read()  # type: ignore[union-attr]
                kind = "file"
            elif entry.issym():
                data = entry.linkname.encode("utf-8")
                kind = "symlink"
            else:
                raise SourceError(f"unexpected member type {entry.name}")
            if rel == PROVENANCE_NAME:
                provenance = data
                continue
            if rel == MANIFEST_NAME:
                manifest = data
                continue
            if rel in members:
                raise SourceError(f"duplicate member {rel}")
            members[rel] = Member(rel, kind, entry.mode & 0o7777, data)
    return root, members, provenance, manifest


def verify(
    archive: Path,
    repo: Path | None,
    version: str | None,
    require_clean: bool,
    *,
    expected_commit: str | None = None,
    required: tuple[str, ...] = REQUIRED_MEMBERS,
    reader_checks: bool = True,
) -> dict[str, str]:
    expected_sum = archive.with_name(archive.name + ".sha256")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if expected_sum.is_file() and expected_sum.read_text(encoding="utf-8").split()[0] != digest:
        raise SourceError("archive does not match its .sha256 sidecar")
    root, members, provenance, manifest = _read_archive(archive)
    fields: dict[str, list[str]] = {}
    lines = provenance.decode("utf-8").splitlines()
    if not lines or lines[0] != PROVENANCE_HEADER:
        raise SourceError("missing or malformed SOURCE-PROVENANCE.txt")
    for line in lines[1:]:
        key, sep, value = line.partition("=")
        if sep:
            fields.setdefault(key, []).append(value)
    one = {key: values[0] for key, values in fields.items()}
    ordered = sorted(members.values(), key=lambda m: m.path)
    if manifest != manifest_bytes(ordered):
        raise SourceError("archive members do not match SOURCE-MANIFEST.sha256")
    if one.get("manifest_sha256") != hashlib.sha256(manifest).hexdigest():
        raise SourceError("manifest digest does not match SOURCE-PROVENANCE.txt")
    if one.get("file_count") != str(len(members)):
        raise SourceError("file count does not match SOURCE-PROVENANCE.txt")
    if version is not None and (one.get("version") != version or root != f"ignite-{version}-source"):
        raise SourceError(f"archive is not version {version}")
    if expected_commit is not None and one.get("git_head") != expected_commit:
        raise SourceError(f"archive commit {one.get('git_head')} is not {expected_commit}")
    if require_clean and one.get("source_state") != "clean":
        raise SourceError("archive was built from a modified working tree")
    missing = [path for path in required if path not in members]
    if missing:
        raise SourceError("required members missing: " + ", ".join(missing))
    submodules = [value.split() for value in fields.get("submodule", [])]
    if one.get("submodule_count") != str(len(submodules)) or not submodules:
        raise SourceError("submodule records do not match SOURCE-PROVENANCE.txt")
    for path, _sha in submodules:
        if not any(name.startswith(path + "/") for name in members):
            raise SourceError(f"submodule {path} has no files in the archive")
    if reader_checks:
        _verify_reader_sources(members, submodules)
    report = {
        "source_archive": archive.name,
        "source_archive_sha256": digest,
        "source_archive_bytes": str(archive.stat().st_size),
        "source_version": one.get("version", ""),
        "source_git_head": one.get("git_head", ""),
        "source_state": one.get("source_state", ""),
        "source_file_count": str(len(members)),
        "source_submodule_count": str(len(submodules)),
        "source_required_members": "present",
    }
    if repo is not None:
        live, info, live_submodules = collect(repo, require_clean)
        if info["git_head"] != one.get("git_head"):
            raise SourceError("archive commit differs from the checkout")
        if [list(s) for s in live_submodules] != submodules:
            raise SourceError("archive submodule revisions differ from the checkout")
        if manifest_bytes(live) != manifest:
            raise SourceError("archive contents differ from the checkout")
        report["source_matches_checkout"] = "true"
    return report


def _verify_reader_sources(members: dict[str, Member], submodules: list[list[str]]) -> None:
    if not any(path == MUPDF_PATH for path, _ in submodules):
        raise SourceError("MuPDF submodule not recorded")
    header = members.get(MUPDF_VERSION_HEADER)
    if header is None:
        raise SourceError(f"missing {MUPDF_VERSION_HEADER}")
    version_header = header.data.decode("utf-8", "replace")
    if '#define FZ_VERSION "1.28.6"' not in version_header:
        raise SourceError("MuPDF sources are not version 1.28.6")
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "deployment" / "kindle"))
    from release_notices import MUPDF_COMPONENTS  # noqa: E402

    for _component, _license, files in MUPDF_COMPONENTS:
        for rel in files:
            if f"{MUPDF_PATH}/{rel}" not in members:
                raise SourceError(f"MuPDF license file missing: {MUPDF_PATH}/{rel}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    default_repo = Path(__file__).resolve().parents[2]
    b = sub.add_parser("build")
    b.add_argument("--repo-root", type=Path, default=default_repo)
    b.add_argument("--version", required=True)
    b.add_argument("--out-dir", type=Path, required=True)
    b.add_argument("--require-clean", action="store_true")
    v = sub.add_parser("verify")
    v.add_argument("--archive", type=Path, required=True)
    v.add_argument("--repo-root", type=Path, default=None)
    v.add_argument("--version", default=None)
    v.add_argument("--require-clean", action="store_true")
    v.add_argument("--expected-commit", default=None)
    args = parser.parse_args(argv)
    try:
        if args.command == "build":
            target = build(args.repo_root.resolve(), args.version, args.out_dir, args.require_clean)
            print(f"source_archive={target}")
            print(f"source_archive_sha256={hashlib.sha256(target.read_bytes()).hexdigest()}")
            print(f"source_archive_bytes={target.stat().st_size}")
        else:
            repo = args.repo_root.resolve() if args.repo_root else None
            report = verify(
                args.archive,
                repo,
                args.version,
                args.require_clean,
                expected_commit=args.expected_commit,
            )
            for key, value in report.items():
                print(f"{key}={value}")
            print("CORRESPONDING_SOURCE_OK")
    except (SourceError, OSError, tarfile.TarError) as exc:
        print(f"corresponding_source.py: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
