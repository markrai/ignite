"""Tests for release_notices.py (NOTICES.txt for the Kindle payload)."""

from __future__ import annotations

from pathlib import Path

import pytest

import release_notices as rn

REPO = Path(__file__).resolve().parents[2]
HAVE_MUPDF = (REPO / rn.MUPDF_DIR / "COPYING").is_file()


def _metadata(tmp: Path, crates: dict[str, dict[str, str]], proc_macro: set[str] = frozenset()):
    """Minimal cargo metadata: scribe-app and scribe-lifecycle depend on every crate."""
    packages = []
    for name in ("scribe-app", "scribe-lifecycle"):
        packages.append(
            {"id": name, "name": name, "version": "0.0.0", "manifest_path": str(tmp / name / "Cargo.toml"),
             "targets": [{"kind": ["bin"]}], "license": "AGPL-3.0-only", "source": None}
        )
    for name, files in crates.items():
        directory = tmp / "registry" / name
        directory.mkdir(parents=True)
        for file_name, body in files.items():
            (directory / file_name).write_text(body)
        packages.append(
            {"id": name, "name": name, "version": "1.0.0", "manifest_path": str(directory / "Cargo.toml"),
             "targets": [{"kind": ["proc-macro" if name in proc_macro else "lib"]}],
             "license": "MIT", "source": "registry+https://github.com/rust-lang/crates.io-index"}
        )
    deps = [{"pkg": name, "dep_kinds": [{"kind": None}]} for name in crates]
    nodes = [{"id": "scribe-app", "deps": deps}, {"id": "scribe-lifecycle", "deps": []}]
    nodes += [{"id": name, "deps": []} for name in crates]
    return {"packages": packages, "resolve": {"nodes": nodes},
            "workspace_members": ["scribe-app", "scribe-lifecycle"]}


def test_linked_crates_collects_license_files_and_skips_proc_macros(tmp_path: Path):
    meta = _metadata(
        tmp_path,
        {"alpha": {"LICENSE-MIT": "MIT alpha\r\n", "LICENSE-APACHE": "Apache\n", "src.rs": ""},
         "derive": {"LICENSE": "x\n"}},
        proc_macro={"derive"},
    )
    crates = rn.linked_crates(REPO, meta)
    assert [c.name for c in crates] == ["alpha"]
    assert [name for name, _ in crates[0].files] == ["LICENSE-APACHE", "LICENSE-MIT"]
    assert dict(crates[0].files)["LICENSE-MIT"] == b"MIT alpha\n"  # CRLF normalized


def test_a_linked_crate_without_a_license_file_fails_closed(tmp_path: Path):
    meta = _metadata(tmp_path, {"mystery": {"README.md": "no license here\n"}})
    with pytest.raises(rn.NoticesError, match="mystery 1.0.0 ships no license file"):
        rn.linked_crates(REPO, meta)


@pytest.mark.skipif(not HAVE_MUPDF, reason="MuPDF submodule not checked out")
def test_render_dedupes_identical_texts_and_binds_cargo_lock_and_mupdf(tmp_path: Path):
    meta = _metadata(
        tmp_path, {"a": {"LICENSE-APACHE": "Same text\n"}, "b": {"LICENSE-APACHE": "Same text\n"}}
    )
    crates = rn.linked_crates(REPO, meta)
    data = rn.render(REPO, crates, b"dropbear license\n", (REPO / "Cargo.lock").read_bytes())
    assert data.count(b"Same text\n") == 1
    assert b"b 1.0.0 LICENSE-APACHE: identical to text" in data
    fields = rn.check_current(REPO, data)
    assert fields["crate_count"] == "2"
    stale = data.replace(fields["cargo_lock_sha256"].encode(), b"0" * 64, 1)
    with pytest.raises(rn.NoticesError, match="different Cargo.lock"):
        rn.check_current(REPO, stale)
    with pytest.raises(rn.NoticesError, match="header"):
        rn.header_fields(b"something else\n")
