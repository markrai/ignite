"""Tests for the shared Kindle packager (no Docker, no physical Kindle)."""

from __future__ import annotations

import hashlib
import sys
from pathlib import Path

import pytest

_HERE = Path(__file__).resolve().parent
_REPO = _HERE.parents[1]
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

import package_release  # noqa: E402
from package_release import (  # noqa: E402
    PackageError,
    enforce_dropbear_pin,
    main,
    package,
    sha256_file,
)
from test_validate_stage import _write_arm32le_elf, make_payload, write_fixture_notices  # noqa: E402
from validate_stage import installer_sfx_name, validate_sfx  # noqa: E402


def _pinned(path: Path, elf: Path) -> Path:
    digest = hashlib.sha256(elf.read_bytes()).hexdigest()
    path.write_text(
        f"elf_sha256={digest}\nelf_bytes={elf.stat().st_size}\n",
        encoding="utf-8",
    )
    return path


def _dropbear_dir(tmp: Path, size: int = 2048) -> Path:
    d = tmp / "dropbear"
    d.mkdir()
    elf = d / "dropbearmulti"
    _write_arm32le_elf(elf, size=size)
    digest = hashlib.sha256(elf.read_bytes()).hexdigest()
    (d / "elf.sha256").write_text(digest + "\n", encoding="utf-8")
    (d / "provenance.txt").write_text(
        "name=dropbearmulti\nrole=test-stub\nupstream_version=2024.85\n",
        encoding="utf-8",
    )
    return d


def test_enforce_dropbear_pin_ok(tmp_path: Path) -> None:
    d = _dropbear_dir(tmp_path)
    pin = _pinned(tmp_path / "PINNED.txt", d / "dropbearmulti")
    sha, n = enforce_dropbear_pin(d / "dropbearmulti", pin)
    assert sha == sha256_file(d / "dropbearmulti")
    assert n == (d / "dropbearmulti").stat().st_size


def test_enforce_dropbear_pin_mismatch(tmp_path: Path) -> None:
    d = _dropbear_dir(tmp_path)
    pin = tmp_path / "PINNED.txt"
    pin.write_text(
        "elf_sha256=" + ("ab" * 32) + "\nelf_bytes=145544\n",
        encoding="utf-8",
    )
    with pytest.raises(PackageError, match="Do not update PINNED.txt"):
        enforce_dropbear_pin(d / "dropbearmulti", pin)


def test_package_emits_customer_sfx(tmp_path: Path) -> None:
    version = "0.9.8"
    bins = tmp_path / "bins"
    bins.mkdir()
    _write_arm32le_elf(bins / "scribe-app", size=4096)
    _write_arm32le_elf(bins / "scribe-lifecycle", size=4096)
    drop = _dropbear_dir(tmp_path)
    pin = _pinned(tmp_path / "PINNED.txt", drop / "dropbearmulti")
    out = tmp_path / "out"
    result = package(
        repo=_REPO,
        version=version,
        release_bin_dir=bins,
        dropbear_dir=drop,
        out_root=out,
        pinned=pin,
        notices_file=write_fixture_notices(tmp_path / "NOTICES.txt"),
        support_zip=True,
    )
    sfx = Path(str(result["sfx"]))
    assert sfx.name == installer_sfx_name(version)
    assert not validate_sfx(sfx, version)
    sha_file = Path(str(result["sfx_checksum"]))
    listed = sha_file.read_text(encoding="utf-8").split()[0]
    assert listed == result["sfx_sha256"] == sha256_file(sfx)
    payload = out / "staging" / f"Ignite-Kindle-{version}"
    names = {p.name for p in payload.rglob("*") if p.is_file()}
    assert "kindle-supervisor-harness" not in names
    assert "dropbearmulti" in names
    assert Path(str(result["support_zip"])).is_file()
    # Slice 3l: packaging measurement from the same build (not a Release asset).
    measurement = Path(str(result["packaging_measurement"]))
    assert measurement.is_file()
    assert measurement.name == "ignite-kindle-ci-packaging-measurement.v1"
    assert result["packaging_measurement_sha256"] == sha256_file(measurement)
    assert (out / "packaging-measurements" / "ignite-kindle-component-profile-package.v1").is_file()


