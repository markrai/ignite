#!/usr/bin/env python3
"""Developer-only private reader package (never a customer or public release).

Wraps the official shared packager (deployment/kindle/package_release.py) without modifying it:
the payload, validation, SFX, recovery/LKG installer and checksums are the customer pipeline's.
Exactly two inputs differ:

1. ``--release-bin-dir`` supplies a reader-enabled ``scribe-app`` (built by
   tools/ci/validate_reader_armv7.sh with IGNITE_READER_BUILD_APP_RELEASE=1) next to the
   ordinary customer-build ``scribe-lifecycle``.
2. The staged lifecycle host script is derived from the customer script by inserting
   ``--experimental-display-monitor`` (host) and ``--reader-display-library`` (child). Every
   other line, path and argument is preserved; the derivation fails if the customer script's
   shape changes.

Customer packaging scripts never reference the reader feature (tools/ci/check_reader_isolation.sh).
"""

from __future__ import annotations

import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEPLOY = REPO / "deployment" / "kindle"
sys.path.insert(0, str(DEPLOY))
sys.path.insert(0, str(DEPLOY / "sfx"))

import package_release  # noqa: E402

CUSTOMER_HOST = DEPLOY / "scribe-lifecycle-host.sh"
HOST_ANCHOR = "exec /mnt/us/scribe-app/bin/scribe-lifecycle --host \\\n"
CHILD_ANCHOR = "  --confirm-write --data-dir /mnt/us/scribe-data \\\n"


def private_host_script(customer: str) -> str:
    """Return the customer host script with only the two reader opt-ins inserted."""
    for anchor in (HOST_ANCHOR, CHILD_ANCHOR):
        if customer.count(anchor) != 1:
            raise SystemExit(
                f"customer host script shape changed; anchor not unique: {anchor!r}"
            )
    if "--experimental-display-monitor" in customer or "--reader-display-" in customer:
        raise SystemExit("customer host script already contains reader options")
    text = customer.replace(
        HOST_ANCHOR,
        "# PRIVATE DEVELOPER READER BUILD: not a customer release.\n"
        + HOST_ANCHOR
        + "  --experimental-display-monitor \\\n",
        1,
    )
    return text.replace(
        CHILD_ANCHOR,
        CHILD_ANCHOR.replace(
            "--confirm-write", "--confirm-write --reader-display-library"
        ),
        1,
    )


def main(argv: list[str]) -> int:
    private = private_host_script(CUSTOMER_HOST.read_text(encoding="utf-8"))
    original = package_release.copy_text_lf

    def copy_text_lf(src: Path, dst: Path) -> None:
        if Path(src).resolve() == CUSTOMER_HOST.resolve():
            package_release.write_utf8_lf(dst, private)
            return
        original(src, dst)

    package_release.copy_text_lf = copy_text_lf
    return package_release.main(argv)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
