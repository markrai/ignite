"""Package and installer tests (stdlib only; no Roku is contacted)."""

import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import tempfile
import unittest
from pathlib import Path
from xml.etree import ElementTree
from zipfile import ZipFile

import package
import roku_install

ROOT = Path(__file__).resolve().parent
PINNED_BSC = ROOT / "tools" / "brightscript" / "node_modules" / ".bin" / "bsc"


class PackageTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.out = Path(self.directory.name)

    def test_the_zip_is_deterministic_and_holds_exactly_the_app(self):
        first = package.build(self.out / "a.zip")
        second = package.build(self.out / "b.zip")
        self.assertEqual(first.read_bytes(), second.read_bytes(), "byte-identical rebuilds")
        with ZipFile(first) as archive:
            self.assertIsNone(archive.testzip())
            self.assertEqual(archive.namelist(), sorted(package.FILES))
            for info in archive.infolist():
                self.assertEqual(info.date_time, package.EPOCH)
                self.assertEqual(info.external_attr >> 16, 0o100644)

    def test_zip_only_does_not_offer_installation(self):
        from unittest.mock import patch
        output = self.out / "zip-only.zip"
        with patch("roku_install.upload_prompt") as upload:
            self.assertEqual(package.main(["--upload-prompt", "--zip-only", "--output", str(output)]), 0)
            upload.assert_not_called()
        self.assertTrue(output.is_file())

    def test_manifest_icons_and_components(self):
        with ZipFile(package.build(self.out / "p.zip")) as archive:
            manifest = dict(line.split("=", 1) for line in
                            archive.read("manifest").decode("ascii").splitlines() if "=" in line)
            self.assertEqual(manifest["title"], "Ignite TV")
            self.assertEqual(manifest["ui_resolutions"], "fhd")
            for resolution, size in (("hd", (290, 218)), ("fhd", (540, 405))):
                name = "images/channel-icon-" + resolution + ".png"
                self.assertEqual(manifest["mm_icon_focus_" + resolution], "pkg:/" + name)
                data = archive.read(name)
                self.assertEqual(data[:8], b"\x89PNG\r\n\x1a\n")
                self.assertEqual(struct.unpack(">II", data[16:24]), size)
            names = set(archive.namelist())
            for name in names:
                if name.endswith(".xml"):
                    root = ElementTree.fromstring(archive.read(name))
                    for script in root.iter("script"):
                        self.assertIn(script.get("uri").removeprefix("pkg:/"), names)
            scene = ElementTree.fromstring(archive.read("components/IgniteTvScene.xml"))
            self.assertIsNotNone(scene.find(".//ReceiverTask"))
            self.assertIn("pkg:/images/wordmark.png", archive.read("components/IgniteTvScene.xml").decode())

    def test_pages_fit_the_overscan_safe_area(self):
        from xml.etree import ElementTree
        scene = ElementTree.parse(ROOT / "components" / "IgniteTvScene.xml").getroot()
        page = next(p for p in scene.iter("Poster") if p.get("id") == "page")
        x, y = (int(v) for v in page.get("translation").strip("[]").split(","))
        w, h = int(page.get("width")), int(page.get("height"))
        self.assertEqual((x, y, w, h), (68, 38, 1784, 1004))
        self.assertEqual((2 * x + w, 2 * y + h), (1920, 1080), "centred")
        self.assertGreaterEqual(x / 1920, 0.035)
        self.assertGreaterEqual(y / 1080, 0.035)
        self.assertEqual(page.get("loadDisplayMode"), "scaleToFit")

    def test_no_credentials_and_no_runtime_tie_to_fitbaus(self):
        with ZipFile(package.build(self.out / "p.zip")) as archive:
            for name in archive.namelist():
                if name.endswith(".png"):
                    continue
                text = archive.read(name).decode("utf-8")
                self.assertNotRegex(text.lower(), r"passw|rokudev|fitbaus|transcriber")
                self.assertIsNone(re.search(r"\b[0-9a-f]{64}\b", text), name)
            self.assertNotIn("config.json", archive.namelist())

    def test_receiver_constants_match_the_protocol(self):
        task = (ROOT / "components" / "ReceiverTask.brs").read_text()
        import igtv
        self.assertIn(f"return {igtv.PORT}", task)
        self.assertIn(f"return {igtv.MAX_HEADER}", task)
        self.assertIn(f"return {igtv.MAX_BODY}", task)
        self.assertIn('"IGTV1|key|"', task)
        self.assertIn('"IGTV2|" + label + "|"', task)
        for old in ("IGTV1|auth|", "IGTV1|pair|", "IGTV1|welcome|"):
            self.assertNotIn(old, task, "no unbound handshake MAC remains")
        self.assertIn(f"proto: {igtv.PROTO},", task)

    def test_launchers(self):
        shell = (ROOT / "generate-ignite-tv.sh").read_text()
        self.assertTrue(shell.startswith("#!/usr/bin/env sh"))
        self.assertTrue(os.access(ROOT / "generate-ignite-tv.sh", os.X_OK))
        batch = (ROOT / "generate-ignite-tv.bat").read_bytes()
        self.assertIn(b"\r\n", batch)
        self.assertNotIn(b"\n", batch.replace(b"\r\n", b""), "CRLF line endings only")
        self.assertIn(b"package.py", batch)
        self.assertIn(b"--upload-prompt %*", batch)
        deploy = (package.REPO / "deploy-roku.bat").read_bytes()
        self.assertIn(b"\r\n", deploy)
        self.assertNotIn(b"\n", deploy.replace(b"\r\n", b""))
        self.assertIn(br'call "%~dp0tv-receivers\roku\generate-ignite-tv.bat" %*', deploy)

    @unittest.skipUnless(os.environ.get("IGNITE_TV_BSC") or PINNED_BSC.exists(),
                         "run tools/brightscript/check_brightscript.py (or set IGNITE_TV_BSC)")
    def test_brightscript_compiles(self):
        app = self.out / "app"
        for name in package.FILES:
            (app / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, app / name)
        result = subprocess.run([os.environ.get("IGNITE_TV_BSC") or str(PINNED_BSC), "--rootDir", str(app), "--createPackage",
                                 "false", "--stagingDir", str(self.out / "staging")],
                                capture_output=True, text=True, timeout=120)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotRegex(result.stdout, r"\berror\b")


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.archive = Path(self.directory.name) / "ignite-tv.zip"
        self.archive.write_bytes(b"PK zip")

    def answers(self, *values):
        values = list(values)
        return lambda text: values.pop(0)

    def test_default_answer_installs_nothing(self):
        calls = []
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers(""), secret=lambda _: "pw",
            installer=lambda *a: calls.append(a), query=lambda a: ""))
        self.assertEqual(calls, [])

    def test_unrelated_or_unknown_developer_app_is_preserved(self):
        for reported in ("Fitbaus Read Along TV", "Other app", None):
            calls = []
            self.assertFalse(roku_install.upload_prompt(
                self.archive, prompt=self.answers("y", "192.168.1.50"),
                secret=lambda _: self.fail("must not request credentials"),
                installer=lambda *a: calls.append(a), query=lambda a: reported))
            self.assertEqual(calls, [])

    def test_authorized_replacement_needs_the_exact_name_twice(self):
        other = "Fitbaus Read Along TV"
        # Authorized for a different name: preserved, no credentials asked.
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50"),
            secret=lambda _: self.fail("must not request credentials"),
            installer=lambda *a: self.fail("must not upload"), query=lambda a: other,
            replace_app="Other app"))
        # Authorized, but the typed confirmation differs: preserved.
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50", "yes"),
            secret=lambda _: self.fail("must not request credentials"),
            installer=lambda *a: self.fail("must not upload"), query=lambda a: other,
            replace_app=other))
        # Unknown app stays protected even when a replacement is authorized.
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50"),
            secret=lambda _: self.fail("must not request credentials"),
            installer=lambda *a: self.fail("must not upload"), query=lambda a: None,
            replace_app=other))
        # The app changing between the check and the upload still aborts.
        states = iter((other, "Another app"))
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50", other), secret=lambda _: "pw",
            installer=lambda *a: self.fail("must not upload"), query=lambda a: next(states),
            replace_app=other))
        # Both confirmations given: installed.
        calls = []
        self.assertTrue(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50", other), secret=lambda _: "pw",
            installer=lambda *a: calls.append(a), query=lambda a: other, replace_app=other))
        self.assertEqual(len(calls), 1)
        for bad in ("", "  ", "Ignite TV"):
            with self.assertRaises(roku_install.InstallError):
                roku_install.upload_prompt(self.archive, prompt=self.answers("y"),
                                           query=lambda a: other, replace_app=bad)

    def test_updating_ignite_tv_requires_confirmation(self):
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50", "y"),
            secret=lambda _: self.fail("must not request credentials"),
            installer=lambda *a: self.fail("must not upload"), query=lambda a: "Ignite TV"))

    def test_empty_developer_slot_can_be_used(self):
        calls = []
        self.assertTrue(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50"), secret=lambda _: "pw",
            installer=lambda *a: calls.append(a), query=lambda a: ""))
        self.assertEqual(len(calls), 1)

    def test_changed_developer_slot_aborts_before_upload(self):
        states = iter(("", "Fitbaus Read Along TV"))
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50"), secret=lambda _: "pw",
            installer=lambda *a: self.fail("must not upload"), query=lambda a: next(states)))

    def test_confirmed_install_remembers_only_the_address(self):
        calls = []
        self.assertTrue(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.50", "replace"),
            secret=lambda _: "s3cret-pw", installer=lambda *a: calls.append(a),
            query=lambda a: "Ignite TV"))
        self.assertEqual(calls, [("192.168.1.50", "s3cret-pw", self.archive)])
        saved = (self.archive.parent / "roku-install.json").read_text()
        self.assertEqual(json.loads(saved), {"roku_ip": "192.168.1.50"})
        self.assertNotIn("s3cret", saved)

    def test_saved_address_is_reused_without_an_ip_prompt(self):
        settings = self.archive.parent / "roku-install.json"
        roku_install.remember_address(settings, "192.168.1.50")
        calls = []
        self.assertTrue(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "replace"), secret=lambda _: "pw",
            installer=lambda *a: calls.append(a), query=lambda a: "Ignite TV"))
        self.assertEqual(calls, [("192.168.1.50", "pw", self.archive)])

    def test_explicit_address_updates_saved_ip_only_after_success(self):
        settings = self.archive.parent / "roku-install.json"
        roku_install.remember_address(settings, "192.168.1.50")
        self.assertFalse(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y"), secret=lambda _: self.fail("must not ask"),
            installer=lambda *a: self.fail("must not upload"), query=lambda a: "Other app",
            roku_ip="192.168.1.51"))
        self.assertEqual(roku_install.remembered_address(settings), "192.168.1.50")
        self.assertTrue(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y"), secret=lambda _: "pw",
            installer=lambda *a: None, query=lambda a: "", roku_ip="192.168.1.51"))
        self.assertEqual(roku_install.remembered_address(settings), "192.168.1.51")

    def test_invalid_saved_address_prompts_again(self):
        settings = self.archive.parent / "roku-install.json"
        settings.write_text('{"roku_ip":"8.8.8.8"}')
        calls = []
        self.assertTrue(roku_install.upload_prompt(
            self.archive, prompt=self.answers("y", "192.168.1.51"), secret=lambda _: "pw",
            installer=lambda *a: calls.append(a), query=lambda a: ""))
        self.assertEqual(calls, [("192.168.1.51", "pw", self.archive)])

    def test_public_addresses_are_refused(self):
        with self.assertRaises(roku_install.InstallError):
            roku_install.upload_prompt(self.archive, prompt=self.answers("y", "8.8.8.8"),
                                       secret=lambda _: "pw", installer=lambda *a: None,
                                       query=lambda a: "")

    def test_install_success_must_be_explicit(self):
        roku_install.confirm_success(b"<html><body><font>Install Success.</font></body></html>")
        for body in (b"<html>OK</html>", b"Install Success. Install Failure: compile error"):
            with self.assertRaises(roku_install.InstallError):
                roku_install.confirm_success(body)


if __name__ == "__main__":
    unittest.main()
