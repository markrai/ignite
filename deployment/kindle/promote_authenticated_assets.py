#!/usr/bin/env python3
"""Assemble the promotion job's authenticated Kindle assets from the CI run itself (FT.5B.3a).

The publication evidence and the publication binding are deterministic functions of
the CI candidate: the customer Scriptlet, its CI packaging measurement and package
profile, and the release tag (``offline_release_ceremony.prepare_ceremony``). The
operator's offline ceremony signs exactly those bytes. Promotion therefore never needs
files from the operator: it rebuilds evidence and binding from the CI run being promoted
and attaches the operator's binding signature, which arrives as a 128-hex workflow input
exactly like the existing release-v1 signature.

Two sources, one result:

  --binding-signature-hex H   release-promote.yml path. Evidence and binding are rebuilt
                              here; the signature is wrapped in the canonical envelope.
  --operator-dir DIR          local Option A path (IGNITE_PROMOTE_AUTHENTICATED_ASSETS_DIR).
                              The supplied evidence and binding must be byte-identical
                              to the rebuilt ones, so a stale or foreign bundle refuses.

Either way the measurement must name the promoted commit and CI run, and nothing here
decides authenticity: ``authenticated_publication_preflight.py promote-gate`` verifies
both signatures against the repository production pin afterwards. A missing, malformed,
content-mismatched or tampered signature refuses there or here. The signatures bind
Kindle content, not the measurement's commit or workflow run ID. Identical content
can have identical signatures across runs; CI identity is checked separately against
the selected run by promotion. No private key is read.
"""

from __future__ import annotations

import argparse
import hashlib
import re
import sys
from pathlib import Path

_HERE = Path(__file__).resolve().parent
_SFX = _HERE / "sfx"
_RELEASE_TOOLS = _HERE.parents[1] / "tools" / "release"
for extra in (_HERE, _SFX, _RELEASE_TOOLS):
    if str(extra) not in sys.path:
        sys.path.insert(0, str(extra))

from authenticated_release_assets import release_asset_basenames  # noqa: E402
from ci_packaging_measurement import (  # noqa: E402
    MeasurementError,
    parse_ci_packaging_measurement,
)
from offline_release_ceremony import (  # noqa: E402
    CeremonyError,
    discover_ci_artifacts,
    prepare_ceremony,
)
from production_trust_boundary import (  # noqa: E402
    MAX_BINDING_BYTES,
    MAX_EVIDENCE_BYTES,
    MAX_SIGNATURE_BYTES,
    ProductionTrustError,
    binding_signature_envelope,
    parse_binding_signature,
)

_SIG_HEX_RE = re.compile(r"^[0-9a-f]{128}$")
_COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
_RUN_RE = re.compile(r"^[1-9][0-9]*$")


class AssembleError(RuntimeError):
    pass


def _read_operator_file(directory: Path, name: str, *, max_bytes: int) -> bytes:
    path = directory / name
    if path.is_symlink():
        raise AssembleError(f"symlink refused for offline authenticated asset: {name}")
    if not path.is_file():
        raise AssembleError(f"missing offline authenticated asset: {name}")
    data = path.read_bytes()
    if len(data) > max_bytes:
        raise AssembleError(f"offline authenticated asset too large: {name}")
    return data


