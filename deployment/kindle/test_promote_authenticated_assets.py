"""FT.5B.3a: promotion rebuilds evidence + binding from the CI run and attaches signatures."""

from __future__ import annotations

import shutil
import sys
from pathlib import Path

import pytest

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

from authenticated_publication_evidence import generate_test_trust_root  # noqa: E402
from authenticated_release_assets import release_asset_basenames  # noqa: E402
from offline_release_ceremony import prepare_ceremony  # noqa: E402
from production_trust_boundary import (  # noqa: E402
    authenticate_publication_chain_with_key,
    parse_binding_signature,
    sign_publication_binding,
    sign_release_manifest,
)
from promote_authenticated_assets import AssembleError, assemble, main  # noqa: E402
from test_offline_release_ceremony import SOURCE_REV, TAG, VERSION, _ci_artifacts  # noqa: E402

RUN_ID = "99"  # _ci_artifacts records workflow_run_id=99
NAMES = release_asset_basenames(VERSION)


@pytest.fixture
def candidate(tmp_path: Path):
    artifacts = _ci_artifacts(tmp_path / "ci")
    prepared = prepare_ceremony(tag=TAG, ci_artifacts=artifacts, expected_source_revision=SOURCE_REV)
    root = generate_test_trust_root(tmp_path / "keys", label="ft5b3a-assemble")
    binding_sig = sign_publication_binding(
        prepared.publication_binding,
        private_key_path=root.private_key_path,
        public_key=root.public_key,
    )
    return artifacts, prepared, root, parse_binding_signature(binding_sig).hex()


def _assemble(artifacts: Path, out: Path, **kw):
    args = {"tag": TAG, "ci_artifacts": artifacts, "commit": SOURCE_REV, "run_id": RUN_ID, "out_dir": out}
    args.update(kw)
    return assemble(**args)


def test_signature_input_rebuilds_the_signed_bytes(tmp_path: Path, candidate) -> None:
    artifacts, prepared, root, sig_hex = candidate
    out = tmp_path / "assembled"
    result = _assemble(artifacts, out, binding_signature_hex=sig_hex)
    assert result["assembled_from"] == "binding-signature"
    assert sorted(p.name for p in out.iterdir()) == sorted(
        [NAMES["publication_evidence"], NAMES["publication_binding"], NAMES["binding_signature"]]
    )
    assert (out / NAMES["publication_evidence"]).read_bytes() == prepared.evidence
    assert (out / NAMES["publication_binding"]).read_bytes() == prepared.publication_binding
    # The rebuilt chain authenticates under the signing key (the gate does this under the pin).
    release_sig = sign_release_manifest(
        prepared.release_manifest, private_key_path=root.private_key_path, public_key=root.public_key
    )
    auth = authenticate_publication_chain_with_key(
        release_manifest=prepared.release_manifest,
        release_signature=release_sig,
        binding_manifest=(out / NAMES["publication_binding"]).read_bytes(),
        binding_signature=(out / NAMES["binding_signature"]).read_bytes(),
        publication_evidence=(out / NAMES["publication_evidence"]).read_bytes(),
        expected_tag=TAG,
        public_key=root.public_key,
    )
    assert auth.release.sha256 == prepared.scriptlet_sha256


def test_operator_directory_must_match_this_candidate(tmp_path: Path, candidate) -> None:
    artifacts, prepared, _root, sig_hex = candidate
    staged = tmp_path / "staged"
    _assemble(artifacts, staged, binding_signature_hex=sig_hex)
    result = _assemble(artifacts, tmp_path / "from-dir", operator_dir=staged)
    assert result["assembled_from"] == "operator-directory"
    # Stale: evidence + binding signed for a different build of the same version.
    other = _ci_artifacts(tmp_path / "other", tag=b"ANOTHER-BUILD")
    with pytest.raises(AssembleError, match="does not match this CI candidate"):
        _assemble(other, tmp_path / "stale", operator_dir=staged)
    # Missing or symlinked files refuse.
    (staged / NAMES["publication_evidence"]).unlink()
    with pytest.raises(AssembleError, match="missing offline authenticated asset"):
        _assemble(artifacts, tmp_path / "missing", operator_dir=staged)
    (staged / NAMES["publication_evidence"]).symlink_to(tmp_path / "from-dir" / NAMES["publication_evidence"])
    with pytest.raises(AssembleError, match="symlink refused"):
        _assemble(artifacts, tmp_path / "link", operator_dir=staged)


