"""Tests for corresponding_source.py on a small fixture repository with a nested submodule."""

from __future__ import annotations

import gzip
import io
import subprocess
import sys
import tarfile
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import corresponding_source as cs  # noqa: E402

GIT_ENV = [
    "-c", "user.name=fixture", "-c", "user.email=fixture@invalid",
    "-c", "protocol.file.allow=always", "-c", "init.defaultBranch=main",
]


def git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *GIT_ENV, "-C", str(repo), *args], check=True, capture_output=True, text=True
    ).stdout


def make_repo(path: Path, files: dict[str, str]) -> Path:
    path.mkdir(parents=True)
    git(path, "init", "-q")
    for name, body in files.items():
        (path / name).parent.mkdir(parents=True, exist_ok=True)
        (path / name).write_text(body)
    git(path, "add", "-A")
    git(path, "commit", "-q", "-m", "fixture")
    return path


@pytest.fixture()
def repo(tmp_path: Path) -> Path:
    inner = make_repo(tmp_path / "inner", {"COPYING": "inner license\n"})
    lib = make_repo(tmp_path / "lib", {"lib.c": "int x;\n"})
    git(lib, "submodule", "add", "-q", str(inner), "thirdparty/inner")
    git(lib, "commit", "-q", "-m", "nested")
    top = make_repo(tmp_path / "top", {"LICENSE": "agpl\n", "build.sh": "#!/bin/sh\n"})
    (top / "build.sh").chmod(0o755)
    git(top, "add", "build.sh")
    git(top, "commit", "-q", "-m", "mode")
    git(top, "submodule", "add", "-q", str(lib), "vendor/lib")
    git(top, "commit", "-q", "-m", "submodule")
    git(top, "submodule", "update", "--init", "--recursive", "-q")
    return top


def build(repo: Path, out: Path, **kw) -> Path:
    return cs.build(repo, "1.2.3", out, kw.get("require_clean", True))


def verify(archive: Path, repo: Path | None = None, **kw):
    return cs.verify(
        archive, repo, kw.get("version", "1.2.3"), kw.get("require_clean", True),
        required=("LICENSE", "vendor/lib/lib.c", "vendor/lib/thirdparty/inner/COPYING"),
        reader_checks=False,
    )


def test_archive_contains_nested_submodules_and_is_deterministic(repo: Path, tmp_path: Path):
    first = build(repo, tmp_path / "a")
    second = build(repo, tmp_path / "b")
    assert first.read_bytes() == second.read_bytes()
    report = verify(first, repo)
    assert report["source_state"] == "clean"
    assert report["source_submodule_count"] == "2"
    assert report["source_matches_checkout"] == "true"
    with tarfile.open(first) as tar:
        names = tar.getnames()
        assert names[:2] == [
            "ignite-1.2.3-source/SOURCE-PROVENANCE.txt",
            "ignite-1.2.3-source/SOURCE-MANIFEST.sha256",
        ]
        assert "ignite-1.2.3-source/vendor/lib/thirdparty/inner/COPYING" in names
        assert tar.getmember("ignite-1.2.3-source/build.sh").mode == 0o755
        assert tar.getmember("ignite-1.2.3-source/LICENSE").mode == 0o644


def test_require_clean_refuses_a_modified_tree_and_worktree_mode_records_it(repo, tmp_path):
    (repo / "vendor/lib/thirdparty/inner/COPYING").write_text("changed\n")
    with pytest.raises(cs.SourceError, match="differs from its commit"):
        build(repo, tmp_path / "a")
    archive = build(repo, tmp_path / "b", require_clean=False)
    assert verify(archive, require_clean=False)["source_state"] == "worktree"
    with pytest.raises(cs.SourceError, match="modified working tree"):
        verify(archive)


def test_an_uninitialized_or_moved_submodule_is_refused(repo, tmp_path):
    git(repo / "vendor/lib", "checkout", "-q", "--detach", "HEAD~1")
    with pytest.raises(cs.SourceError, match="not its recorded"):
        build(repo, tmp_path / "a", require_clean=False)


def _rewrite(archive: Path, mutate) -> None:
    with tarfile.open(archive) as tar:
        entries = [(m, tar.extractfile(m).read() if m.isreg() else None) for m in tar]
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as out:
        for member, data in mutate(entries):
            out.addfile(member, io.BytesIO(data) if data is not None else None)
    archive.write_bytes(gzip.compress(raw.getvalue(), mtime=0))
    archive.with_name(archive.name + ".sha256").unlink()


def test_tampered_missing_or_foreign_content_is_refused(repo, tmp_path):
    archive = build(repo, tmp_path / "a")

    def tamper(entries):
        for member, data in entries:
            if member.name.endswith("/LICENSE"):
                data = b"not agpl\n"
                member.size = len(data)
            yield member, data

    _rewrite(archive, tamper)
    with pytest.raises(cs.SourceError, match="do not match SOURCE-MANIFEST"):
        verify(archive)

    archive = build(repo, tmp_path / "b")
    _rewrite(archive, lambda entries: ((m, d) for m, d in entries if "thirdparty" not in m.name))
    with pytest.raises(cs.SourceError):
        verify(archive)

    archive = build(repo, tmp_path / "c")
    archive.with_name(archive.name + ".sha256").write_text("0" * 64 + "  x\n")
    with pytest.raises(cs.SourceError, match="sidecar"):
        verify(archive)

    archive = build(repo, tmp_path / "d")
    with pytest.raises(cs.SourceError, match="not version 9.9.9"):
        verify(archive, version="9.9.9")


