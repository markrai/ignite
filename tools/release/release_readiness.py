#!/usr/bin/env python3
"""Manual-installation readiness versus OTA (authenticated update) readiness for a Kindle release.

Read-only: never reads, creates or modifies a private key, never contacts GitHub or a device,
and never relaxes a verifier. Two separate verdicts:

Manual installation (a person copies ``Install Ignite vX.Y.Z.sh`` to the Kindle and runs it):
  the installer matches its .sha256 sidecar, passes validate_stage.py (payload inventory,
  production component contract, SFX shape), and its embedded payload carries the Books reader
  host options, the licence files and both executables. No signature is involved.

OTA (the Kindle accepts an update only with authenticated release metadata):
  1. the shared production public-key pin is provisioned with a valid Ed25519 key that is not a
     known test key (the same file the Kindle app embeds);
  2. no private key material is tracked in the repository;
  3. the signing and verification pipeline works on this exact installer: a disposable key signs
     it, the verifier accepts that signature under the disposable pin, and refuses a tampered
     installer and a wrong key (fixture rehearsal; never production authority);
  4. the offline signing handoff into the promotion workflow is wired (FT.5B.3a): the workflow
     takes the two offline signatures as hex inputs (``kindle_signature``,
     ``kindle_binding_signature``) and promote-release.sh rebuilds evidence and binding from the
     CI run's own measurement (``promote_authenticated_assets.py``), with no file channel;
  5. possession of the production private key: only the maintainer can show it, offline, with
     ``kindle_release_sign.py sign`` (which authenticates its output against the repository pin).
     This tool reports it as unverified and never treats that as a pass.

  release_readiness.py --installer "target/.../Install Ignite vX.Y.Z.sh" --tag vX.Y.Z
"""

from __future__ import annotations

import argparse
import hashlib
import re
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deployment" / "kindle"
for extra in (ROOT / "tools" / "release", DEPLOY, DEPLOY / "sfx"):
    sys.path.insert(0, str(extra))

import kindle_release_sign as sign  # noqa: E402
from validate_stage import validate_sfx  # noqa: E402

PIN = ROOT / "tools" / "release" / "kindle-release-public-key.hex"
PROMOTE_WORKFLOW = ROOT / ".github" / "workflows" / "release-promote.yml"


def _sfx_payload(installer: Path) -> tarfile.TarFile:
    import io

    from build_sfx import split_sfx

    _prefix, archive, _fields = split_sfx(installer.read_bytes())
    return tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz")


def manual_install(installer: Path, version: str) -> tuple[list[str], list[str]]:
    passed: list[str] = []
    blockers: list[str] = []
    sidecar = installer.with_name(f"Install Ignite v{version}.sha256")
    digest = hashlib.sha256(installer.read_bytes()).hexdigest()
    if sidecar.is_file() and sidecar.read_text(encoding="utf-8").split()[0] == digest:
        passed.append(f"installer matches its .sha256 sidecar ({digest})")
    else:
        blockers.append("installer .sha256 sidecar missing or mismatched")
    errors = validate_sfx(installer, version)
    if errors:
        blockers.extend(f"validate_stage: {error}" for error in errors)
    else:
        passed.append("validate_stage.py: payload inventory, component contract and SFX shape")
    try:
        with _sfx_payload(installer) as tar:
            names = {member.name.split("/", 1)[-1]: member for member in tar.getmembers()}
            host = tar.extractfile(names["host/scribe-lifecycle-host.sh"]).read().decode()  # type: ignore[union-attr]
            notices = tar.extractfile(names["assets/licenses/ignite/NOTICES.txt"]).read()  # type: ignore[union-attr]
            for needed in ("bin/scribe-app", "bin/scribe-lifecycle", "assets/licenses/ignite/LICENSE"):
                if needed not in names:
                    blockers.append(f"payload lacks {needed}")
        active = "\n".join(line for line in host.splitlines() if not line.lstrip().startswith("#"))
        if "--experimental-display-monitor" in active and "--reader-display-library" in active:
            passed.append("payload host script enables Books (display relay + reader library)")
        else:
            blockers.append("payload host script does not enable Books")
        if notices.startswith(b"IGNITE_KINDLE_NOTICES_V1\n") and b"\n-- MuPDF " in notices:
            passed.append("payload carries LICENSE and NOTICES.txt with MuPDF and crate licences")
        else:
            blockers.append("payload NOTICES.txt is not a generated release notices file")
    except (KeyError, ValueError, tarfile.TarError) as exc:
        blockers.append(f"payload inspection failed: {exc}")
    return passed, blockers