@pytest.mark.parametrize(
    ("kw", "message"),
    [
        ({"commit": "f" * 40}, "does not name the promoted commit"),
        ({"run_id": "100"}, "does not name the promoted CI run"),
        ({"binding_signature_hex": "ab" * 10}, "binding signature missing or malformed"),
        ({"binding_signature_hex": "AB" * 64}, "binding signature missing or malformed"),
    ],
)
def test_refusals(tmp_path: Path, candidate, kw, message) -> None:
    artifacts, _prepared, _root, sig_hex = candidate
    kw = {"binding_signature_hex": sig_hex, **kw}
    out = tmp_path / "out"
    with pytest.raises(AssembleError, match=message):
        _assemble(artifacts, out, **kw)
    assert not out.exists()


def test_exactly_one_source_and_fresh_output(tmp_path: Path, candidate) -> None:
    artifacts, _prepared, _root, sig_hex = candidate
    with pytest.raises(AssembleError, match="exactly one"):
        _assemble(artifacts, tmp_path / "a")
    with pytest.raises(AssembleError, match="exactly one"):
        _assemble(artifacts, tmp_path / "b", binding_signature_hex=sig_hex, operator_dir=tmp_path)
    existing = tmp_path / "existing"
    existing.mkdir()
    with pytest.raises(AssembleError, match="already exists"):
        _assemble(artifacts, existing, binding_signature_hex=sig_hex)


def test_measurement_without_provenance_refuses(tmp_path: Path, candidate) -> None:
    artifacts, _prepared, _root, sig_hex = candidate
    bare = tmp_path / "bare"
    shutil.copytree(artifacts, bare)
    meas = next(bare.glob("*measurement*"))
    meas.write_bytes(
        b"".join(
            line
            for line in meas.read_bytes().splitlines(keepends=True)
            if not line.startswith((b"source_revision=", b"workflow_run_id="))
        )
    )
    with pytest.raises(AssembleError):
        _assemble(bare, tmp_path / "out", binding_signature_hex=sig_hex)


@pytest.mark.parametrize(("field", "value"), [("source_revision", "f" * 40), ("workflow_run_id", "100")])
def test_signatures_authenticate_content_not_ci_identity(tmp_path: Path, candidate, field, value) -> None:
    artifacts, prepared, root, sig_hex = candidate
    other = tmp_path / "identical-content"
    shutil.copytree(artifacts, other)
    meas = next(other.glob("*measurement*"))
    original = meas.read_bytes()
    previous = SOURCE_REV if field == "source_revision" else RUN_ID
    meas.write_bytes(original.replace(f"{field}={previous}\n".encode(), f"{field}={value}\n".encode()))
    assert meas.read_bytes() != original
    changed = prepare_ceremony(
        tag=TAG, ci_artifacts=other,
        expected_source_revision=value if field == "source_revision" else SOURCE_REV,
    )
    assert changed.measurement_sha256 != prepared.measurement_sha256
    assert changed.scriptlet_sha256 == prepared.scriptlet_sha256
    assert changed.evidence == prepared.evidence
    assert changed.publication_binding == prepared.publication_binding
    assert changed.release_manifest == prepared.release_manifest
    with pytest.raises(AssembleError, match="does not name the promoted"):
        _assemble(other, tmp_path / "wrong-identity", binding_signature_hex=sig_hex)
    out = tmp_path / "matching-identity"
    _assemble(other, out, binding_signature_hex=sig_hex,
              **({"commit": value} if field == "source_revision" else {"run_id": value}))
    release_sig = sign_release_manifest(
        prepared.release_manifest, private_key_path=root.private_key_path, public_key=root.public_key
    )
    authenticated = authenticate_publication_chain_with_key(
        release_manifest=changed.release_manifest, release_signature=release_sig,
        binding_manifest=(out / NAMES["publication_binding"]).read_bytes(),
        binding_signature=(out / NAMES["binding_signature"]).read_bytes(),
        publication_evidence=(out / NAMES["publication_evidence"]).read_bytes(),
        expected_tag=TAG, public_key=root.public_key,
    )
    assert authenticated.release.sha256 == prepared.scriptlet_sha256


def test_cli(tmp_path: Path, candidate, capsys) -> None:
    artifacts, _prepared, _root, sig_hex = candidate
    out = tmp_path / "cli"
    rc = main(
        ["--tag", TAG, "--ci-artifacts", str(artifacts), "--commit", SOURCE_REV,
         "--run-id", RUN_ID, "--out-dir", str(out), "--binding-signature-hex", sig_hex]
    )
    assert rc == 0
    assert "signatures_verified_here=false" in capsys.readouterr().out
    assert main(
        ["--tag", TAG, "--ci-artifacts", str(artifacts), "--commit", SOURCE_REV,
         "--run-id", RUN_ID, "--out-dir", str(out), "--binding-signature-hex", sig_hex]
    ) == 1
