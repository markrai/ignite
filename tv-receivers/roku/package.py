"""Builds the Ignite TV Roku package: a deterministic ZIP with no credentials in it.

    python3 tv-receivers/roku/package.py                 # ZIP only
    python3 tv-receivers/roku/package.py --upload-prompt # then offer a prompted sideload

The ZIP is written to target/ignite-tv/ignite-tv.zip (ignored by Git). Identical sources give a
byte-identical ZIP: fixed order, timestamps, permissions and compression. The package needs no
configuration: receivers and Kindles pair at runtime with a code shown on the TV.
"""

import argparse
import getpass
import hashlib
import sys
import tempfile
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent.parent
OUTPUT = REPO / "target" / "ignite-tv" / "ignite-tv.zip"
FILES = (
    "manifest",
    "source/main.brs",
    "components/IgniteTvScene.xml",
    "components/IgniteTvScene.brs",
    "components/ReceiverTask.xml",
    "components/ReceiverTask.brs",
    "images/channel-icon-hd.png",
    "images/channel-icon-fhd.png",
    "images/wordmark.png",
)
EPOCH = (1980, 1, 1, 0, 0, 0)


def build(output=OUTPUT, root=ROOT):
    output = Path(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=output.parent, suffix=".zip", delete=False) as handle:
        temporary = Path(handle.name)
    try:
        with ZipFile(temporary, "w") as archive:
            for name in sorted(FILES):
                info = ZipInfo(name, date_time=EPOCH)
                info.compress_type = ZIP_DEFLATED
                info.create_system = 3
                info.external_attr = 0o100644 << 16
                archive.writestr(info, (root / name).read_bytes(), compresslevel=9)
        temporary.replace(output)
    finally:
        temporary.unlink(missing_ok=True)
    return output


def main(argv=None):
    parser = argparse.ArgumentParser(description="Build the Ignite TV Roku package")
    parser.add_argument("--upload-prompt", action="store_true",
                        help="offer to install on an empty development Roku or update Ignite TV")
    parser.add_argument("--zip-only", action="store_true", help="build without offering installation")
    parser.add_argument("--roku-ip", help="use a different private Roku IPv4 address")
    parser.add_argument("--replace-app", metavar="NAME",
                        help="authorize replacing this exact other developer app (asks again)")
    parser.add_argument("--output", type=Path, default=OUTPUT)
    args = parser.parse_args(argv)
    if args.roku_ip is not None and (not args.upload_prompt or args.zip_only):
        parser.error("--roku-ip requires installation mode")
    if args.replace_app is not None and (not args.upload_prompt or args.zip_only):
        parser.error("--replace-app requires installation mode")
    output = build(args.output)
    digest = hashlib.sha256(output.read_bytes()).hexdigest()
    print(f"Ignite TV package: {output}")
    print(f"sha256 {digest}")
    if not args.upload_prompt or args.zip_only:
        print("Install it with the Roku Development Application Installer, or rerun with --upload-prompt.")
        return 0
    from roku_install import InstallError, upload_prompt
    try:
        if not upload_prompt(output, roku_ip=args.roku_ip, replace_app=args.replace_app):
            return 0
    except (InstallError, OSError, EOFError, getpass.GetPassWarning) as error:
        print(f"Installation not confirmed: {error}\nThe ZIP is kept: {output}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print(f"\nInstallation interrupted; outcome unknown. The ZIP is kept: {output}", file=sys.stderr)
        return 130
    return 0


if __name__ == "__main__":
    sys.exit(main())
