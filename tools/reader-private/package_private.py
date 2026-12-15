#!/usr/bin/env python3
"""Developer-only private reader package (never a customer or public release).

Retained until the official reader-enabled pipeline (FT.5B.3) is proven; then remove it.

Wraps the official shared packager (deployment/kindle/package_release.py) without modifying it:
the payload, validation, SFX, recovery/LKG installer and checksums are the official pipeline's.

1. ``--release-bin-dir`` supplies a reader-enabled ``scribe-app`` (built by
   tools/ci/validate_reader_armv7.sh with IGNITE_READER_BUILD_APP_RELEASE=1) next to the
   ordinary build's ``scribe-lifecycle``.
2. Since FT.5B.3 the official host script itself passes ``--experimental-display-monitor`` (host)
   and ``--reader-display-library`` (child), so it is used unchanged. A pre-FT.5B.3 script
   without those options still gets exactly those two insertions; any other shape fails.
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


PROD_HOST_LINES = (
    HOST_ANCHOR + "  --service com.markrai.ignite \\\n  --experimental-display-monitor \\\n",
    "  --confirm-write --reader-display-library --data-dir /mnt/us/scribe-data \\\n",
)


def private_host_script(customer: str) -> str:
    """Return the host script for the private package.

    The official script already enables the reader: it is returned unchanged. A legacy script
    gets only the two reader opt-ins inserted.
    """
    if all(customer.count(line) == 1 for line in PROD_HOST_LINES):
        return customer
    for anchor in (HOST_ANCHOR, CHILD_ANCHOR):
        if customer.count(anchor) != 1:
            raise SystemExit(
                f"customer host script shape changed; anchor not unique: {anchor!r}"
            )
    if "--experimental-display-monitor" in customer or "--reader-display-" in customer:
        raise SystemExit("customer host script has partial reader options")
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