def test_package_pin_mismatch_refuses(tmp_path: Path) -> None:
    bins = tmp_path / "bins"
    bins.mkdir()
    _write_arm32le_elf(bins / "scribe-app", size=4096)
    _write_arm32le_elf(bins / "scribe-lifecycle", size=4096)
    drop = _dropbear_dir(tmp_path)
    pin = tmp_path / "PINNED.txt"
    pin.write_text("elf_sha256=" + ("cd" * 32) + "\nelf_bytes=12\n", encoding="utf-8")
    with pytest.raises(PackageError, match="PINNED.txt"):
        package(
            repo=_REPO,
            version="0.9.8",
            release_bin_dir=bins,
            dropbear_dir=drop,
            out_root=tmp_path / "out",
            pinned=pin,
            notices_file=write_fixture_notices(tmp_path / "NOTICES.txt"),
            support_zip=False,
        )


def test_package_missing_provenance_refuses(tmp_path: Path) -> None:
    bins = tmp_path / "bins"
    bins.mkdir()
    _write_arm32le_elf(bins / "scribe-app", size=4096)
    _write_arm32le_elf(bins / "scribe-lifecycle", size=4096)
    drop = _dropbear_dir(tmp_path)
    (drop / "provenance.txt").unlink()
    pin = _pinned(tmp_path / "PINNED.txt", drop / "dropbearmulti")
    with pytest.raises(PackageError, match="provenance"):
        package(
            repo=_REPO,
            version="0.9.8",
            release_bin_dir=bins,
            dropbear_dir=drop,
            out_root=tmp_path / "out",
            pinned=pin,
            notices_file=write_fixture_notices(tmp_path / "NOTICES.txt"),
            support_zip=False,
        )


def test_make_payload_fixture_still_used_by_validator(tmp_path: Path) -> None:
    # Shared inventory stays compatible with existing validate_stage fixtures.
    pkg = make_payload(tmp_path)
    assert (pkg / "bin" / "scribe-app").is_file()


# --- FT.5B.3a: package output safety -------------------------------------------------
# A packaging run must never modify an existing package directory: refused and failed
# runs leave every earlier artifact byte-identical and leave no partial output behind.


def _snapshot(root: Path) -> dict[str, tuple[str, str]]:
    """Map every entry under root to (kind, content digest or link target)."""
    snap: dict[str, tuple[str, str]] = {}
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root).as_posix()
        if path.is_symlink():
            snap[rel] = ("link", str(path.readlink()))
        elif path.is_dir():
            snap[rel] = ("dir", "")
        else:
            snap[rel] = ("file", hashlib.sha256(path.read_bytes()).hexdigest())
    return snap


def _previous_release(root: Path) -> Path:
    """An earlier release output tree like the 0.9.25 one the FT.5B.3 run disturbed."""
    root.mkdir(parents=True)
    (root / "Install Ignite v0.9.25.sh").write_bytes(b"#!/bin/sh\nprevious installer\n")
    (root / "Install Ignite v0.9.25.sha256").write_text("ab  Install Ignite v0.9.25.sh\n")
    payload = root / "staging" / "Ignite-Kindle-0.9.25" / "ignite"
    payload.mkdir(parents=True)
    (payload / "VERSION").write_text("0.9.25\n")
    profiles = root / "component-profiles"
    profiles.mkdir()
    (profiles / "ignite-kindle-component-profile-package.v1").write_bytes(b"old profile\n")
    (profiles / "sfx-payload-equivalence.v1").write_bytes(b"old equivalence\n")
    meas = root / "packaging-measurements"
    meas.mkdir()
    (meas / "ignite-kindle-ci-packaging-measurement.v1").write_bytes(b"old measurement\n")
    return root


def _inputs(tmp: Path) -> dict[str, object]:
    bins = tmp / "bins"
    bins.mkdir()
    _write_arm32le_elf(bins / "scribe-app", size=4096)
    _write_arm32le_elf(bins / "scribe-lifecycle", size=4096)
    drop = _dropbear_dir(tmp)
    return {
        "repo": _REPO,
        "version": "0.9.8",
        "release_bin_dir": bins,
        "dropbear_dir": drop,
        "pinned": _pinned(tmp / "PINNED.txt", drop / "dropbearmulti"),
        "notices_file": write_fixture_notices(tmp / "NOTICES.txt"),
        "support_zip": True,
    }


def _no_partials(parent: Path) -> None:
    leftovers = [p.name for p in parent.iterdir() if ".partial-" in p.name]
    assert leftovers == [], leftovers