def test_a_checkout_at_another_commit_does_not_match(repo, tmp_path):
    archive = build(repo, tmp_path / "a")
    (repo / "extra.txt").write_text("new\n")
    git(repo, "add", "extra.txt")
    git(repo, "commit", "-q", "-m", "later")
    with pytest.raises(cs.SourceError, match="commit differs"):
        verify(archive, repo)


# --- FT.5B.3a: the production build's MuPDF check works from an extracted archive -------------

_ROOT = Path(__file__).resolve().parents[2]
_ENV_SH = _ROOT / "tools" / "ci" / "mupdf_build_env.sh"


def _env_value(name: str) -> str:
    for line in _ENV_SH.read_text().splitlines():
        if line.startswith(f"{name}="):
            return line.split("=", 1)[1]
    raise AssertionError(name)


def _extracted_archive(tmp_path: Path, *, revision: str | None = None) -> Path:
    mupdf = _env_value("MUPDF_DIR")
    version = _env_value("MUPDF_VERSION")
    members = [
        cs.Member("tools/ci/mupdf_build_env.sh", "file", 0o644, _ENV_SH.read_bytes()),
        cs.Member(f"{mupdf}/include/mupdf/fitz/version.h", "file", 0o644,
                  f'#define FZ_VERSION "{version}"\n'.encode()),
        cs.Member(f"{mupdf}/Makefile", "file", 0o644, b"all:\n"),
        cs.Member(f"{mupdf}/scripts/run.sh", "file", 0o755, b"#!/bin/sh\n"),
        cs.Member(f"{mupdf}/thirdparty/lib/a b.c", "file", 0o644, b"int a;\n"),
        cs.Member(f"{mupdf}/thirdparty/link", "symlink", 0o777, b"lib/a b.c"),
    ]
    out = tmp_path / "dist"
    info = {"git_head": "1" * 40, "commit_time": "0", "source_state": "clean"}
    archive = cs.write_archive(
        out, "1.2.3", members, info,
        [(mupdf, revision or _env_value("MUPDF_NATIVE_REVISION")), (f"{mupdf}/thirdparty/lib", "2" * 40)],
    )
    dest = tmp_path / "extract"
    dest.mkdir()
    with tarfile.open(archive) as tar:
        tar.extractall(dest, filter="tar")
    return dest / "ignite-1.2.3-source"


def _check(root: Path) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["bash", "-c", '. tools/ci/mupdf_build_env.sh && mupdf_verify_sources "$PWD"'],
        cwd=root, capture_output=True, text=True,
    )


def _mutate(root: Path, name: str) -> None:
    mupdf = root / _env_value("MUPDF_DIR")
    if name == "tampered":
        (mupdf / "Makefile").write_bytes(b"all: evil\n")
    elif name == "extra":
        (mupdf / "extra.c").write_bytes(b"")
    elif name == "missing":
        (mupdf / "thirdparty/lib/a b.c").unlink()
    elif name == "mode":
        (mupdf / "scripts/run.sh").chmod(0o644)
    elif name == "relinked":
        (mupdf / "thirdparty/link").unlink()
        (mupdf / "thirdparty/link").symlink_to("../Makefile")
    elif name == "manifest":
        manifest = root / "SOURCE-MANIFEST.sha256"
        manifest.write_bytes(manifest.read_bytes() + b"\n")


def test_archive_mode_notices_revision_without_git(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.syspath_prepend(str(_ROOT / "deployment" / "kindle"))
    import release_notices as rn

    root = _extracted_archive(tmp_path / "notices")
    assert not (root / ".git").exists()
    assert rn.mupdf_revision(root) == _env_value("MUPDF_NATIVE_REVISION")
    _mutate(root, "tampered")
    with pytest.raises(rn.NoticesError, match="source validation failed"):
        rn.mupdf_revision(root)


def test_archive_mode_source_check(tmp_path: Path) -> None:
    ok = _check(_extracted_archive(tmp_path / "intact"))
    assert ok.returncode == 0, ok.stderr
    assert "mupdf_source=corresponding-source-archive" in ok.stdout


@pytest.mark.parametrize("name", ["tampered", "extra", "missing", "mode", "relinked", "manifest"])
def test_archive_mode_refuses_modified_mupdf(tmp_path: Path, name: str) -> None:
    root = _extracted_archive(tmp_path)
    _mutate(root, name)
    assert _check(root).returncode != 0


def test_archive_mode_refuses_another_mupdf_revision(tmp_path: Path) -> None:
    root = _extracted_archive(tmp_path, revision="3" * 40)
    refused = _check(root)
    assert refused.returncode != 0
    assert "does not record MuPDF revision" in refused.stderr
