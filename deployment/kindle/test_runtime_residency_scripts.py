"""U1B.1a: installer/uninstaller awareness of staged (tmpfs) executables and RAM logs."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest

_HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(_HERE))

from test_install_runtime import _env_for  # noqa: E402
from test_install_recovery import _run_uninstall  # noqa: E402
from test_sfx import _posix_env, _require_sh, _to_posix_path  # noqa: E402

HELPERS = _HERE / "lib" / "register-helpers.sh"


def _helper(env: dict[str, str], body: str) -> subprocess.CompletedProcess[str]:
    sh = _require_sh()
    script = f". {_to_posix_path(HELPERS)}\n{body}\n"
    return subprocess.run([sh, "-c", script], capture_output=True, text=True, env=env)


def _env(tmp_path: Path) -> dict[str, str]:
    env = _posix_env(_require_sh())
    env.update(
        {
            "IGNITE_APP_ROOT": "/mnt/us/scribe-app",
            "IGNITE_RUNTIME_DIR": _to_posix_path(tmp_path / "shm" / "ignite-runtime"),
            "IGNITE_RAM_LOG_DIR": _to_posix_path(tmp_path / "shm" / "ignite-logs"),
        }
    )
    return env


@pytest.mark.parametrize(
    "exe,expected",
    [
        ("/mnt/us/scribe-app/bin/scribe-app", True),
        ("/mnt/us/scribe-app/bin/scribe-lifecycle", True),
        ("{rt}/gen-0123456789abcdef-fedcba9876543210/scribe-app", True),
        ("{rt}/gen-0123456789abcdef-fedcba9876543210/scribe-lifecycle", True),
        ("{rt}/gen-0123456789abcdef-fedcba9876543210/scribe-app (deleted)", True),
        ("{rt}/tmp.123.456/scribe-app", False),  # partial staging is never executed
        ("{rt}/gen-x/scribe-app-evil", False),
        ("/usr/bin/scribe-app", False),
        ("/bin/sh", False),
        ("", False),
    ],
)
def test_staged_and_installed_executables_are_recognised(
    tmp_path: Path, exe: str, expected: bool
) -> None:
    env = _env(tmp_path)
    exe = exe.replace("{rt}", env["IGNITE_RUNTIME_DIR"])
    result = _helper(env, f'ignite_exe_is_ignite "{exe}" && echo YES || echo NO')
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == ("YES" if expected else "NO")


def test_install_and_uninstall_refusal_use_the_shared_matcher() -> None:
    for name in ("install-runtime.sh", "uninstall-runtime.sh"):
        text = (_HERE / "lib" / name).read_text(encoding="utf-8")
        assert 'ignite_exe_is_ignite "$process_exe"' in text, name


def test_uninstall_persists_ram_logs_then_removes_runtime_residue(tmp_path: Path) -> None:
    kindle = tmp_path / "kindle"
    (kindle / "documents").mkdir(parents=True)
    (kindle / "scribe-app" / "bin").mkdir(parents=True)
    env = _env_for(kindle)
    runtime = Path(env["IGNITE_RUNTIME_DIR"])
    ram_logs = Path(env["IGNITE_RAM_LOG_DIR"])
    gen = runtime / "gen-0123456789abcdef-fedcba9876543210"
    gen.mkdir(parents=True)
    (gen / "scribe-app").write_bytes(b"app")
    ram_logs.mkdir(parents=True)
    (ram_logs / "lifecycle-host.log.flushing").write_text("older\n", encoding="utf-8")
    (ram_logs / "lifecycle-host.log").write_text("newer\n", encoding="utf-8")
    (ram_logs / "scribe-app.child.log").write_text("child\n", encoding="utf-8")
    logs = kindle / "scribe-app" / "logs"
    logs.mkdir()
    (logs / "lifecycle-host.log").write_text("persisted\n", encoding="utf-8")

    result = _run_uninstall(kindle)
    assert result.returncode == 0, result.stdout + result.stderr
    assert not runtime.exists()
    assert not ram_logs.exists()
    assert (logs / "lifecycle-host.log").read_text(encoding="utf-8") == "persisted\nolder\nnewer\n"
    assert (logs / "scribe-app.child.log").read_text(encoding="utf-8") == "child\n"


def test_runtime_residue_removal_never_follows_symlinks(tmp_path: Path) -> None:
    env = _env(tmp_path)
    victim = tmp_path / "victim"
    victim.mkdir()
    (victim / "keep").write_text("x", encoding="utf-8")
    shm = tmp_path / "shm"
    shm.mkdir()
    os.symlink(victim, shm / "ignite-runtime")
    os.symlink(victim, shm / "ignite-logs")
    env["IGNITE_APP_ROOT"] = _to_posix_path(tmp_path / "app")
    result = _helper(env, "ignite_remove_runtime_residue")
    assert result.returncode == 0, result.stderr
    assert (victim / "keep").exists()
    assert (shm / "ignite-runtime").is_symlink()
