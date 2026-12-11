"""Reproducible BrightScript validation for the Ignite TV receiver (FT.4D.2b). Never deploys.

    python3 -B tv-receivers/roku/tools/brightscript/check_brightscript.py

1. Installs the exact toolchain pinned in package.json / package-lock.json (`npm ci
   --ignore-scripts`, integrity-checked) when node_modules does not already match it.
2. Compiles exactly the files package.py ships with brighterscript's `bsc` (parse, scope and
   SceneGraph validation) and fails on any diagnostic.
3. Runs receiver_task_test.brs and scene_test.brs in the @rokucommunity/brs interpreter: caps
   (nav1) negotiation, which keys reach which sender, and the scene's remote-key actions.
4. Proves the gate is live: a staged copy with a syntax error must fail to compile, and staged
   copies that leak nav1 keys to baseline senders or leave the offers out of the IGTV/2
   handshake MACs must fail the interpreter tests.

Needs Node.js 18+ and npm; the network only on the first install (registry.npmjs.org).
"""

import json
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROKU = HERE.parent.parent
sys.path.insert(0, str(ROKU))
import package  # noqa: E402  (the shipped file list)

PINS = {"brighterscript": "0.73.8", "@rokucommunity/brs": "0.47.6"}
BIN = HERE / "node_modules" / ".bin"
TESTS = (
    ("components/ReceiverTask.brs", "receiver_task_test.brs"),
    ("components/IgniteTvScene.brs", "scene_test.brs"),
)


class CheckError(Exception):
    pass


def check_pins():
    manifest = json.loads((HERE / "package.json").read_text())
    if manifest.get("devDependencies") != PINS or manifest.get("dependencies"):
        raise CheckError(f"package.json must pin exactly {PINS}")
    lock = json.loads((HERE / "package-lock.json").read_text())
    packages = lock.get("packages", {})
    for name, version in PINS.items():
        entry = packages.get(f"node_modules/{name}", {})
        if entry.get("version") != version or not entry.get("integrity", "").startswith("sha512-"):
            raise CheckError(f"package-lock.json does not lock {name} {version} with an integrity hash")
    for path, entry in packages.items():
        resolved = entry.get("resolved")
        if path and resolved and not resolved.startswith("https://registry.npmjs.org/"):
            raise CheckError(f"{path} resolves outside registry.npmjs.org: {resolved}")


def installed_version(name):
    try:
        return json.loads((HERE / "node_modules" / name / "package.json").read_text())["version"]
    except (OSError, ValueError, KeyError):
        return None


def ensure_toolchain():
    if all(installed_version(n) == v for n, v in PINS.items()):
        return
    subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=HERE,
                   check=True, timeout=600)
    for name, version in PINS.items():
        if installed_version(name) != version:
            raise CheckError(f"npm ci did not install {name} {version}")


def stage(destination):
    for name in package.FILES:
        target = destination / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROKU / name, target)
    return destination


def compile_app(app, staging):
    result = subprocess.run(
        [str(BIN / "bsc"), "--rootDir", str(app), "--createPackage", "false",
         "--stagingDir", str(staging), "--diagnosticLevel", "hint"],
        capture_output=True, text=True, timeout=300, cwd=app)
    output = re.sub(r"\x1b\[[0-9;]*m", "", result.stdout + result.stderr)
    diagnostics = re.findall(r" - (?:error|warning|info|hint) BS\d+:.*", output)
    return result.returncode == 0 and not diagnostics, diagnostics or [output[-2000:]]


def run_logic(app, quiet=False):
    failures = []
    for component, test in TESTS:
        result = subprocess.run([str(BIN / "brs"), str(app / component), str(HERE / test)],
                                capture_output=True, text=True, timeout=120, cwd=app)
        lines = result.stdout.splitlines()
        passed = [line for line in lines if line.startswith("ok ")]
        failed = [line for line in lines if line.startswith("FAIL ")]
        errors = [line for line in (result.stdout + result.stderr).splitlines() if "ERROR" in line]
        if "DONE 0" not in lines or failed or errors or not passed:
            failures.append((test, failed + errors or lines[-5:]))
        elif not quiet:
            print(f"{test}: {len(passed)} checks passed")
    return failures


def main():
    check_pins()
    ensure_toolchain()
    print(f"toolchain: brighterscript {PINS['brighterscript']}, @rokucommunity/brs {PINS['@rokucommunity/brs']}")
    with tempfile.TemporaryDirectory(prefix="ignite-tv-bsc-") as temporary:
        root = Path(temporary)
        app = stage(root / "app")
        ok, diagnostics = compile_app(app, root / "staging")
        if not ok:
            raise CheckError("receiver does not compile cleanly:\n" + "\n".join(diagnostics))
        print(f"bsc: {len(package.FILES)} shipped files compile with no diagnostics")
        failures = run_logic(app)
        if failures:
            raise CheckError("receiver logic tests failed: " + repr(failures))

        broken = stage(root / "broken-syntax")
        with open(broken / "components/ReceiverTask.brs", "a") as handle:
            handle.write("\nsub broken(\n")
        if compile_app(broken, root / "staging-broken")[0]:
            raise CheckError("negative control: bsc accepted a syntax error")
        leaky = stage(root / "leaky-keys")
        task = leaky / "components/ReceiverTask.brs"
        source = task.read_text()
        gate = 'return nav1 and (key = "up"'
        if gate not in source:
            raise CheckError("negative control: forwardableKey's nav1 gate not found")
        task.write_text(source.replace(gate, 'return (key = "up"'))
        if not run_logic(leaky, quiet=True):
            raise CheckError("negative control: interpreter tests missed nav1 keys leaking")
        unbound = stage(root / "unbound-macs")
        task = unbound / "components/ReceiverTask.brs"
        source = task.read_text()
        binding = 'boundContext(context(conn), receiverOffer(), senderOffer(conn.caps))'
        if source.count(binding) != 1:
            raise CheckError("negative control: the IGTV/2 binding in macInput not found")
        task.write_text(source.replace(binding, "context(conn)"))
        if not run_logic(unbound, quiet=True):
            raise CheckError("negative control: interpreter tests missed unbound handshake MACs")
        print("negative controls: a syntax error, a nav1 key leak and unbound MACs are all caught")
    print("brightscript: ok")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (CheckError, subprocess.SubprocessError, OSError) as error:
        print(f"brightscript: FAILED: {error}", file=sys.stderr)
        sys.exit(1)