def assemble(
    *,
    tag: str,
    ci_artifacts: Path,
    commit: str,
    run_id: str,
    out_dir: Path,
    binding_signature_hex: str | None = None,
    operator_dir: Path | None = None,
) -> dict[str, str]:
    if (binding_signature_hex is None) == (operator_dir is None):
        raise AssembleError(
            "exactly one of a binding signature or an operator directory is required"
        )
    if not _COMMIT_RE.fullmatch(commit):
        raise AssembleError("commit must be a 40-character lowercase SHA-1")
    if not _RUN_RE.fullmatch(run_id):
        raise AssembleError("run id must be a positive integer")
    if out_dir.exists() or out_dir.is_symlink():
        raise AssembleError(f"output directory already exists: {out_dir}")

    try:
        discovered = discover_ci_artifacts(ci_artifacts, tag=tag)
        measurement = parse_ci_packaging_measurement(discovered.measurement.read_bytes())
    except (CeremonyError, MeasurementError) as exc:
        raise AssembleError(str(exc)) from exc
    # The CI build always records both; their absence means this is not that build.
    if measurement.get("source_revision") != commit:
        raise AssembleError(
            "CI packaging measurement does not name the promoted commit "
            f"(source_revision={measurement.get('source_revision') or 'none'})"
        )
    if measurement.get("workflow_run_id") != run_id:
        raise AssembleError(
            "CI packaging measurement does not name the promoted CI run "
            f"(workflow_run_id={measurement.get('workflow_run_id') or 'none'})"
        )
    try:
        prepared = prepare_ceremony(
            tag=tag, ci_artifacts=ci_artifacts, expected_source_revision=commit
        )
    except CeremonyError as exc:
        raise AssembleError(str(exc)) from exc

    names = release_asset_basenames(prepared.inputs.version)
    evidence_name = names["publication_evidence"]
    binding_name = names["publication_binding"]
    signature_name = names["binding_signature"]

    if binding_signature_hex is not None:
        if not _SIG_HEX_RE.fullmatch(binding_signature_hex):
            raise AssembleError("binding signature missing or malformed (128 lowercase hex)")
        try:
            envelope = binding_signature_envelope(bytes.fromhex(binding_signature_hex))
        except ProductionTrustError as exc:
            raise AssembleError(str(exc)) from exc
        source = "binding-signature"
    else:
        assert operator_dir is not None
        if operator_dir.is_symlink() or not operator_dir.is_dir():
            raise AssembleError(f"authenticated assets directory missing: {operator_dir}")
        evidence = _read_operator_file(
            operator_dir, evidence_name, max_bytes=MAX_EVIDENCE_BYTES
        )
        binding = _read_operator_file(operator_dir, binding_name, max_bytes=MAX_BINDING_BYTES)
        envelope = _read_operator_file(
            operator_dir, signature_name, max_bytes=MAX_SIGNATURE_BYTES
        )
        if evidence != prepared.evidence:
            raise AssembleError(
                "offline publication evidence does not match this CI candidate "
                "(stale or foreign signing evidence)"
            )
        if binding != prepared.publication_binding:
            raise AssembleError(
                "offline publication binding does not match this CI candidate "
                "(stale or foreign signing evidence)"
            )
        try:
            parse_binding_signature(envelope)
        except ProductionTrustError as exc:
            raise AssembleError(str(exc)) from exc
        source = "operator-directory"

    out_dir.mkdir(parents=True)
    (out_dir / evidence_name).write_bytes(prepared.evidence)
    (out_dir / binding_name).write_bytes(prepared.publication_binding)
    (out_dir / signature_name).write_bytes(envelope)
    return {
        "assembled_from": source,
        "version": prepared.inputs.version,
        "scriptlet_sha256": prepared.scriptlet_sha256,
        "measurement_sha256": prepared.measurement_sha256,
        "publication_evidence_sha256": hashlib.sha256(prepared.evidence).hexdigest(),
        "publication_binding_sha256": hashlib.sha256(
            prepared.publication_binding
        ).hexdigest(),
        "source_revision": commit,
        "workflow_run_id": run_id,
        "signatures_verified_here": "false",
    }


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    p.add_argument("--tag", required=True)
    p.add_argument("--ci-artifacts", type=Path, required=True)
    p.add_argument("--commit", required=True)
    p.add_argument("--run-id", required=True)
    p.add_argument("--out-dir", type=Path, required=True)
    source = p.add_mutually_exclusive_group(required=True)
    source.add_argument("--binding-signature-hex")
    source.add_argument("--operator-dir", type=Path)
    args = p.parse_args(argv)
    try:
        result = assemble(
            tag=args.tag,
            ci_artifacts=args.ci_artifacts,
            commit=args.commit,
            run_id=args.run_id,
            out_dir=args.out_dir,
            binding_signature_hex=args.binding_signature_hex,
            operator_dir=args.operator_dir,
        )
    except AssembleError as exc:
        print(f"promote_authenticated_assets.py: {exc}", file=sys.stderr)
        return 1
    for key, value in result.items():
        print(f"{key}={value}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