def _openssl_keypair(directory: Path, label: str) -> tuple[Path, Path]:
    private = directory / f"{label}.pem"
    der = directory / f"{label}.der"
    pin = directory / f"{label}.hex"
    subprocess.run(
        ["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(private)],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        ["openssl", "pkey", "-in", str(private), "-pubout", "-outform", "DER", "-out", str(der)],
        check=True,
        capture_output=True,
    )
    pin.write_text(der.read_bytes()[-32:].hex() + "\n", encoding="ascii")
    return private, pin


def _run_sign_tool(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(ROOT / "tools" / "release" / "kindle_release_sign.py"), *args],
        capture_output=True,
        text=True,
    )


def ota(installer: Path | None, tag: str | None) -> tuple[list[str], list[str], list[str]]:
    passed: list[str] = []
    blockers: list[str] = []
    unverified: list[str] = []

    raw = PIN.read_bytes()
    if raw == b"UNPROVISIONED\n":
        blockers.append("production public-key pin is UNPROVISIONED")
    else:
        try:
            key = sign.load_public_key(PIN, official=True)
            if key in sign.KNOWN_TEST_PUBLIC_KEYS:
                blockers.append("production pin is a known test key")
            else:
                passed.append(
                    f"production public-key pin provisioned (valid Ed25519, not a test key): {key.hex()}"
                )
        except sign.ReleaseSigningError as exc:
            blockers.append(f"production pin invalid: {exc}")

    candidates = subprocess.run(
        ["git", "-C", str(ROOT), "grep", "-l", "-I", "-E", "BEGIN [A-Z ]*PRIVATE KEY"],
        capture_output=True,
        text=True,
    ).stdout.split()
    # A real key is a PEM header line followed by base64 key data; detector patterns and
    # placeholder fixtures (e.g. "xxx") are not key material.
    pem = re.compile(
        r"(?m)^-----BEGIN [A-Z ]*PRIVATE KEY-----\r?\n(?:[A-Za-z0-9+/=]{40,}\r?\n)+"
    )
    tracked = [
        path
        for path in candidates
        if pem.search((ROOT / path).read_text(encoding="utf-8", errors="replace"))
    ]
    if tracked:
        blockers.append("private key material tracked in Git: " + ", ".join(tracked))
    else:
        passed.append(
            "no private key material tracked in the repository "
            f"({len(candidates)} files mention key headers; none contains a PEM key block)"
        )

    if installer is not None and tag is not None:
        with tempfile.TemporaryDirectory(prefix="ignite-ota-rehearsal-") as work_name:
            work = Path(work_name)
            private, pin = _openssl_keypair(work, "disposable")
            _other_private, other_pin = _openssl_keypair(work, "other")
            digest = hashlib.sha256(installer.read_bytes()).hexdigest()
            signed = _run_sign_tool(
                "sign", "--installer", str(installer), "--tag", tag, "--expected-sha256", digest,
                "--private-key", str(private), "--public-key", str(pin), "--output-dir", str(work / "out"),
            )
            signature = next(
                (line.split("=", 1)[1] for line in signed.stdout.splitlines() if line.startswith("signature_hex=")),
                "",
            )
            ok = _run_sign_tool(
                "verify", "--installer", str(installer), "--tag", tag, "--expected-sha256", digest,
                "--signature-hex", signature, "--public-key", str(pin), "--output-dir", str(work / "v1"),
            )
            wrong_key = _run_sign_tool(
                "verify", "--installer", str(installer), "--tag", tag, "--expected-sha256", digest,
                "--signature-hex", signature, "--public-key", str(other_pin), "--output-dir", str(work / "v2"),
            )
            tampered = work / installer.name
            tampered.write_bytes(installer.read_bytes() + b"\n# tampered\n")
            tampered_digest = hashlib.sha256(tampered.read_bytes()).hexdigest()
            tampered_run = _run_sign_tool(
                "verify", "--installer", str(tampered), "--tag", tag,
                "--expected-sha256", tampered_digest, "--signature-hex", signature,
                "--public-key", str(pin), "--output-dir", str(work / "v3"),
            )
            if signed.returncode == 0 and ok.returncode == 0 and wrong_key.returncode != 0 and tampered_run.returncode != 0:
                passed.append(
                    "fixture rehearsal on this installer: disposable signature verifies; "
                    "wrong key and tampered installer are refused (not production authority)"
                )
            else:
                blockers.append(
                    "signing/verification rehearsal failed: "
                    f"sign={signed.returncode} verify={ok.returncode} "
                    f"wrong_key={wrong_key.returncode} tampered={tampered_run.returncode} "
                    + (signed.stderr or ok.stderr).strip()
                )

    workflow = PROMOTE_WORKFLOW.read_text(encoding="utf-8")
    promote = (ROOT / "tools" / "release" / "promote-release.sh").read_text(encoding="utf-8")
    handoff = (
        "IGNITE_PROMOTE_KINDLE_BINDING_SIGNATURE: ${{ inputs.kindle_binding_signature }}" in workflow
        and "IGNITE_PROMOTE_KINDLE_SIGNATURE: ${{ inputs.kindle_signature }}" in workflow
        and "IGNITE_PROMOTE_AUTHENTICATED_ASSETS_DIR" not in workflow
        and "promote_authenticated_assets.py" in promote
        and "ignite-kindle-packaging-measurements" in promote
        and (DEPLOY / "promote_authenticated_assets.py").is_file()
    )
    if handoff:
        passed.append(
            "release-promote.yml takes both offline signatures as inputs; promotion rebuilds "
            "evidence and binding from the CI run's measurement (no file handoff)"
        )
    else:
        blockers.append(
            "release-promote.yml has no complete offline signing handoff (binding signature input "
            "plus evidence/binding rebuilt from the CI measurement); promotion refuses without it"
        )
    unverified.append(
        "possession of the production private key (maintainer, offline: kindle_release_sign.py "
        "sign self-verifies against the repository pin)"
    )
    return passed, blockers, unverified


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--installer", type=Path)
    parser.add_argument("--tag", help="release tag of the installer, e.g. v0.9.25-label.1")
    args = parser.parse_args(argv)
    version = sign.version_from_tag(args.tag) if args.tag else None
    if args.installer is not None:
        if version is None:
            parser.error("--installer requires --tag")
        m_pass, m_block = manual_install(args.installer, version)
        for line in m_pass:
            print(f"manual_install_check=pass {line}")
        for line in m_block:
            print(f"manual_install_check=BLOCKED {line}")
        print(f"manual_install_readiness={'ready' if not m_block else 'blocked'}")
    o_pass, o_block, o_unverified = ota(args.installer, args.tag)
    for line in o_pass:
        print(f"ota_check=pass {line}")
    for line in o_block:
        print(f"ota_check=BLOCKED {line}")
    for line in o_unverified:
        print(f"ota_check=UNVERIFIED {line}")
    print(f"ota_readiness={'blocked' if o_block or o_unverified else 'ready'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