def test_package_refuses_existing_package_directory_unchanged(tmp_path: Path) -> None:
    old = _previous_release(tmp_path / "package" / "kindle")
    before = _snapshot(old)
    with pytest.raises(PackageError, match="refusing to reuse non-empty output directory"):
        package(out_root=old, **_inputs(tmp_path))
    assert _snapshot(old) == before
    assert sorted(p.name for p in old.parent.iterdir()) == ["kindle"]


@pytest.mark.parametrize("stage", ["sfx", "equivalence", "measurement", "support_zip"])
def test_failed_packaging_leaves_no_output_and_preserves_neighbours(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, stage: str
) -> None:
    parent = tmp_path / "package"
    old = _previous_release(parent / "kindle")
    before = _snapshot(old)
    if stage == "sfx":
        monkeypatch.setattr(package_release, "validate_sfx", lambda *_a: ["injected"])
    elif stage == "equivalence":
        monkeypatch.setattr(
            package_release, "verify_equivalence", lambda **_k: (False, b"injected\n")
        )
    elif stage == "measurement":
        import ci_packaging_measurement

        def boom(**_k: object) -> None:
            raise ci_packaging_measurement.MeasurementError("injected")

        monkeypatch.setattr(ci_packaging_measurement, "write_packaging_measurements", boom)
    else:
        def boom_zip(*_a: object) -> None:
            raise PackageError("injected support ZIP failure")

        monkeypatch.setattr(package_release, "write_support_zip", boom_zip)
    new = parent / "kindle-new"
    with pytest.raises(PackageError, match="injected"):
        package(out_root=new, **_inputs(tmp_path))
    assert not new.exists()
    _no_partials(parent)
    assert _snapshot(old) == before


def test_failed_packaging_into_empty_directory_leaves_it_empty(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out = tmp_path / "out"
    out.mkdir()
    monkeypatch.setattr(package_release, "validate_sfx", lambda *_a: ["injected"])
    with pytest.raises(PackageError, match="injected"):
        package(out_root=out, **_inputs(tmp_path))
    assert out.is_dir() and list(out.iterdir()) == []
    _no_partials(tmp_path)


def test_package_refuses_symlink_and_file_destinations(tmp_path: Path) -> None:
    inputs = _inputs(tmp_path)
    old = _previous_release(tmp_path / "old")
    before = _snapshot(old)
    link = tmp_path / "link"
    link.symlink_to(old, target_is_directory=True)
    with pytest.raises(PackageError, match="symbolic link"):
        package(out_root=link, **inputs)
    afile = tmp_path / "afile"
    afile.write_bytes(b"keep")
    with pytest.raises(PackageError, match="not a directory"):
        package(out_root=afile, **inputs)
    assert afile.read_bytes() == b"keep"
    assert _snapshot(old) == before
    _no_partials(tmp_path)


def test_package_promotes_complete_output_independent_of_location(tmp_path: Path) -> None:
    inputs = _inputs(tmp_path)
    empty = tmp_path / "a"
    empty.mkdir()
    first = package(out_root=empty, **inputs)
    second = package(out_root=tmp_path / "nested" / "b", **inputs)
    assert first["sfx_sha256"] == second["sfx_sha256"]
    assert first["component_profile_package_sha256"] == second["component_profile_package_sha256"]
    for result, root in ((first, empty), (second, tmp_path / "nested" / "b")):
        for key in ("sfx", "sfx_checksum", "support_zip", "packaging_measurement"):
            assert Path(str(result[key])).is_file()
            assert Path(str(result[key])).is_relative_to(root)
        assert (root / "staging" / "Ignite-Kindle-0.9.8").is_dir()
    _no_partials(tmp_path)
    _no_partials(tmp_path / "nested")
    # A rerun into the now-populated directory is refused and changes nothing.
    before = _snapshot(empty)
    with pytest.raises(PackageError, match="refusing to reuse"):
        package(out_root=empty, **inputs)
    assert _snapshot(empty) == before


def test_cli_preflight_refuses_reuse_before_anything_else(tmp_path: Path) -> None:
    old = _previous_release(tmp_path / "kindle")
    before = _snapshot(old)
    assert main(["--repo-root", str(_REPO), "--check-out-root-only", "--out-root", str(old)]) == 1
    # A full run with missing inputs is refused on the destination first, too.
    assert main(["--repo-root", str(_REPO), "--out-root", str(old),
                 "--release-bin-dir", str(tmp_path / "missing")]) == 1
    assert _snapshot(old) == before
    fresh = tmp_path / "fresh"
    assert main(["--repo-root", str(_REPO), "--check-out-root-only", "--out-root", str(fresh)]) == 0
    assert not fresh.exists()
